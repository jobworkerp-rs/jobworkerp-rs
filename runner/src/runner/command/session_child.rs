//! A command started as the leader of a session of its own, so that a cancelled
//! or abandoned job stops every process the command started.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::{Child, Command};

use super::session::{SessionGuard, SessionHandle};

/// Time the processes of a cancelled command get to exit after SIGTERM.
pub(super) const STOP_GRACE: Duration = Duration::from_secs(5);
/// The same, when a streaming command is cancelled from outside its stream.
pub(super) const STREAM_STOP_GRACE: Duration = Duration::from_millis(500);

/// The started command. Dropping it kills every process of its session, unless
/// the command finished ([`SessionChild::release`]).
#[derive(Debug)]
pub(super) struct SessionChild {
    child: Child,
    leader: u32,
    session: SessionGuard,
}

impl SessionChild {
    /// Starts `command` in a new session with its output piped.
    ///
    /// A separate process group alone would make the command a background job
    /// of the worker's terminal, where a process opening /dev/tty (an ssh or git
    /// credential prompt) stops until the job times out. A new session has no
    /// controlling terminal, so opening /dev/tty fails at once instead.
    pub(super) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        // SAFETY: the closure runs in the forked child before exec and only calls
        // setsid, which is async-signal-safe, without allocating.
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()
                    .map(drop)
                    .map_err(std::io::Error::from)
            });
        }
        let child = command
            .kill_on_drop(true)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let leader = child
            .id()
            .ok_or_else(|| std::io::Error::other("started process has no pid"))?;
        Ok(Self {
            child,
            leader,
            session: SessionGuard::new(leader, STOP_GRACE),
        })
    }

    pub(super) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// The pid of the command, which is also the id of its session.
    pub(super) fn pid(&self) -> u32 {
        self.leader
    }

    /// A handle for stopping the session from outside the code that owns this.
    pub(super) fn handle(&self) -> SessionHandle {
        self.session.handle()
    }

    /// Waits for the command itself to exit; the processes it started may still
    /// be running and are stopped if the job is cancelled afterwards.
    pub(super) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        self.session.mark_leader_reaped();
        status
    }

    /// Leaves the processes the finished command started running: a command may
    /// start a daemon on purpose.
    pub(super) fn release(&mut self) {
        self.session.release();
    }

    /// Stops every process of the session: SIGTERM, then SIGKILL to those left
    /// after the grace period.
    pub(super) async fn stop(&mut self) {
        self.session.stop().await;
        self.reap().await;
    }

    /// Stops every process of the session without a grace period.
    pub(super) async fn kill(&mut self) {
        self.session.kill().await;
        self.reap().await;
    }

    async fn reap(&mut self) {
        if let Err(e) = self.child.kill().await {
            tracing::debug!("command already reaped: {e}");
        }
        self.session.mark_leader_reaped();
    }
}
