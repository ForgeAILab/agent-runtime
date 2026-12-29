//! Request-local offline retries. Paused Tokio time drives both the injected
//! clock and the scheduler; even the five-minute outage takes no real time.

use std::sync::Arc;
use std::time::Duration;

use agent_runtime::core::catalog::{ModelLimits, ResolvedModelProfile};
use agent_runtime::prelude::*;
use agent_runtime::provider::fake::ScriptedStream;
use futures_util::StreamExt;
use tokio::time::Instant;

#[derive(Debug)]
struct TestClock(Instant);

impl Clock for TestClock {
    fn now(&self) -> Timestamp {
        Timestamp(self.0.elapsed().as_millis() as u64)
    }
}

fn policy() -> RetryPolicy {
    RetryPolicy {
        offline_wait_ms: 600_000,
        ..RetryPolicy::default()
    }
}

fn offline() -> ProviderError {
    ProviderError::new(ProviderErrorKind::Timeout, "connect").with_endpoint_reached(false)
}

fn failure(error: ProviderError) -> ScriptedStream {
    ScriptedStream::new(vec![ProviderStreamEvent::Error { error }])
}

fn builder(script: Vec<ScriptedStream>, retry: RetryPolicy) -> RuntimeBuilder {
    RuntimeBuilder::new(ModelId::new("fake"))
        .model_profile(ResolvedModelProfile::explicit(
            "fake",
            ModelId::new("fake"),
            ModelLimits::new(32768, 30000, 1024),
        ))
        .provider(Arc::new(FakeProvider::new(
            "fake",
            Capabilities::basic_streaming(),
            script,
        )))
        .clock(Arc::new(TestClock(Instant::now())))
        .retry(retry)
}

async fn run(builder: RuntimeBuilder) -> Vec<RuntimeEvent> {
    let runtime = builder.build().unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    let mut stream = session.subscribe();
    session.send(UserInput::text("hi")).unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        let done = matches!(event.payload, RuntimeEvent::TurnCompleted { .. });
        events.push(event.payload);
        if done {
            break;
        }
    }
    events
}

// Check the public attempt sequence, not just the number of provider calls.
fn reports(events: &[RuntimeEvent]) -> Vec<(Option<u32>, Option<u64>)> {
    let mut reports = Vec::new();
    let mut started = None;
    for event in events {
        match event {
            RuntimeEvent::ProviderAttemptStarted { attempt, index, .. } => {
                assert_eq!(*index as usize, reports.len());
                assert!(started.replace(attempt).is_none());
            }
            RuntimeEvent::ProviderAttemptFinished {
                attempt,
                index,
                max_attempts,
                retry_delay_ms,
                ..
            } => {
                assert_eq!(started.take(), Some(attempt));
                assert_eq!(*index, Some(reports.len() as u32));
                reports.push((*max_attempts, *retry_delay_ms));
            }
            _ => {}
        }
    }
    assert!(started.is_none());
    reports
}

fn assert_exhausted(events: &[RuntimeEvent], kind: ProviderErrorKind) {
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCompleted {
            finish: TurnFinish::LimitReached {
                limit: LimitKind::ProviderAttempts
            },
            ..
        })
    ));
    let last_error = events.iter().rev().find_map(|event| match event {
        RuntimeEvent::ProviderAttemptFinished { error, .. } => error.as_ref(),
        _ => None,
    });
    assert_eq!(last_error.unwrap().kind, kind);
}

#[tokio::test(start_paused = true)]
async fn connection_returns_after_minutes_with_each_growing_wait_reported() {
    // A wrapper raises the ordinary delays. Even its larger hints cannot
    // push out a connection probe beyond the ordinary cap, from which the
    // extra tries back off to one minute.
    let mut script = vec![failure(offline().retry_after(90_000)); 7];
    script.push(ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta {
            text: "back online".into(),
        },
        ProviderStreamEvent::Finish {
            reason: FinishReason::Stop,
        },
    ]));
    let start = Instant::now();
    let events = run(builder(script, policy())).await;
    assert_eq!(start.elapsed(), Duration::from_secs(330));
    let mut expected = vec![(Some(3), Some(30_000)); 2];
    expected.push((None, Some(30_000)));
    expected.extend([(None, Some(60_000)); 4]);
    expected.push((None, None));
    assert_eq!(reports(&events), expected);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RuntimeEvent::TextDelta { text, .. } if text == "back online"))
    );
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCompleted {
            finish: TurnFinish::Completed,
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn outage_expires_from_first_connection_failure_not_first_attempt_or_exhaustion() {
    let network =
        ProviderError::new(ProviderErrorKind::Network, "dns").with_endpoint_reached(false);
    let mut script = vec![
        failure(ProviderError::new(ProviderErrorKind::Server, "503").retry_after(7_000)),
        failure(network.clone().retry_after(1_000)),
    ];
    script.extend(vec![failure(network); 5]);
    let start = Instant::now();
    let events = run(builder(
        script,
        RetryPolicy {
            offline_wait_ms: 65_000,
            ..policy()
        },
    ))
    .await;
    assert_eq!(start.elapsed(), Duration::from_secs(7 + 65));
    assert_eq!(
        reports(&events),
        [
            (Some(3), Some(7_000)),
            (Some(3), Some(1_000)),
            (None, Some(30_000)),
            (None, None),
        ]
    );
    assert_exhausted(&events, ProviderErrorKind::Network);
}

#[tokio::test(start_paused = true)]
async fn a_clock_jump_during_backoff_does_not_start_an_expired_probe() {
    // Simulate the machine waking after the window expired. The scheduler
    // advances only one backoff, while the runtime clock advances ten minutes.
    #[derive(Debug)]
    struct WakeClock(Instant);
    impl Clock for WakeClock {
        fn now(&self) -> Timestamp {
            let elapsed = self.0.elapsed().as_millis() as u64;
            Timestamp(if elapsed >= 30_000 {
                elapsed + 600_000
            } else {
                elapsed
            })
        }
    }
    let clock = Arc::new(WakeClock(Instant::now()));
    let events = run(builder(vec![failure(offline()); 4], policy()).clock(clock)).await;
    assert_exhausted(&events, ProviderErrorKind::Timeout);
    assert_eq!(reports(&events).len(), 3);
}

#[tokio::test(start_paused = true)]
async fn interrupt_during_offline_wait_is_immediate() {
    let runtime = builder(vec![failure(offline()); 4], policy())
        .build()
        .unwrap();
    let session = runtime.start_session(StartSession::new()).await.unwrap();
    let mut stream = session.subscribe();
    session.send(UserInput::text("hi")).unwrap();
    let mut interrupted_at = None;
    while let Some(event) = stream.next().await {
        match event.payload {
            RuntimeEvent::ProviderAttemptFinished {
                index: Some(2),
                retry_delay_ms: Some(30_000),
                ..
            } => {
                interrupted_at = Some(Instant::now());
                session
                    .interrupt_current_turn(CancelReason::UserRequested)
                    .unwrap();
            }
            RuntimeEvent::ProviderAttemptStarted { .. } => assert!(interrupted_at.is_none()),
            RuntimeEvent::TurnCompleted { finish, .. } => {
                assert!(matches!(
                    finish,
                    TurnFinish::Cancelled {
                        reason: CancelReason::UserRequested
                    }
                ));
                assert_eq!(interrupted_at.unwrap().elapsed(), Duration::ZERO);
                return;
            }
            _ => {}
        }
    }
    panic!("missing turn completion");
}

#[tokio::test(start_paused = true)]
async fn turn_deadline_during_outage_does_not_admit_a_late_probe() {
    let start = Instant::now();
    let events =
        run(builder(vec![failure(offline()); 6], policy()).turn_time_limit_ms(45_000)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(45));
    assert_eq!(
        reports(&events),
        [
            (Some(3), Some(200)),
            (Some(3), Some(400)),
            (None, Some(30_000)),
            (None, None)
        ]
    );
    assert!(matches!(
        events.last(),
        Some(RuntimeEvent::TurnCompleted {
            finish: TurnFinish::LimitReached {
                limit: LimitKind::Time
            },
            ..
        })
    ));
}

#[tokio::test(start_paused = true)]
async fn a_server_error_during_outage_does_not_get_a_fresh_budget() {
    let mut script = vec![failure(offline()); 3];
    script.push(failure(ProviderError::new(
        ProviderErrorKind::Server,
        "503",
    )));
    let events = run(builder(script, policy())).await;
    assert_eq!(
        reports(&events),
        [
            (Some(3), Some(200)),
            (Some(3), Some(400)),
            (None, Some(30_000)),
            (None, None)
        ]
    );
    assert_exhausted(&events, ProviderErrorKind::Server);
}

#[tokio::test(start_paused = true)]
async fn only_confirmed_connection_failures_get_extra_attempts() {
    let timeout = ProviderError::new(
        ProviderErrorKind::Timeout,
        "the provider connection timed out",
    );
    for (retry, error) in [
        (RetryPolicy::default(), offline()),
        (
            policy(),
            ProviderError::new(ProviderErrorKind::Server, "503"),
        ),
        (
            policy(),
            ProviderError::new(ProviderErrorKind::RateLimited, "429"),
        ),
        (
            policy(),
            ProviderError::new(ProviderErrorKind::Network, "dns"),
        ),
        (policy(), timeout.clone()),
        (policy(), timeout.with_endpoint_reached(true)),
    ] {
        let events = run(builder(vec![failure(error.clone()); 4], retry)).await;
        assert_exhausted(&events, error.kind);
        let attempts = reports(&events);
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[2], (Some(3), None));
    }
}

#[tokio::test(start_paused = true)]
async fn output_prevents_offline_replay_even_with_a_connection_marker() {
    let mut script = vec![failure(offline()); 2];
    script.push(ScriptedStream::new(vec![
        ProviderStreamEvent::TextDelta {
            text: "partial".into(),
        },
        ProviderStreamEvent::Error { error: offline() },
    ]));
    let events = run(builder(script, policy())).await;
    assert_exhausted(&events, ProviderErrorKind::Timeout);
    assert_eq!(reports(&events).len(), 3);
}
