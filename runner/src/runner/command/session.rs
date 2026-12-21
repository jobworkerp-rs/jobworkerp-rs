//! A `run_with_client` session: a process started on a pseudo terminal, fed by
//! client input and stopped together with every process of its terminal
//! session.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::StreamExt;
use futures::stream::BoxStream;
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::runner::client_feed::{TerminalInput, spawn_client_feed};
use crate::runner::process_session::SessionGuard;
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
const TERMINAL_STOP_GRACE: Duration = Duration::from_secs(1);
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
            stop_grace: TERMINAL_STOP_GRACE,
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
