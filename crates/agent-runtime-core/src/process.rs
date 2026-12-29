//! Shared child ownership for the opt-in process adapters.

use std::io;
use std::process::ExitStatus;
#[cfg(unix)]
use std::time::Duration;

use process_wrap::tokio::{ChildWrapper, CommandWrap};
#[cfg(unix)]
use rustix::process::{Pid, WaitId, WaitIdOptions, getpgid, getpgrp, waitid};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};

/// Never expose a waitable handle: the group must be signalled *before* the
/// leader is reaped, even if it exited while a descendant held a pipe open.
#[derive(Debug)]
pub struct ChildGroup {
    child: Option<Box<dyn ChildWrapper>>,
}

impl ChildGroup {
    pub fn spawn(command: Command) -> io::Result<Self> {
        let mut command = CommandWrap::from(command);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        command
            .wrap(process_wrap::tokio::KillOnDrop)
            .wrap(process_wrap::tokio::JobObject);
        Ok(Self {
            child: Some(command.spawn()?),
        })
    }

    fn child(&mut self) -> &mut dyn ChildWrapper {
        self.child.as_deref_mut().expect("only taken in Drop")
    }

    pub fn stdin(&mut self) -> Option<ChildStdin> {
        self.child().stdin().take()
    }

    pub fn stdout(&mut self) -> Option<ChildStdout> {
        self.child().stdout().take()
    }

    pub fn stderr(&mut self) -> Option<ChildStderr> {
        self.child().stderr().take()
    }

    pub fn id(&self) -> Option<u32> {
        self.child.as_ref()?.id()
    }

    /// Give CLI helpers a chance to handle TERM before forcing the group down.
    #[cfg(unix)]
    pub async fn terminate(&mut self) {
        if child_group(self.id()).is_some()
            && self
                .child()
                .signal(rustix::process::Signal::TERM.as_raw())
                .is_ok()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn start_kill(&mut self) {
        #[cfg(unix)]
        if child_group(self.id()).is_none() {
            return;
        }
        let _ = self.child().start_kill();
    }

    pub async fn kill(&mut self) -> io::Result<ExitStatus> {
        self.start_kill();
        self.child().wait().await
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        // process-wrap remembers the numeric pgid even after wait(). Observe
        // exit without reaping so no unrelated process can reuse that number
        // between observing the status and killing leftover group members.
        #[cfg(unix)]
        if let Some(id) = self.id() {
            let pid = Pid::from_raw(id as i32).ok_or_else(|| io::Error::other("invalid pid"))?;
            while !exited(pid)? {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            return self.kill().await;
        }
        #[cfg(windows)]
        {
            // Waiting on the job itself would wait for the helpers too. The
            // job handle, unlike a Unix pgid, stays valid after leader exit.
            self.child().inner_mut().wait().await?;
            self.child().start_kill()?;
        }
        self.child().wait().await
    }
}

#[cfg(unix)]
fn exited(pid: Pid) -> io::Result<bool> {
    let flags = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT | WaitIdOptions::NOHANG;
    Ok(rustix::io::retry_on_intr(|| waitid(WaitId::Pid(pid), flags))?.is_some())
}

#[cfg(unix)]
pub fn child_group(id: Option<u32>) -> Option<Pid> {
    let pid = i32::try_from(id?).ok().filter(|pid| *pid > 1)?;
    let pgid = Pid::from_raw(pid)?;
    // macOS can stop reporting the group during exit, even before the
    // status is available. A successful WNOWAIT (including "not ready")
    // still proves ownership. Never signal on ECHILD or a foreign group.
    exited(pgid).ok()?;
    let private = match getpgid(Some(pgid)) {
        Ok(group) => group == pgid,
        Err(error) => error == rustix::io::Errno::SRCH,
    };
    (pgid != getpgrp() && private).then_some(pgid)
}

impl Drop for ChildGroup {
    fn drop(&mut self) {
        if self.id().is_none() {
            return;
        }
        self.start_kill();
        // Aborted futures may be dropping during runtime shutdown. Reap the
        // leader even if Tokio's orphan queue will never be polled again.
        #[cfg(unix)]
        if let Ok(None) = self.child().inner_mut().try_wait() {
            let mut child = self.child.take().unwrap();
            let _ = std::thread::Builder::new().spawn(move || {
                while let Ok(None) = child.inner_mut().try_wait() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    // Simulate a wrapper whose retained group number belongs to someone else
    // the instant the direct child is reaped. No need to force real PID reuse.
    #[derive(Debug)]
    struct CheckSignal(Box<dyn ChildWrapper>);

    impl ChildWrapper for CheckSignal {
        fn inner(&self) -> &dyn ChildWrapper {
            self.0.as_ref()
        }
        fn inner_mut(&mut self) -> &mut dyn ChildWrapper {
            self.0.as_mut()
        }
        fn into_inner(self: Box<Self>) -> Box<dyn ChildWrapper> {
            self.0
        }
        fn start_kill(&mut self) -> io::Result<()> {
            assert!(self.id().is_some(), "signalled a released group number");
            self.0.start_kill()
        }
    }

    #[tokio::test]
    async fn reaping_revokes_group_signals_without_losing_status() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 42"]);
        let mut group = ChildGroup::spawn(command).unwrap();
        group.child = group
            .child
            .take()
            .map(|inner| Box::new(CheckSignal(inner)) as _);
        assert_eq!(group.wait().await.unwrap().code(), Some(42));
        assert_eq!(group.id(), None);
        assert_eq!(group.kill().await.unwrap().code(), Some(42));
        drop(group);
    }

    #[test]
    fn dropping_outside_a_runtime_still_reaps_the_leader() {
        let group = {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _entered = rt.enter();
            let mut command = Command::new("/bin/sleep");
            command.arg("10");
            ChildGroup::spawn(command).unwrap()
        };
        let leader = Pid::from_raw(group.id().unwrap() as i32).unwrap();
        drop(group);
        for _ in 0..200 {
            if rustix::process::test_kill_process(leader) == Err(rustix::io::Errno::SRCH) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("leader {leader} was not reaped");
    }
}

#[cfg(all(test, windows))]
#[tokio::test]
async fn job_cleanup_closes_inherited_output_and_preserves_leader_status() {
    use tokio::io::AsyncReadExt;
    let mut command = Command::new("cmd");
    command
        .args(["/D", "/C", "start /B ping -n 30 127.0.0.1 & exit /B 7"])
        .stdout(std::process::Stdio::piped());
    let mut group = ChildGroup::spawn(command).unwrap();
    let mut pipe = group.stdout().unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        assert_eq!(group.wait().await.unwrap().code(), Some(7));
        pipe.read_to_end(&mut Vec::new()).await.unwrap();
    })
    .await
    .expect("job member held stdout open");
}
