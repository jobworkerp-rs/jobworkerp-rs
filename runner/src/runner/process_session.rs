//! Processes started as the leader of a session of their own, so that a
//! cancelled or abandoned job stops every process they started.

use std::process::{ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// SIGKILL rounds; each one also catches processes forked during the previous.
const KILL_ROUNDS: usize = 3;
/// Pause between SIGKILL rounds so that a process forked just before a round
/// shows up in the next listing.
const KILL_ROUND_INTERVAL: Duration = Duration::from_millis(20);

/// The started command. Dropping it kills every process of its session, unless
/// the command finished ([`SessionChild::release`]).
#[derive(Debug)]
pub(crate) struct SessionChild {
    child: Child,
    leader: u32,
    session: SessionGuard,
}

impl SessionChild {
    /// Starts `command` in a new session with its output piped. A stop gives
    /// its processes `stop_grace` to exit after SIGTERM.
    ///
    /// A separate process group alone would make the command a background job
    /// of the worker's terminal, where a process opening /dev/tty (an ssh or git
    /// credential prompt) stops until the job times out. A new session has no
    /// controlling terminal, so opening /dev/tty fails at once instead.
    pub(crate) fn spawn(command: &mut Command, stop_grace: Duration) -> std::io::Result<Self> {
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
            session: SessionGuard::new(leader, stop_grace),
        })
    }

    pub(crate) fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// The pid of the command, which is also the id of its session.
    pub(crate) fn pid(&self) -> u32 {
        self.leader
    }

    /// A handle for stopping the session from outside the code that owns this.
    pub(crate) fn handle(&self) -> SessionHandle {
        self.session.handle()
    }

    /// Waits for the command itself to exit; the processes it started may still
    /// be running and are stopped if the job is cancelled afterwards.
    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        self.session.mark_leader_reaped();
        status
    }

    /// Reads the whole output of the command as bytes, then waits for it like
    /// [`SessionChild::wait`].
    pub(crate) async fn wait_with_output(&mut self) -> std::io::Result<Output> {
        let mut stdout = take_pipe(self.child.stdout.take(), "stdout")?;
        let mut stderr = take_pipe(self.child.stderr.take(), "stderr")?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
        let status = self.wait().await?;
        Ok(Output {
            status,
            stdout: out,
            stderr: err,
        })
    }

    /// Leaves the processes the finished command started running: a command may
    /// start a daemon on purpose.
    pub(crate) fn release(&mut self) {
        self.session.release();
    }

    /// Stops every process of the session: SIGTERM, then SIGKILL to those left
    /// after the grace period.
    pub(crate) async fn stop(&mut self) {
        self.session.stop().await;
        self.reap().await;
    }

    /// Stops every process of the session without a grace period.
    pub(crate) async fn kill(&mut self) {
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

/// Stops every process of a session. A job-control shell puts its background
/// jobs in their own process groups, so signalling the leader's group would
/// miss them; the session id reaches all of them. Dropping it kills what is
/// left unless the session was stopped or released.
#[derive(Debug)]
pub(crate) struct SessionGuard {
    leader: u32,
    /// Shared with the [`SessionHandle`]s of the guard, so that a guard made
    /// elsewhere sees that the owner waited for the leader.
    leader_reaped: Arc<AtomicBool>,
    /// Set once the session is known to be gone or is released, so that a
    /// stream dropped in the middle of `stop` still kills what is left.
    stopped: bool,
    stop_grace: Duration,
}

/// A pipe [`SessionChild::spawn`] opened, unless the caller already took it.
fn take_pipe<T>(pipe: Option<T>, name: &str) -> std::io::Result<T> {
    pipe.ok_or_else(|| std::io::Error::other(format!("{name} of the command was already taken")))
}

impl SessionGuard {
    pub(crate) fn new(leader: u32, stop_grace: Duration) -> Self {
        Self {
            leader,
            leader_reaped: Arc::new(AtomicBool::new(false)),
            stopped: false,
            stop_grace,
        }
    }

    /// Records that the leader was waited for, after which its pid may be reused.
    pub(crate) fn mark_leader_reaped(&mut self) {
        self.leader_reaped.store(true, Ordering::SeqCst);
    }

    fn leader_reaped(&self) -> bool {
        self.leader_reaped.load(Ordering::SeqCst)
    }

    /// A handle for stopping the session from outside the code that owns it.
    pub(crate) fn handle(&self) -> SessionHandle {
        SessionHandle {
            leader: self.leader,
            leader_reaped: self.leader_reaped.clone(),
        }
    }

    /// Leaves the processes of the session running when the guard is dropped.
    pub(crate) fn release(&mut self) {
        self.stopped = true;
    }

    /// Lists the session off the async worker threads: a listing reads the
    /// whole process table.
    async fn members(&self) -> Vec<u32> {
        let (leader, leader_reaped) = (self.leader, self.leader_reaped());
        tokio::task::spawn_blocking(move || session_members(leader, leader_reaped))
            .await
            .unwrap_or_default()
    }

    /// Which of `pids` are still running in the session; reads only those.
    async fn still_running(&self, pids: Vec<u32>) -> Vec<u32> {
        let leader = self.leader;
        tokio::task::spawn_blocking(move || running_members(leader, &pids))
            .await
            .unwrap_or_default()
    }

    /// SIGTERM to every process of the session, then SIGKILL to those left after
    /// the grace period.
    pub(crate) async fn stop(&mut self) {
        self.stop_within(self.stop_grace).await;
    }

    /// Stops the session without a grace period.
    pub(crate) async fn kill(&mut self) {
        self.stop_within(Duration::ZERO).await;
    }

    async fn stop_within(&mut self, grace: Duration) {
        if self.stopped {
            return;
        }
        if !grace.is_zero() {
            let mut remaining = self.members().await;
            signal_all(&remaining, Signal::SIGTERM);
            let deadline = tokio::time::Instant::now() + grace;
            while !remaining.is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(STOP_POLL_INTERVAL).await;
                remaining = self.still_running(remaining).await;
            }
        }
        // Full listings here also catch processes forked during the grace period.
        for _ in 0..KILL_ROUNDS {
            let members = self.members().await;
            if members.is_empty() {
                break;
            }
            signal_all(&members, Signal::SIGKILL);
            tokio::time::sleep(KILL_ROUND_INTERVAL).await;
        }
        self.stopped = true;
    }
}

/// Stops a session from outside the code that owns it. It follows the owner's
/// guard: once the owner waited for the leader, the leader's pid is no longer
/// trusted, as it may belong to another process by then.
#[derive(Debug, Clone)]
pub(crate) struct SessionHandle {
    leader: u32,
    leader_reaped: Arc<AtomicBool>,
}

impl SessionHandle {
    pub(crate) fn pid(&self) -> u32 {
        self.leader
    }

    /// A guard for stopping the session now; it shares the owner's state.
    pub(crate) fn guard(&self, stop_grace: Duration) -> SessionGuard {
        SessionGuard {
            leader: self.leader,
            leader_reaped: self.leader_reaped.clone(),
            stopped: false,
            stop_grace,
        }
    }

    #[cfg(test)]
    pub(crate) fn leader_reaped(&self) -> bool {
        self.leader_reaped.load(Ordering::SeqCst)
    }

    /// A handle to a session whose leader `pid` was already waited for.
    #[cfg(test)]
    pub(crate) fn reaped(leader: u32) -> Self {
        Self {
            leader,
            leader_reaped: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl Drop for SessionGuard {
    // Drop cannot wait for a graceful exit, and a task spawned while the
    // runtime shuts down may never run, so the session is killed right away.
    fn drop(&mut self) {
        if !self.stopped {
            signal_all(
                &session_members(self.leader, self.leader_reaped()),
                Signal::SIGKILL,
            );
        }
    }
}

fn session_members(leader: u32, leader_reaped: bool) -> Vec<u32> {
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, member_refresh_kind());
    session_targets(leader, leader_reaped, process_entries(&system))
}

fn running_members(leader: u32, pids: &[u32]) -> Vec<u32> {
    let pids: Vec<sysinfo::Pid> = pids
        .iter()
        .map(|pid| sysinfo::Pid::from_u32(*pid))
        .collect();
    let mut system = System::new();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, member_refresh_kind());
    // These pids were listed while the session was known to exist, so the
    // pid-reuse check of a full listing is not needed.
    session_targets(leader, false, process_entries(&system))
}

/// Only the session id and the state are needed, both from the basic stats.
/// Threads are left out: a signal sent to a process reaches all its threads,
/// and listing them multiplies the /proc reads by the thread count.
fn member_refresh_kind() -> ProcessRefreshKind {
    ProcessRefreshKind::nothing().without_tasks()
}

fn process_entries(system: &System) -> impl Iterator<Item = ProcessEntry> + '_ {
    system.processes().values().map(|process| ProcessEntry {
        pid: process.pid().as_u32(),
        session: process.session_id().map(|sid| sid.as_u32()),
        zombie: process.status() == ProcessStatus::Zombie,
    })
}

fn signal_all(pids: &[u32], signal: Signal) {
    for pid in pids {
        if let Ok(pid) = i32::try_from(*pid) {
            // The process may have exited since it was listed.
            let _ = kill(Pid::from_raw(pid), signal);
        }
    }
}

/// A process as seen when listing a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ProcessEntry {
    pid: u32,
    session: Option<u32>,
    zombie: bool,
}

/// Processes to stop in the session led by `leader`.
///
/// Linux does not reuse a pid while it is still the session id of a process.
/// Once the leader has been reaped, a process whose pid equals the leader's
/// therefore means no process of this session is left, and the session id now
/// names an unrelated session that must not be touched.
fn session_targets(
    leader: u32,
    leader_reaped: bool,
    processes: impl IntoIterator<Item = ProcessEntry>,
) -> Vec<u32> {
    let processes: Vec<ProcessEntry> = processes.into_iter().collect();
    if leader_reaped && processes.iter().any(|p| p.pid == leader) {
        return Vec::new();
    }
    processes
        .into_iter()
        .filter(|p| p.session == Some(leader) && !p.zombie)
        .map(|p| p.pid)
        .collect()
}

/// Helpers for tests that check which processes of a session are left.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::Path;
    use std::time::Duration;

    pub(crate) const WAIT: Duration = Duration::from_secs(10);

    pub(crate) async fn read_pid(path: &Path) -> i32 {
        tokio::time::timeout(WAIT, async {
            loop {
                if let Ok(text) = std::fs::read_to_string(path)
                    && let Ok(pid) = text.trim().parse()
                {
                    return pid;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("pid file is written")
    }

    /// Whether `pid` is still running. A zombie has already exited: an orphan is
    /// reaped by PID 1, which in a container without an init (such as a CI job)
    /// never happens, so it is not counted as running.
    pub(crate) fn alive(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|stat| {
                // The state follows the command name, which is in parentheses.
                let (_, rest) = stat.rsplit_once(')')?;
                rest.trim_start().chars().next()
            })
            .is_some_and(|state| state != 'Z')
    }

    pub(crate) async fn assert_stopped(pid: i32) {
        let stopped = tokio::time::timeout(WAIT, async {
            while alive(pid) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if stopped.is_err() {
            kill_now(pid);
            panic!("process {pid} of the session is still running");
        }
    }

    pub(crate) fn kill_now(pid: i32) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(pid: u32, session: u32) -> ProcessEntry {
        ProcessEntry {
            pid,
            session: Some(session),
            zombie: false,
        }
    }

    #[test]
    fn a_live_leader_and_its_session_are_stopped() {
        let processes = [entry(10, 10), entry(11, 10), entry(12, 10), entry(20, 20)];
        let mut targets = session_targets(10, false, processes);
        targets.sort();
        assert_eq!(targets, vec![10, 11, 12]);
    }

    #[test]
    fn processes_left_after_the_leader_was_reaped_are_stopped() {
        let processes = [entry(11, 10), entry(20, 20)];
        assert_eq!(session_targets(10, true, processes), vec![11]);
    }

    #[test]
    fn a_reused_leader_pid_means_the_session_is_gone() {
        // The leader was reaped and its pid now leads an unrelated session.
        let processes = [entry(10, 10), entry(11, 10)];
        assert!(session_targets(10, true, processes).is_empty());
    }

    #[test]
    fn zombies_and_other_sessions_are_left_alone() {
        let processes = [
            ProcessEntry {
                pid: 11,
                session: Some(10),
                zombie: true,
            },
            ProcessEntry {
                pid: 12,
                session: None,
                zombie: false,
            },
            entry(13, 30),
        ];
        assert!(session_targets(10, false, processes).is_empty());
    }
}
