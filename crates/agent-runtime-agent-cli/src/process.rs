//! Supervising one CLI process for one turn.
//!
//! Every adapter launches its CLI the same way: direct argv (no shell), stdin
//! closed so the CLI never waits for piped input, stdout read as JSON lines,
//! stderr drained so the child cannot block and kept only as a bounded tail for
//! failure messages. The process leads its own process group so cancellation
//! reaches the MCP servers and tools it spawned, not just the CLI itself.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};

use agent_runtime::agent::external::{ExternalAgentEvent, ExternalTurnStream};
use agent_runtime_core::cancel::Cancellation;
use agent_runtime_core::error::RuntimeError;
use agent_runtime_core::process::ChildGroup;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

/// Longest stdout line accepted from a CLI. A transcript line carrying a
/// large tool result can be big; anything past this is a broken stream.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// How much of stderr is kept for a failure message.
pub const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Turns a CLI's stdout lines into normalized events.
pub trait LineDecoder: Send + 'static {
    /// Decodes one stdout line. Lines that are not JSON or not understood
    /// should be ignored, not treated as failure: CLIs interleave notices.
    fn decode(&mut self, line: &str) -> Vec<ExternalAgentEvent>;

    /// Called at EOF when no terminal event was produced. Returns the events
    /// that close the turn; must end with a terminal event.
    fn finish(&mut self, exit: ProcessExit) -> Vec<ExternalAgentEvent>;
}

/// How the process ended, for [`LineDecoder::finish`].
#[derive(Debug, Clone, Default)]
pub struct ProcessExit {
    /// Exit code, if the process exited normally.
    pub code: Option<i32>,
    /// Last bytes of stderr, lossily decoded.
    pub stderr_tail: String,
}

impl ProcessExit {
    /// A failure message naming the exit and the stderr tail.
    pub fn failure_message(&self, cli: &str) -> String {
        let status = match self.code {
            Some(code) => format!("exited with status {code}"),
            None => "was terminated by a signal".to_owned(),
        };
        let tail = self.stderr_tail.trim();
        if tail.is_empty() {
            format!("{cli} {status} without finishing the turn")
        } else {
            format!("{cli} {status} without finishing the turn: {tail}")
        }
    }
}

/// A fully resolved launch.
#[derive(Clone)]
pub struct Launch {
    /// Executable.
    pub program: PathBuf,
    /// Arguments, passed directly without a shell.
    pub args: Vec<String>,
    /// Working directory.
    pub cwd: PathBuf,
    /// Variables added to the inherited environment.
    pub env: BTreeMap<String, String>,
    /// Variables removed from the inherited environment.
    pub env_remove: Vec<String>,
}

impl std::fmt::Debug for Launch {
    // Env values can be credentials: show names only.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Launch")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &self.env.keys().collect::<Vec<_>>())
            .field("env_remove", &self.env_remove)
            .finish()
    }
}

/// Starts the process and streams decoded events until a terminal one.
///
/// `guard` is held until the stream ends, so per-turn resources (generated
/// config directories, bridge registrations) live exactly as long as the CLI.
pub fn run<D, G>(
    cli: &'static str,
    launch: Launch,
    mut decoder: D,
    cancel: Cancellation,
    guard: G,
) -> Result<ExternalTurnStream, RuntimeError>
where
    D: LineDecoder,
    G: Send + 'static,
{
    let mut command = Command::new(&launch.program);
    command
        .args(&launch.args)
        .current_dir(&launch.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for name in &launch.env_remove {
        command.env_remove(name);
    }
    command.envs(&launch.env);

    let mut child = ChildGroup::spawn(command).map_err(|error| {
        RuntimeError::config(format!(
            "could not start {cli} ({}): {error}",
            launch.program.display()
        ))
    })?;
    let stdout = child.stdout().expect("stdout is piped");
    let mut stderr = child.stderr().expect("stderr is piped");

    let stderr_tail = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stderr_sink = stderr_tail.clone();
    let stderr_task = tokio::spawn(async move {
        let mut buffer = [0_u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut tail = stderr_sink.lock().expect("stderr tail poisoned");
                    tail.extend_from_slice(&buffer[..read]);
                    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
                    tail.drain(..excess);
                }
            }
        }
    });

    let stream = async_stream::stream! {
        let _guard = guard;
        let mut lines = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    kill_group(&mut child).await;
                    // The driver maps any event after cancellation to a
                    // cancelled finish.
                    yield ExternalAgentEvent::Failed { message: format!("{cli} turn cancelled") };
                    return;
                }
                read = lines.read_until(b'\n', &mut line) => read,
            };
            match read {
                Ok(0) => break,
                Ok(_) if line.len() > MAX_LINE_BYTES => {
                    kill_group(&mut child).await;
                    yield ExternalAgentEvent::Failed {
                        message: format!("{cli} wrote a stdout line over {MAX_LINE_BYTES} bytes"),
                    };
                    return;
                }
                Ok(_) => {
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim();
                    if text.is_empty() {
                        continue;
                    }
                    for event in decoder.decode(text) {
                        // A consumer may stop polling as soon as it sees a terminal.
                        if event.is_terminal() {
                            kill_group(&mut child).await;
                            yield event;
                            return;
                        }
                        yield event;
                    }
                }
                Err(error) => {
                    kill_group(&mut child).await;
                    yield ExternalAgentEvent::Failed {
                        message: format!("could not read {cli} output: {error}"),
                    };
                    return;
                }
            }
        }
        let code = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                kill_group(&mut child).await;
                yield ExternalAgentEvent::Failed { message: format!("{cli} turn cancelled") };
                return;
            }
            status = child.wait() => status.ok().and_then(|status| status.code()),
        };
        let _ = stderr_task.await;
        let tail = stderr_tail.lock().expect("stderr tail poisoned").clone();
        let exit = ProcessExit {
            code,
            stderr_tail: String::from_utf8_lossy(&tail).into_owned(),
        };
        for event in decoder.finish(exit) {
            let terminal = event.is_terminal();
            yield event;
            if terminal {
                break;
            }
        }
    };
    Ok(Box::pin(stream))
}

async fn kill_group(child: &mut ChildGroup) {
    #[cfg(unix)]
    child.terminate().await;
    let _ = child.kill().await;
}

#[cfg(any(feature = "claude", feature = "codex"))]
pub(crate) async fn output(mut command: Command) -> std::io::Result<std::process::Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = ChildGroup::spawn(command)?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out = child.stdout().expect("piped stdout");
    let mut err = child.stderr().expect("piped stderr");
    let (status, _, _) = tokio::try_join!(
        child.wait(),
        out.read_to_end(&mut stdout),
        err.read_to_end(&mut stderr)
    )?;
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    struct Lines;

    impl LineDecoder for Lines {
        fn decode(&mut self, line: &str) -> Vec<ExternalAgentEvent> {
            if line == "done" {
                vec![ExternalAgentEvent::Completed]
            } else {
                vec![ExternalAgentEvent::Text {
                    text: line.to_owned(),
                }]
            }
        }

        fn finish(&mut self, exit: ProcessExit) -> Vec<ExternalAgentEvent> {
            vec![ExternalAgentEvent::Failed {
                message: exit.failure_message("sh"),
            }]
        }
    }

    fn sh(script: &str) -> Launch {
        Launch {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            env_remove: Vec::new(),
        }
    }

    async fn collect(launch: Launch, cancel: Cancellation) -> Vec<ExternalAgentEvent> {
        run("sh", launch, Lines, cancel, ())
            .expect("spawns")
            .collect()
            .await
    }

    #[tokio::test]
    async fn stops_at_the_first_terminal() {
        let events = collect(sh("echo a; echo done; echo late"), Cancellation::new()).await;
        assert_eq!(
            events,
            vec![
                ExternalAgentEvent::Text {
                    text: "a".to_owned()
                },
                ExternalAgentEvent::Completed
            ]
        );
    }

    #[tokio::test]
    async fn eof_without_terminal_reports_exit_and_stderr() {
        let events = collect(sh("echo boom >&2; exit 3"), Cancellation::new()).await;
        let [ExternalAgentEvent::Failed { message }] = events.as_slice() else {
            panic!("unexpected events: {events:?}");
        };
        assert!(message.contains("status 3"), "{message}");
        assert!(message.contains("boom"), "{message}");
    }

    #[tokio::test]
    async fn cancellation_ends_a_running_turn() {
        let cancel = Cancellation::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            trigger.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
        });
        let events = collect(sh("echo a; sleep 30"), cancel).await;
        assert!(matches!(
            events.last(),
            Some(ExternalAgentEvent::Failed { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn signal_exit_is_not_an_exit_code_even_with_an_inherited_stderr() {
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            collect(
                sh("/bin/sleep 10 >/dev/null & kill -TERM $$"),
                Cancellation::new(),
            ),
        )
        .await
        .expect("did not close the descendant's stderr");
        assert!(
            matches!(events.as_slice(), [ExternalAgentEvent::Failed { message }] if message.contains("terminated by a signal"))
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_and_cancel_kill_stubborn_writers_after_leader_exit() {
        use rustix::process::{Pid, test_kill_process};
        use std::time::Duration;

        for cancel_turn in [false, true] {
            let cancel = Cancellation::new();
            let launch = sh("trap '' TERM; /bin/sleep 10 & echo $$ $!; exit 0");
            let mut stream = run("sh", launch, Lines, cancel.clone(), ()).unwrap();
            let Some(ExternalAgentEvent::Text { text }) = stream.next().await else {
                panic!("missing process ids");
            };
            let (leader, writer) = text.split_once(' ').unwrap();
            let leader = Pid::from_raw(leader.parse().unwrap()).unwrap();
            let writer = Pid::from_raw(writer.parse().unwrap()).unwrap();
            if cancel_turn {
                cancel.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
                assert!(matches!(
                    stream.next().await,
                    Some(ExternalAgentEvent::Failed { .. })
                ));
            }
            drop(stream);
            tokio::time::timeout(Duration::from_secs(2), async {
                while test_kill_process(leader).is_ok() || test_kill_process(writer).is_ok() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("leader or descendant was left behind");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancellation_after_stdout_eof_interrupts_the_exit_wait() {
        use std::time::Duration;
        let cancel = Cancellation::new();
        let mut stream = run(
            "sh",
            sh("exec 1>&-; /bin/sleep 10"),
            Lines,
            cancel.clone(),
            (),
        )
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), stream.next())
                .await
                .is_err()
        );
        cancel.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
        let event = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .unwrap();
        assert!(
            matches!(event, Some(ExternalAgentEvent::Failed { message }) if message.contains("cancelled"))
        );
    }

    #[cfg(all(unix, any(feature = "claude", feature = "codex")))]
    #[tokio::test]
    async fn preflight_preserves_status_and_closes_inherited_pipes() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "echo version; /bin/sleep 10 & exit 7"]);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), output(command))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout, b"version\n");
    }

    #[tokio::test]
    async fn stdin_is_closed() {
        let events = collect(sh("cat; echo done"), Cancellation::new()).await;
        assert_eq!(events, vec![ExternalAgentEvent::Completed]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn group_cleanup_does_not_signal_the_parent_group() {
        // A fresh group contains both the shell supervisor and the probe. If
        // cleanup ever signals pgid 0, the shell records it and the probe dies;
        // the actual test harness remains outside that sacrificial group.
        let marker =
            std::env::temp_dir().join(format!("cli-parent-signal-{}", uuid::Uuid::new_v4()));
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap 'printf SIGTERM > \"$1\"' TERM; \"$2\" --exact process::tests::group_signal_probe --ignored --test-threads=1; status=$?; if [ -e \"$1\" ]; then exit 90; fi; exit \"$status\"",
                "probe-supervisor",
            ])
            .arg(&marker)
            .arg(std::env::current_exe().expect("test binary"))
            .process_group(0)
            .kill_on_drop(true);
        let output = tokio::time::timeout(std::time::Duration::from_secs(15), command.output())
            .await
            .expect("probe timeout")
            .expect("probe supervisor");
        let parent_signaled = marker.exists();
        let _ = std::fs::remove_file(marker);
        assert!(!parent_signaled, "cleanup sent SIGTERM to its parent group");
        assert!(
            output.status.success(),
            "probe failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "run in a sacrificial group by group_cleanup_does_not_signal_the_parent_group"]
    async fn group_signal_probe() {
        use agent_runtime_core::process::child_group;
        use rustix::process::{Pid, getpgid, getpgrp};
        use std::time::Duration;

        // An inherited-group child must never authorize group signaling.
        let mut sibling = Command::new("/bin/sleep")
            .arg("15")
            .kill_on_drop(true)
            .spawn()
            .expect("sibling");
        assert_eq!(child_group(sibling.id()), None);

        for terminal in [false, true] {
            let marker =
                std::env::temp_dir().join(format!("cli-child-signal-{}", uuid::Uuid::new_v4()));
            let mut launch = sh(
                r#""$PROBE_BINARY" --exact process::tests::group_signal_descendant --ignored --nocapture --test-threads=1 & wait"#,
            );
            launch
                .env
                .insert("MARKER".to_owned(), marker.to_string_lossy().into_owned());
            launch.env.insert(
                "PROBE_BINARY".to_owned(),
                std::env::current_exe()
                    .expect("test binary")
                    .to_string_lossy()
                    .into_owned(),
            );
            launch
                .env
                .insert("PROBE_TERMINAL".to_owned(), terminal.to_string());
            let cancel = Cancellation::new();
            let mut stream = run("sh", launch, ProbeLines, cancel.clone(), ()).expect("turn");
            let first = stream.next().await;
            let Some(ExternalAgentEvent::Text { text }) = first else {
                panic!("missing descendant pid: {first:?}");
            };
            let descendant = Pid::from_raw(text.parse().expect("descendant pid")).expect("pid");
            let pgid = getpgid(Some(descendant)).expect("descendant group");
            assert_ne!(pgid, getpgrp(), "CLI inherited the harness group");
            // The leader is still owned and unreaped by run().
            assert_eq!(getpgid(Some(pgid)).expect("leader group"), pgid);
            if !terminal {
                assert_eq!(
                    stream.next().await,
                    Some(ExternalAgentEvent::Text {
                        text: "ready".to_owned()
                    })
                );
                cancel.cancel(agent_runtime_core::cancel::CancelReason::UserRequested);
            }
            let events: Vec<_> = stream.collect().await;
            assert!(events.last().is_some_and(ExternalAgentEvent::is_terminal));
            tokio::time::timeout(Duration::from_secs(3), async {
                while std::fs::read_to_string(&marker).ok().as_deref() != Some("SIGTERM") {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("descendant did not receive SIGTERM");
            assert_eq!(
                std::fs::read_to_string(&marker).expect("signal marker"),
                "SIGTERM"
            );
            std::fs::remove_file(marker).expect("remove signal marker");
            assert!(sibling.try_wait().expect("sibling status").is_none());
        }

        // Waiting clears the group authority. Repeated cleanup cannot signal
        // an id which may now have been reused by an unrelated process.
        let mut command = Command::new("/bin/sleep");
        command.arg("15");
        let mut child = ChildGroup::spawn(command).expect("private child");
        let pid = Pid::from_raw(i32::try_from(child.id().expect("child pid")).expect("pid range"))
            .expect("positive pid");
        assert_eq!(child_group(child.id()), Some(pid));
        assert_eq!(getpgid(Some(pid)).expect("private group"), pid);
        kill_group(&mut child).await;
        assert_eq!(child.id(), None);
        assert_eq!(child_group(child.id()), None);
        kill_group(&mut child).await;
        assert!(sibling.try_wait().expect("sibling status").is_none());
        sibling.kill().await.expect("reap sibling");
    }

    #[cfg(unix)]
    struct ProbeLines;

    #[cfg(unix)]
    impl LineDecoder for ProbeLines {
        fn decode(&mut self, line: &str) -> Vec<ExternalAgentEvent> {
            if let Some(pid) = line.strip_prefix("cli-pid:") {
                Lines.decode(pid)
            } else if matches!(line, "ready" | "done") {
                Lines.decode(line)
            } else {
                // Ignore the nested libtest runner's own output.
                Vec::new()
            }
        }

        fn finish(&mut self, exit: ProcessExit) -> Vec<ExternalAgentEvent> {
            Lines.finish(exit)
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "signal-ready descendant run by group_signal_probe"]
    async fn group_signal_descendant() {
        use tokio::signal::unix::{SignalKind, signal};

        // Register before readiness so receipt does not depend on shell trap
        // scheduling or on a sleep process starting before cancellation.
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM listener");
        println!("\ncli-pid:{}", std::process::id());
        if std::env::var("PROBE_TERMINAL").as_deref() == Ok("true") {
            println!("done");
        } else {
            println!("ready");
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), term.recv())
            .await
            .expect("SIGTERM timeout")
            .expect("SIGTERM stream closed");
        let marker = std::env::var_os("MARKER").expect("marker path");
        std::fs::write(marker, "SIGTERM").expect("signal marker");
    }
}
