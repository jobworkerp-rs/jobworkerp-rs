//! A `run_with_client` session: a process started on a pseudo terminal, fed by
//! client input and stopped together with every process of its terminal
//! session.

use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use futures::stream::BoxStream;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use sysinfo::{ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::runner::client_feed::{TerminalInput, spawn_client_feed};
use crate::runner::stream_collect::{ExecEvent, STDOUT};
use crate::runner::terminal_session::TerminalSize;
use crate::runner::{FeedData, sleep_until};

/// After the started process exits, output it left in the terminal is read
/// until the terminal stays quiet this long, so descendants that keep the
/// terminal open do not hold the session.
const DRAIN_QUIET_PERIOD: Duration = Duration::from_millis(200);
/// Upper bound of that reading: a descendant that keeps printing would
/// otherwise never let the terminal go quiet.
const DRAIN_LIMIT: Duration = Duration::from_secs(2);
/// Time the session's processes get to exit after SIGTERM before SIGKILL.
/// Interactive shells ignore SIGTERM, so this is kept short.
const STOP_GRACE: Duration = Duration::from_secs(1);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// SIGKILL rounds; each one also catches processes forked during the previous.
const KILL_ROUNDS: usize = 3;
/// Pause between SIGKILL rounds so that a process forked just before a round
/// shows up in the next listing.
const KILL_ROUND_INTERVAL: Duration = Duration::from_millis(20);
const READ_BUFFER_SIZE: usize = 8192;

/// What happened in a session; the exit also reports the peak memory use.
pub(super) type SessionEvent = ExecEvent<Option<u64>>;

/// How long a session waits for its processes; tests shorten these.
#[derive(Debug, Clone, Copy)]
pub(super) struct SessionTimings {
    pub(super) drain_limit: Duration,
    pub(super) stop_grace: Duration,
}

impl Default for SessionTimings {
    fn default() -> Self {
        Self {
            drain_limit: DRAIN_LIMIT,
            stop_grace: STOP_GRACE,
        }
    }
}

/// The process to start.
#[derive(Debug)]
pub(super) struct SessionCommand {
    pub(super) program: String,
    pub(super) args: Vec<String>,
    pub(super) working_dir: String,
    /// The whole environment of the process.
    pub(super) env: Vec<(OsString, OsString)>,
    pub(super) size: Option<TerminalSize>,
    pub(super) monitor_memory: bool,
}

/// Starts the process on a new terminal and returns its events. The stream
/// owns the process: dropping it stops the session.
pub(super) fn start(
    command: SessionCommand,
    feed: mpsc::Receiver<FeedData>,
    cancel: CancellationToken,
    timeout: Option<Duration>,
    timings: SessionTimings,
) -> Result<BoxStream<'static, SessionEvent>> {
    let (pty, pts) = pty_process::open().context("failed to open a terminal")?;
    if let Some(size) = command.size {
        pty.resize(pty_process::Size::new(size.rows, size.cols))
            .context("failed to set the terminal size")?;
    }
    let mut builder = pty_process::Command::new(&command.program)
        .args(&command.args)
        .kill_on_drop(true)
        .env_clear()
        .envs(command.env);
    if !command.working_dir.is_empty() {
        builder = builder.current_dir(&command.working_dir);
    }
    let mut child = builder
        .spawn(pts)
        .with_context(|| format!("failed to start '{}' on a terminal", command.program))?;
    let leader = child
        .id()
        .ok_or_else(|| anyhow!("started process has no pid"))?;
    let mut session = SessionGuard::new(leader, timings.stop_grace);
    let (mut reader, writer) = pty.into_split();
    let feed_task = spawn_client_feed(feed, TerminalInput(Box::pin(writer)), cancel.clone());
    let memory = command.monitor_memory.then(|| MemoryMonitor::start(leader));
    let deadline = timeout.map(|t| tokio::time::Instant::now() + t);

    let events = async_stream::stream! {
        // Held for the whole session: dropping it stops forwarding client input.
        let _feed_task = feed_task;
        let mut buf = vec![0u8; READ_BUFFER_SIZE];
        let mut output_open = true;
        let exit_code = loop {
            let wake = tokio::select! {
                biased;
                _ = cancel.cancelled() => Wake::Stop(SessionEvent::Cancelled),
                _ = sleep_until(deadline) => Wake::Stop(SessionEvent::TimedOut),
                // Before reading, so that continuous output cannot hide the exit;
                // what is left in the terminal is read afterwards.
                status = child.wait() => match status {
                    Ok(status) => Wake::Exited(status.code()),
                    Err(e) => Wake::Stop(SessionEvent::Failed(
                        anyhow!(e).context("failed to wait for the process"),
                    )),
                },
                read = reader.read(&mut buf), if output_open => read_wake(read),
            };
            match wake {
                Wake::Output(n) => yield SessionEvent::Output {
                    stream: STDOUT,
                    data: buf[..n].to_vec(),
                },
                Wake::Closed => output_open = false,
                Wake::Exited(code) => break code,
                Wake::Stop(event) => {
                    session.stop().await;
                    yield event;
                    return;
                }
            }
        };
        session.mark_leader_reaped();
        let drain_end = tokio::time::Instant::now() + timings.drain_limit;
        while output_open {
            let wake = tokio::select! {
                biased;
                _ = cancel.cancelled() => Wake::Stop(SessionEvent::Cancelled),
                _ = sleep_until(deadline) => Wake::Stop(SessionEvent::TimedOut),
                _ = tokio::time::sleep_until(drain_end) => Wake::Closed,
                read = tokio::time::timeout(DRAIN_QUIET_PERIOD, reader.read(&mut buf)) => {
                    read.map_or(Wake::Closed, read_wake)
                }
            };
            match wake {
                Wake::Output(n) => yield SessionEvent::Output {
                    stream: STDOUT,
                    data: buf[..n].to_vec(),
                },
                Wake::Closed | Wake::Exited(_) => output_open = false,
                Wake::Stop(event) => {
                    session.stop().await;
                    yield event;
                    return;
                }
            }
        }
        // The session ends with its process, as when a terminal is closed.
        session.stop().await;
        let max_memory_usage_kb = match memory {
            Some(memory) => Some(memory.finish().await),
            None => None,
        };
        yield SessionEvent::Exited {
            exit_code,
            extra: max_memory_usage_kb,
        };
    };
    Ok(events.boxed())
}

/// What woke a session loop up.
enum Wake {
    /// This many bytes of output were read into the buffer.
    Output(usize),
    /// No more output will come.
    Closed,
    Exited(Option<i32>),
    /// The session must stop and end with this event.
    Stop(SessionEvent),
}

fn read_wake(read: std::io::Result<usize>) -> Wake {
    match read {
        Ok(0) => Wake::Closed,
        Ok(n) => Wake::Output(n),
        Err(e) if is_terminal_closed(&e) => Wake::Closed,
        Err(e) => Wake::Stop(SessionEvent::Failed(
            anyhow!(e).context("failed to read terminal output"),
        )),
    }
}

/// Linux reports a terminal whose every slave is closed as EIO, not EOF.
fn is_terminal_closed(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(nix::libc::EIO)
}

/// Stops every process of a session. A job-control shell puts its background
/// jobs in their own process groups, so signalling the leader's group would
/// miss them; the session id reaches all of them. Dropping it kills what is
/// left unless the session was stopped or released.
#[derive(Debug)]
pub(super) struct SessionGuard {
    leader: u32,
    /// Shared with the [`SessionHandle`]s of the guard, so that a guard made
    /// elsewhere sees that the owner waited for the leader.
    leader_reaped: Arc<AtomicBool>,
    /// Set once the session is known to be gone or is released, so that a
    /// stream dropped in the middle of `stop` still kills what is left.
    stopped: bool,
    stop_grace: Duration,
}

impl SessionGuard {
    pub(super) fn new(leader: u32, stop_grace: Duration) -> Self {
        Self {
            leader,
            leader_reaped: Arc::new(AtomicBool::new(false)),
            stopped: false,
            stop_grace,
        }
    }

    /// Records that the leader was waited for, after which its pid may be reused.
    pub(super) fn mark_leader_reaped(&mut self) {
        self.leader_reaped.store(true, Ordering::SeqCst);
    }

    fn leader_reaped(&self) -> bool {
        self.leader_reaped.load(Ordering::SeqCst)
    }

    /// A handle for stopping the session from outside the code that owns it.
    pub(super) fn handle(&self) -> SessionHandle {
        SessionHandle {
            leader: self.leader,
            leader_reaped: self.leader_reaped.clone(),
        }
    }

    /// Leaves the processes of the session running when the guard is dropped.
    pub(super) fn release(&mut self) {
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
    pub(super) async fn stop(&mut self) {
        self.stop_within(self.stop_grace).await;
    }

    /// Stops the session without a grace period.
    pub(super) async fn kill(&mut self) {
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
pub(super) struct SessionHandle {
    leader: u32,
    leader_reaped: Arc<AtomicBool>,
}

impl SessionHandle {
    pub(super) fn pid(&self) -> u32 {
        self.leader
    }

    /// A guard for stopping the session now; it shares the owner's state.
    pub(super) fn guard(&self, stop_grace: Duration) -> SessionGuard {
        SessionGuard {
            leader: self.leader,
            leader_reaped: self.leader_reaped.clone(),
            stopped: false,
            stop_grace,
        }
    }

    #[cfg(test)]
    pub(super) fn leader_reaped(&self) -> bool {
        self.leader_reaped.load(Ordering::SeqCst)
    }

    /// A handle to a session whose leader `pid` was already waited for.
    #[cfg(test)]
    pub(super) fn reaped(leader: u32) -> Self {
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
    // Only the session id and the state are needed, both from the basic stats.
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
    session_targets(leader, leader_reaped, process_entries(&system))
}

fn running_members(leader: u32, pids: &[u32]) -> Vec<u32> {
    let pids: Vec<sysinfo::Pid> = pids
        .iter()
        .map(|pid| sysinfo::Pid::from_u32(*pid))
        .collect();
    let mut system = System::new();
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing(),
    );
    // These pids were listed while the session was known to exist, so the
    // pid-reuse check of a full listing is not needed.
    session_targets(leader, false, process_entries(&system))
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

/// Peak memory of the started process (not of its descendants). Dropping it
/// (a session that ends without an exit) stops the polling, which could
/// otherwise follow a reused pid.
struct MemoryMonitor {
    task: AbortOnDropHandle<()>,
    stop: oneshot::Sender<()>,
    peak: Arc<Mutex<u64>>,
}

impl MemoryMonitor {
    fn start(pid: u32) -> Self {
        let peak = Arc::new(Mutex::new(0));
        let (stop, stopped) = oneshot::channel();
        let task = AbortOnDropHandle::new(tokio::spawn(super::monitor_memory_usage(
            pid as usize,
            peak.clone(),
            stopped,
        )));
        Self { task, stop, peak }
    }

    /// Peak usage in kilobytes.
    async fn finish(self) -> u64 {
        let _ = self.stop.send(());
        let _ = self.task.await;
        *self.peak.lock().await / 1024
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
