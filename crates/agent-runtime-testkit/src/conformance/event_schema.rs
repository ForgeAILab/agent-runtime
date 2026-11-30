//! Event-schema conformance: versioning, serialization stability, and ordering.

use agent_runtime_core::event::{EventEnvelope, RuntimeEvent, SCHEMA_VERSION, canonical_payloads};
use agent_runtime_core::metadata::Metadata;
use serde_json::Value;

mod failures;
pub use failures::assert_failure_fixtures;

const EVENT_ENVELOPE_V1: &str = include_str!("fixtures/event-envelope-v1.json");
const EVENT_ENVELOPE_V3: &str = include_str!("fixtures/event-envelope-v3.json");
const EVENT_ENVELOPE_V4: &str = include_str!("fixtures/event-envelope-v4.json");
const EVENT_ENVELOPE_V5: &str = include_str!("fixtures/event-envelope-v5.json");
const EVENT_ENVELOPE_V6: &str = include_str!("fixtures/event-envelope-v6.json");
const EVENT_ENVELOPE_V7: &str = include_str!("fixtures/event-envelope-v7.json");
const EVENT_ENVELOPE_V8: &str = include_str!("fixtures/event-envelope-v8.json");
const EVENT_ENVELOPE_V9: &str = include_str!("fixtures/event-envelope-v9.json");
const EVENT_ENVELOPE_V10: &str = include_str!("fixtures/event-envelope-v10.json");
const EVENT_ENVELOPE_V11: &str = include_str!("fixtures/event-envelope-v11.json");
const EVENT_ENVELOPE_V13_CACHE: &str = include_str!("fixtures/event-envelope-v13-cache.json");
const EVENT_ENVELOPE_V14_CACHE: &str = include_str!("fixtures/event-envelope-v14-cache.json");
const EVENT_ENVELOPE_V15_LCM: &str = include_str!("fixtures/event-envelope-v15-lcm.json");
const EVENT_ENVELOPE_LEGACY_CACHE: &str = include_str!("fixtures/event-envelope-legacy-cache.json");

/// Asserts every envelope carries the current schema version, round-trips
/// losslessly through JSON, and that sequence numbers are strictly increasing.
pub fn assert_versioned_and_roundtrips(events: &[EventEnvelope]) {
    assert!(!events.is_empty(), "expected at least one event");
    for env in events {
        assert_eq!(
            env.schema_version, SCHEMA_VERSION,
            "every envelope must carry the current schema version"
        );
        let json = serde_json::to_string(env).expect("serialize");
        let back: EventEnvelope = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(env, &back, "envelope must round-trip losslessly");
    }
    for pair in events.windows(2) {
        assert!(
            pair[1].seq > pair[0].seq,
            "sequence numbers must strictly increase"
        );
    }
}

/// Asserts the previous attempt-streaming schema remains readable and
/// byte-structure stable after the v6 vocabulary extension.
pub fn assert_v5_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V5).expect("valid v5 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v5 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v5 fixture");
    assert_eq!(
        actual, expected,
        "the v5 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches the metadata-only v6 host
/// interaction lifecycle fixture.
pub fn assert_v6_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V6).expect("valid v6 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v6 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v6 fixture");
    assert_eq!(
        actual, expected,
        "the v6 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches the metadata-only v7 child
/// interaction handoff fixture.
pub fn assert_v7_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V7).expect("valid v7 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v7 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v7 fixture");
    assert_eq!(
        actual, expected,
        "the v7 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches the v8 durability-aligned
/// public and sensitive todo-plan projections.
pub fn assert_v8_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V8).expect("valid v8 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v8 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v8 fixture");
    assert_eq!(
        actual, expected,
        "the v8 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches the v9 durable-child
/// recovery, interruption, and explicit-resume lifecycle fixture.
pub fn assert_v9_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V9).expect("valid v9 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v9 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v9 fixture");
    assert_eq!(
        actual, expected,
        "the v9 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches attributed internal turns
/// and public/metadata-only persistent-goal projections.
pub fn assert_v10_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V10).expect("valid v10 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v10 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v10 fixture");
    assert_eq!(
        actual, expected,
        "the v10 EventEnvelope JSON representation changed"
    );
}

/// Asserts the current serializer exactly matches privacy-safe active-turn
/// steering committed/discarded dispositions.
pub fn assert_v11_golden_fixture() {
    let expected: Value = serde_json::from_str(EVENT_ENVELOPE_V11).expect("valid v11 fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v11 fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v11 fixture");
    assert_eq!(
        actual, expected,
        "the v11 EventEnvelope JSON representation changed"
    );
}

/// Asserts presence-aware zero/absence cache fields and the correlated state
/// projection round-trip exactly as the v13 fixture records them.
pub fn assert_v13_cache_golden_fixture() {
    let expected: Value =
        serde_json::from_str(EVENT_ENVELOPE_V13_CACHE).expect("valid v13 cache fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v13 cache fixture remains readable");
    let actual = serde_json::to_value(envelopes).expect("serialize v13 cache fixture");
    assert_eq!(
        actual, expected,
        "the v13 presence-aware cache event representation changed"
    );
}

/// Asserts the v14 cache-operation fixture round-trips and contains every
/// canonical lifecycle variant introduced by the adaptive-cache contract.
pub fn assert_v14_cache_golden_fixture() {
    let expected: Value =
        serde_json::from_str(EVENT_ENVELOPE_V14_CACHE).expect("valid v14 cache fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v14 cache fixture remains readable");
    assert_eq!(
        envelopes.len(),
        6,
        "v14 fixture must cover all six lifecycle variants"
    );
    let actual = serde_json::to_value(&envelopes).expect("serialize v14 cache fixture");
    assert_eq!(
        actual, expected,
        "the v14 cache lifecycle event representation changed"
    );
    let events = envelopes
        .iter()
        .map(|envelope| &envelope.payload)
        .collect::<Vec<_>>();
    assert!(matches!(
        events[0],
        RuntimeEvent::CacheOperationPrepared { .. }
    ));
    assert!(matches!(
        events[1],
        RuntimeEvent::CacheOperationRejected {
            request: Some(request),
            attempt: None,
            ..
        } if request.as_str() == "req-cache"
    ));
    assert!(matches!(
        events[2],
        RuntimeEvent::CacheOperationStarted { .. }
    ));
    assert!(matches!(
        events[3],
        RuntimeEvent::CacheOperationCompleted { .. }
    ));
    assert!(matches!(
        events[4],
        RuntimeEvent::CacheAvailabilityEvidenceRecorded { .. }
    ));
    assert!(matches!(
        events[5],
        RuntimeEvent::CacheOperationSuspended {
            request: Some(request),
            attempt: Some(attempt),
            ..
        } if request.as_str() == "req-cache" && attempt.as_str() == "att-cache"
    ));
    assert!(
        envelopes
            .iter()
            .all(|envelope| envelope.schema_version == 14)
    );
}

/// Asserts the v15 LCM lifecycle fixture round-trips exactly and covers every
/// typed lifecycle kind without admitting bodies or authority-bearing fields.
pub fn assert_v15_lcm_golden_fixture() {
    let expected: Value =
        serde_json::from_str(EVENT_ENVELOPE_V15_LCM).expect("valid v15 LCM fixture JSON");
    let envelopes: Vec<EventEnvelope> =
        serde_json::from_value(expected.clone()).expect("v15 LCM fixture remains readable");
    assert_eq!(envelopes.len(), 9, "v15 fixture must cover every LCM kind");
    // Pinned to the literal, as the v14 fixture above is: this asserts that a
    // v15 envelope stays readable, not that 15 is still the current version.
    assert!(
        envelopes
            .iter()
            .all(|envelope| envelope.schema_version == 15)
    );
    assert!(
        envelopes
            .iter()
            .all(|envelope| matches!(envelope.payload, RuntimeEvent::LcmLifecycle { .. }))
    );
    let actual = serde_json::to_value(&envelopes).expect("serialize v15 LCM fixture");
    assert_eq!(actual, expected, "the v15 LCM event representation changed");

    for envelope in &envelopes {
        let payload = serde_json::to_value(&envelope.payload).expect("serialize LCM payload");
        let metadata = payload
            .get("metadata")
            .expect("LCM payload must carry typed metadata");
        for forbidden in ["summary", "summary_body", "source_body", "artifact_body"] {
            assert!(
                metadata.get(forbidden).is_none(),
                "LCM metadata must not carry {forbidden}"
            );
        }
        let serialized = payload.to_string();
        for forbidden in ["credential", "authorization_grant", "secret body"] {
            assert!(
                !serialized.contains(forbidden),
                "LCM payload must not contain {forbidden}"
            );
        }
        let child_ids = metadata
            .get("child_ids")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert!(child_ids <= 16, "LCM child id list must remain bounded");
    }

    // Canonical comparisons ignore host presentation metadata while retaining
    // the complete typed lifecycle payload.
    let decorated = envelopes[0]
        .clone()
        .with_metadata(Metadata::new().with("host_note", "not_canonical"));
    assert_eq!(
        canonical_payloads(&envelopes[..1]),
        canonical_payloads(&[decorated])
    );
}

/// Legacy cache observations had numeric read/write fields and no causal
/// attribution. They remain readable as present optional values, but the
/// absent identities stay absent so no miss projection can be fabricated.
pub fn assert_legacy_cache_observation_is_readable() {
    let expected: Value =
        serde_json::from_str(EVENT_ENVELOPE_LEGACY_CACHE).expect("valid legacy cache fixture JSON");
    let envelopes: Vec<EventEnvelope> = serde_json::from_value(expected.clone())
        .expect("legacy cache observation remains readable");
    let RuntimeEvent::CacheObservation {
        request,
        attempt,
        cache_plan,
        cache_identity,
        read_tokens,
        write_tokens,
    } = &envelopes[0].payload
    else {
        panic!("expected a legacy cache observation");
    };
    assert!(request.is_none());
    assert!(attempt.is_none());
    assert!(cache_plan.is_none());
    assert!(cache_identity.is_none());
    assert_eq!(*read_tokens, Some(2));
    assert_eq!(*write_tokens, Some(1));
    assert_eq!(
        serde_json::to_value(envelopes).expect("serialize legacy cache"),
        expected
    );
}

/// Asserts old unattributed delta fixtures remain rejected by v6 just as they
/// were by v5; adding interaction events does not relax output attribution.
pub fn assert_unattributed_output_fixtures_are_rejected() {
    for fixture in [EVENT_ENVELOPE_V3, EVENT_ENVELOPE_V4] {
        let err = serde_json::from_str::<Vec<EventEnvelope>>(fixture)
            .expect_err("pre-v5 unattributed output must not deserialize");
        assert!(
            err.to_string().contains("request") || err.to_string().contains("attempt"),
            "expected missing request/attempt identity, got: {err}"
        );
    }
}

/// Asserts the frozen v1 golden fixture no longer deserializes under the
/// current schema. This is the intentional 2 -> 3 break: v1's
/// `tool_call_requested` carried `arguments` verbatim and lacks the
/// now-required `argument_keys`/`argument_fingerprint`. If this test ever
/// starts failing, lenient parsing was reintroduced for the old shape, and
/// that must be a conscious decision, not an accident.
pub fn assert_v1_fixture_rejected_by_current_schema() {
    let err = serde_json::from_str::<Vec<EventEnvelope>>(EVENT_ENVELOPE_V1)
        .expect_err("the v1 fixture must not deserialize under the current schema");
    assert!(!err.to_string().is_empty());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v5_golden_fixture_is_exactly_compatible() {
        assert_v5_golden_fixture();
    }

    #[test]
    fn v6_golden_fixture_is_exactly_compatible() {
        assert_v6_golden_fixture();
    }

    #[test]
    fn v7_golden_fixture_is_exactly_compatible() {
        assert_v7_golden_fixture();
    }

    #[test]
    fn v8_golden_fixture_is_exactly_compatible() {
        assert_v8_golden_fixture();
    }

    #[test]
    fn v9_golden_fixture_is_exactly_compatible() {
        assert_v9_golden_fixture();
    }

    #[test]
    fn v10_golden_fixture_is_exactly_compatible() {
        assert_v10_golden_fixture();
    }

    #[test]
    fn v11_golden_fixture_is_exactly_compatible() {
        assert_v11_golden_fixture();
    }

    #[test]
    fn v13_cache_golden_fixture_is_exactly_compatible() {
        assert_v13_cache_golden_fixture();
    }

    #[test]
    fn v14_cache_lifecycle_fixture_is_exactly_compatible() {
        assert_v14_cache_golden_fixture();
    }

    #[test]
    fn v15_lcm_lifecycle_fixture_is_exactly_compatible() {
        assert_v15_lcm_golden_fixture();
    }

    #[test]
    fn legacy_cache_observation_remains_readable_without_attribution() {
        assert_legacy_cache_observation_is_readable();
    }

    #[test]
    fn unattributed_output_fixtures_are_rejected_by_v6() {
        assert_unattributed_output_fixtures_are_rejected();
    }

    #[test]
    fn v1_golden_fixture_is_rejected_by_the_current_schema() {
        assert_v1_fixture_rejected_by_current_schema();
    }

    #[test]
    fn legacy_cache_plan_diagnostics_default_to_absent() {
        use agent_runtime::context::{CachePlan, FragmentId};
        let value: Value =
            serde_json::from_str(include_str!("fixtures/cache-plan-legacy.json")).unwrap();
        let mut plan: CachePlan = serde_json::from_value(value.clone()).unwrap();
        assert!(plan.first_changed_fragment().is_none());
        let encoded = serde_json::to_value(&plan).unwrap();
        assert!(encoded.get("first_changed_fragment").is_none());
        for (key, original) in value.as_object().unwrap() {
            if key != "provider_cache" {
                assert_eq!(&encoded[key], original);
            }
        }
        let fingerprint = plan.fingerprint();
        plan.first_changed_fragment = Some(FragmentId::new("instruction.one"));
        let encoded = serde_json::to_value(&plan).unwrap();
        assert_eq!(encoded["first_changed_fragment"], "instruction.one");
        assert_eq!(plan.fingerprint(), fingerprint);
        assert_eq!(serde_json::from_value::<CachePlan>(encoded).unwrap(), plan);
    }

    #[test]
    fn legacy_cache_plan_events_roundtrip_and_new_diagnostics_are_optional() {
        let expected: Value = serde_json::from_str(include_str!(
            "fixtures/event-envelope-legacy-cache-plan.json"
        ))
        .unwrap();
        let mut events: Vec<EventEnvelope> = serde_json::from_value(expected.clone()).unwrap();
        assert!(matches!(
            &events[0].payload,
            RuntimeEvent::CachePlanChanged {
                first_changed_fragment: None,
                request_divergence: None,
                ..
            }
        ));
        assert_eq!(serde_json::to_value(&events).unwrap(), expected);
        if let RuntimeEvent::CachePlanChanged {
            first_changed_fragment,
            request_divergence,
            ..
        } = &mut events[0].payload
        {
            *first_changed_fragment = Some("instruction.one".into());
            *request_divergence = Some(agent_runtime_core::event::RequestDivergence {
                change_kind: agent_runtime_core::event::RequestChangeKind::Changed,
                shared_prefix_segments: 1,
                shared_prefix_tokens: 10,
                previous_segment_count: 2,
                previous_fragment_kind: Some("tool_result".into()),
                previous_fragment_id: Some("history:1".into()),
                current_fragment_kind: Some("tool_result".into()),
                current_fragment_id: Some("history:1".into()),
            });
        }
        let encoded = serde_json::to_value(&events).unwrap();
        assert_eq!(
            encoded[0]["payload"]["request_divergence"]["change_kind"],
            "changed"
        );
        assert_eq!(
            encoded[0]["payload"]["first_changed_fragment"],
            "instruction.one"
        );
        assert_eq!(
            serde_json::from_value::<Vec<EventEnvelope>>(encoded).unwrap(),
            events
        );
    }
}
