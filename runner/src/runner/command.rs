mod method;
mod result;
mod session;
#[cfg(test)]
mod session_tests;

use crate::jobworkerp::runner::{
    CommandArgs, CommandResult, CommandRunnerSettings, CommandSessionArgs,
};
use crate::schema_to_json_string;
use method::Method;

use super::terminal_session::{stream_timeout, terminal_size};

use super::{RunnerSpec, RunnerTrait};
use anyhow::{Context, Result};
use async_stream::stream;
use async_trait::async_trait;
use command_utils::trace::Tracing;
use futures::stream::BoxStream;
use jobworkerp_base::{
    codec::{ProstMessageCodec, UseProstCodec},
    error::JobWorkerError,
};
use proto::jobworkerp::data::result_output_item::Item;
use proto::jobworkerp::data::{ResultOutputItem, RunnerType, StreamErrorCode, Trailer};
use std::collections::HashMap;
use std::pin::Pin;
use std::{
    future::Future,
    mem,
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use sysinfo::System;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::{JoinError, JoinHandle};
use tokio_stream::wrappers::SplitStream;
use tokio_stream::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;

use super::FeedData;
use super::cancellation::CancelMonitoring;
use super::cancellation_helper::{CancelMonitoringHelper, UseCancelMonitoringHelper};
use super::client_feed::open_client_feed;
use proto::jobworkerp::data::{JobData, JobId, JobResult};

/// When args is empty, split the command string into command name and arguments
/// using POSIX shell quoting rules (e.g. "echo 'hello world'" -> ["echo", "hello world"]).
fn parse_command_with_args(command: &str, args: &[String]) -> (String, Vec<String>) {
    if !args.is_empty() {
        return (command.to_string(), args.to_vec());
    }
    match shlex::split(command) {
        Some(parts) if !parts.is_empty() => {
            let cmd = parts[0].clone();
            let parsed_args = parts[1..].to_vec();
            (cmd, parsed_args)
        }
        _ => {
            if !command.is_empty() {
                tracing::warn!(
                    "Failed to parse command string with shlex, using as-is: {:?}",
                    command
                );
            }
            (command.to_string(), vec![])
        }
    }
}

async fn write_stdin(mut stdin: tokio::process::ChildStdin, input: String) -> std::io::Result<()> {
    stdin.write_all(input.as_bytes()).await?;
    stdin.shutdown().await
}

fn configure_stdin(command: &mut Command, has_input: bool) {
    command.stdin(if has_input {
        Stdio::piped()
    } else {
        Stdio::inherit()
    });
}

/// Runner name, as `RunnerType::Command`; also the origin of stream errors.
const RUNNER_NAME: &str = "COMMAND";

fn command_error_end(
    trailer: &Trailer,
    code: StreamErrorCode,
    message: impl Into<String>,
) -> ResultOutputItem {
    proto::stream_error::error_end_item(trailer.metadata.clone(), code, message, RUNNER_NAME)
}

/// Peak memory in KB reported to stream items, or `None` when not monitored or not yet measured.
async fn peak_memory_kb(monitor: bool, max_memory: &Mutex<u64>) -> Option<u64> {
    if !monitor {
        return None;
    }
    let mem = *max_memory.lock().await;
    (mem > 0).then_some(mem / 1024)
}

/// Builds the intermediate Data item for one stdout/stderr line of a running command.
fn stream_line_item(
    line: &[u8],
    is_stderr: bool,
    started_at: u64,
    max_memory_kb: Option<u64>,
) -> Option<ResultOutputItem> {
    let text = Some(String::from_utf8_lossy(line).to_string());
    let (stdout, stderr) = if is_stderr {
        (None, text)
    } else {
        (text, None)
    };
    let result = CommandResult {
        exit_code: None, // Not finished yet
        stdout,
        stderr,
        execution_time_ms: None, // Not finished yet
        started_at: Some(started_at),
        max_memory_usage_kb: max_memory_kb,
    };
    ProstMessageCodec::serialize_message(&result)
        .ok()
        .map(|serialized| ResultOutputItem {
            item: Some(Item::Data(serialized)),
        })
}

/// Records the peak memory (bytes) of `pid` into `peak`, polling every 100ms
/// until `stop` fires or the process is gone.
async fn monitor_memory_usage(
    pid: usize,
    peak: Arc<Mutex<u64>>,
    mut stop: tokio::sync::oneshot::Receiver<()>,
) {
    let mut sys = System::new();
    let mut current_max = 0u64;
    loop {
        if stop.try_recv().is_ok() {
            tracing::debug!("Memory monitoring task received stop signal");
            break;
        }
        let pids = [sysinfo::Pid::from(pid)];
        sys.refresh_processes(sysinfo::ProcessesToUpdate::Some(&pids[..]), false);
        match sys.process(pids[0]) {
            Some(process) => {
                let memory = process.memory();
                if memory > current_max {
                    current_max = memory;
                    *peak.lock().await = current_max;
                }
            }
            // The process has exited.
            None => break,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn spawn_stdin_writer(
    child: &mut Child,
    input: Option<String>,
) -> Option<JoinHandle<std::io::Result<()>>> {
    input.and_then(|input| {
        child
            .stdin
            .take()
            .map(|stdin| tokio::spawn(write_stdin(stdin, input)))
    })
}

async fn wait_for_stdin_writer(
    writer: &mut Option<JoinHandle<std::io::Result<()>>>,
) -> std::result::Result<std::io::Result<()>, JoinError> {
    match writer {
        Some(writer) => writer.await,
        None => futures::future::pending().await,
    }
}

/// Splits a child's output into lines without a trailing "\r", replacing
/// invalid UTF-8 with U+FFFD. Failing on such a line would stop reading the
/// pipe, and the child would then block once the pipe buffer is full.
fn output_lines(
    reader: impl AsyncRead + Unpin,
) -> impl Stream<Item = std::io::Result<String>> + Unpin {
    SplitStream::new(BufReader::new(reader).split(b'\n')).map(|line| {
        line.map(|mut bytes| {
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        })
    })
}

fn stdin_write_error_result(message: String, started_at: u64) -> CommandResult {
    CommandResult {
        exit_code: Some(-1),
        stdout: None,
        stderr: Some(message),
        execution_time_ms: None,
        started_at: Some(started_at),
        max_memory_usage_kb: None,
    }
}

/**
 * CommandRunner
 * - command: command to run
 * - child: child process
 *
 * specify multiple arguments with \n separated
 */
#[async_trait]
trait CommandRunner: RunnerTrait {
    fn child(&mut self) -> &mut Option<Box<Child>>;
    fn set_child(&mut self, child: Option<Child>);
    fn consume_child(&mut self) -> Option<Box<Child>>;
}

#[derive(Debug)]
pub struct CommandRunnerImpl {
    pub process: Option<Box<Child>>,
    pub stream_process_pid: Arc<RwLock<Option<u32>>>,
    // Helper for DI integration (Optional)
    cancel_helper: Option<CancelMonitoringHelper>,
    /// Client input of the next `run_with_client` session, registered by the
    /// worker before `run_stream`.
    feed_receiver: Option<mpsc::Receiver<FeedData>>,
    default_stream_timeout_ms: Option<u64>,
    session_timings: session::SessionTimings,
}
impl Default for CommandRunnerImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandRunnerImpl {
    /// Gracefully kill a child process with SIGTERM, fallback to SIGKILL
    async fn graceful_kill_process(child: &mut tokio::process::Child) -> bool {
        if let Some(pid) = child.id() {
            #[cfg(unix)]
            {
                use nix::sys::signal::{Signal, kill};
                use nix::unistd::Pid;

                // First try SIGTERM for graceful shutdown
                if let Err(e) = kill(Pid::from_raw(pid as i32), Signal::SIGTERM) {
                    tracing::warn!("Failed to send SIGTERM to process {}: {}", pid, e);
                    return false;
                } else {
                    tracing::debug!("Sent SIGTERM to process {} for graceful shutdown", pid);
                }

                // Wait for graceful shutdown with 5 second timeout
                match tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await {
                    Ok(Ok(status)) => {
                        tracing::debug!(
                            "Process {} terminated gracefully with status: {}",
                            pid,
                            status
                        );
                        return true;
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("Error waiting for process {}: {}", pid, e);
                    }
                    Err(_) => {
                        // Force kill with SIGKILL if timeout
                        tracing::warn!(
                            "Process {} did not terminate gracefully, force killing",
                            pid
                        );
                        if let Err(e) = kill(Pid::from_raw(pid as i32), Signal::SIGKILL) {
                            tracing::error!("Failed to send SIGKILL to process {}: {}", pid, e);
                        }
                        let _ = child.kill().await;
                    }
                }
            }
            #[cfg(not(unix))]
            {
                let _ = child.kill().await;
            }
        }
        false
    }

    /// Constructor without cancellation monitoring (backward compatibility)
    pub fn new() -> Self {
        Self {
            process: None,
            stream_process_pid: Arc::new(RwLock::new(None)),
            cancel_helper: None, // Explicitly None
            feed_receiver: None,
            default_stream_timeout_ms: None,
            session_timings: session::SessionTimings::default(),
        }
    }

    /// Constructor with cancellation monitoring (DI integration version)
    pub fn new_with_cancel_monitoring(cancel_helper: CancelMonitoringHelper) -> Self {
        Self {
            process: None,
            stream_process_pid: Arc::new(RwLock::new(None)),
            cancel_helper: Some(cancel_helper), // Explicitly Some
            feed_receiver: None,
            default_stream_timeout_ms: None,
            session_timings: session::SessionTimings::default(),
        }
    }

    #[cfg(test)]
    fn with_session_timings(mut self, timings: session::SessionTimings) -> Self {
        self.session_timings = timings;
        self
    }

    /// Unified token acquisition method
    async fn get_cancellation_token(&self) -> CancellationToken {
        // Clear determination of cancellation monitoring necessity
        if let Some(helper) = &self.cancel_helper {
            helper.get_cancellation_token().await
        } else {
            // No cancellation monitoring - default token
            CancellationToken::new()
        }
    }

    pub async fn reset(&mut self) -> Result<()> {
        self.process = None;
        let mut pid = self.stream_process_pid.write().await;
        *pid = None; // Reset the stream process PID
        Ok(())
    }
}

#[async_trait]
impl CommandRunner for CommandRunnerImpl {
    fn child(&mut self) -> &mut Option<Box<Child>> {
        &mut self.process
    }

    fn consume_child(&mut self) -> Option<Box<Child>> {
        let mut p = None;
        mem::swap(&mut self.process, &mut p);
        p
    }

    fn set_child(&mut self, child: Option<Child>) {
        self.process = child.map(Box::new);
    }
}

impl Tracing for CommandRunnerImpl {}

impl RunnerSpec for CommandRunnerImpl {
    fn name(&self) -> String {
        RunnerType::Command.as_str_name().to_string()
    }
    fn runner_settings_proto(&self) -> String {
        include_str!("../../protobuf/jobworkerp/runner/command_runner.proto").to_string()
    }
    fn method_proto_map(&self) -> HashMap<String, proto::jobworkerp::data::MethodSchema> {
        method::method_schemas()
    }
    fn settings_schema(&self) -> String {
        schema_to_json_string!(CommandRunnerSettings, "settings_schema")
    }

    /// Collect streaming CommandResult chunks into a single CommandResult
    ///
    /// Strategy:
    /// - Concatenate stdout strings from all chunks
    /// - Concatenate stderr strings from all chunks
    /// - Use the last chunk's exit_code, execution_time_ms, started_at, max_memory_usage_kb
    fn collect_stream(
        &self,
        stream: BoxStream<'static, ResultOutputItem>,
        using: Option<&str>,
    ) -> super::CollectStreamFuture {
        use prost::Message;

        if Method::is_client_stream(using) {
            return result::collect_session_stream(stream);
        }
        use proto::jobworkerp::data::result_output_item;

        Box::pin(async move {
            let mut stdout = String::new();
            let mut stderr = String::new();
            let mut exit_code: Option<i32> = None;
            let mut execution_time_ms: Option<u64> = None;
            let mut started_at: Option<u64> = None;
            let mut max_memory_usage_kb: Option<u64> = None;
            let mut metadata = HashMap::new();
            let mut stream = stream;

            while let Some(item) = futures::StreamExt::next(&mut stream).await {
                match item.item {
                    Some(result_output_item::Item::Data(data)) => {
                        if let Ok(chunk) = CommandResult::decode(data.as_slice()) {
                            if let Some(s) = chunk.stdout {
                                stdout.push_str(&s);
                            }
                            if let Some(s) = chunk.stderr {
                                stderr.push_str(&s);
                            }
                            if chunk.exit_code.is_some() {
                                exit_code = chunk.exit_code;
                            }
                            if chunk.execution_time_ms.is_some() {
                                execution_time_ms = chunk.execution_time_ms;
                            }
                            if chunk.started_at.is_some() {
                                started_at = chunk.started_at;
                            }
                            if chunk.max_memory_usage_kb.is_some() {
                                max_memory_usage_kb = chunk.max_memory_usage_kb;
                            }
                        }
                    }
                    Some(result_output_item::Item::End(trailer)) => {
                        // Keep stderr in the diagnostic like run() does.
                        metadata = proto::stream_error::success_metadata(trailer)
                            .map_err(|error| error.context(format!("stderr: {stderr}")))?;
                        break;
                    }
                    Some(result_output_item::Item::FinalCollected(_)) | None => {}
                }
            }

            let result = CommandResult {
                stdout: if stdout.is_empty() {
                    None
                } else {
                    Some(stdout)
                },
                stderr: if stderr.is_empty() {
                    None
                } else {
                    Some(stderr)
                },
                exit_code,
                execution_time_ms,
                started_at,
                max_memory_usage_kb,
            };
            let bytes = result.encode_to_vec();
            Ok((bytes, metadata))
        })
    }
}

#[async_trait]
impl RunnerTrait for CommandRunnerImpl {
    async fn load(&mut self, settings: Vec<u8>) -> Result<()> {
        // Workers created before the settings existed have empty settings,
        // which decode to the defaults.
        let settings = ProstMessageCodec::deserialize_message::<CommandRunnerSettings>(&settings)
            .context("on decoding COMMAND runner settings")?;
        self.default_stream_timeout_ms = settings.default_stream_timeout_ms;
        Ok(())
    }
    // arg: assumed as utf-8 string, specify multiple arguments with \n separated
    async fn run(
        &mut self,
        args: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> (Result<Vec<u8>>, HashMap<String, String>) {
        if let Err(e) = method::ensure_run_method(using) {
            return (Err(e), metadata);
        }
        // let (span, cx) =
        //     Self::tracing_span_from_metadata(&metadata, APP_WORKER_NAME, "COMMAND::run");
        // let _guard = span.enter();
        // let mut metadata = metadata.clone();
        // Self::inject_metadata_from_context(&mut metadata, &cx);

        // Clear and concise token acquisition
        let cancellation_token = self.get_cancellation_token().await;

        let res = async {
        let mut data =
            ProstMessageCodec::deserialize_message::<CommandArgs>(args).context("on run job")?;
        let (cmd_name, parsed_args) = parse_command_with_args(&data.command, &data.args);
        let mut command = Command::new(cmd_name.as_str());
        if !data.working_dir.is_empty() {
            command.current_dir(&data.working_dir);
        }
        let args = &parsed_args;
        let mut stdout_messages = Vec::<String>::new();
        let mut stderr_messages = Vec::<String>::new();

        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64;

        // Start timing the command execution (for execution duration)
        let start_time = Instant::now();

        // For memory monitoring
        let max_memory = Arc::new(Mutex::new(0u64));
        // Flag to check if we should monitor memory
        let should_monitor_memory = data.with_memory_monitoring;

        tracing::info!(
            "run command: {} (original: {}), args: {:?}, monitor_memory: {}, treat_nonzero_as_error: {}, success_exit_codes: {:?}, started_at: {}",
            &cmd_name,
            &data.command,
            args,
            should_monitor_memory,
            data.treat_nonzero_as_error,
            &data.success_exit_codes,
            started_at
        );
        let stdin_input = (!data.stdin.is_empty()).then(|| mem::take(&mut data.stdin));
        configure_stdin(&mut command, stdin_input.is_some());
        let spawn_result = tokio::select! {
            spawn_result = async {
                command
                    .args(args)
                    .kill_on_drop(true)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
            } => spawn_result,
            _ = cancellation_token.cancelled() => {
                tracing::info!("Command execution was cancelled before spawn");
                return Err(JobWorkerError::CancelledError("Command execution was cancelled before spawn".to_string()).into());
            }
        };

        match spawn_result {
            Ok(child) => {
                tracing::debug!("spawned child: {:?}", child);
                self.set_child(Some(child));
                let mut stdin_write = self
                    .child()
                    .as_mut()
                    .and_then(|child| spawn_stdin_writer(child, stdin_input));

                // Memory monitoring task handle - initialize as None
                let memory_monitor_handle = if should_monitor_memory {
                    let pid = if let Some(c) = self.child() {
                        c.id().map(|id| id as usize)
                    } else {
                        None
                    };

                    // Set up memory monitoring if we have a valid PID
                    if let Some(process_pid) = pid {
                        let max_mem = Arc::clone(&max_memory);
                        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                        Some((
                            tokio::spawn(monitor_memory_usage(process_pid, max_mem, rx)),
                            tx,
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(c) = self.child() {
                    let stdout = c.stdout.take().unwrap();
                    let stderr = c.stderr.take().unwrap();

                    let mut stdout_reader = output_lines(stdout);
                    let mut stderr_reader = output_lines(stderr);

                    // Process stdout and stderr concurrently with cancellation monitoring
                    let mut stdout_done = false;
                    let mut stderr_done = false;

                    while !stdout_done || !stderr_done {
                        tokio::select! {
                            stdout_line = stdout_reader.next(), if !stdout_done => {
                                match stdout_line {
                                    Some(Ok(line)) => stdout_messages.push(line),
                                    Some(Err(e)) => {
                                        tracing::error!("command stdout read err: {:?}", e);
                                        stdout_done = true;
                                    }
                                    None => stdout_done = true,
                                }
                            }
                            stderr_line = stderr_reader.next(), if !stderr_done => {
                                match stderr_line {
                                    Some(Ok(line)) => stderr_messages.push(line),
                                    Some(Err(e)) => {
                                        tracing::error!("command stderr read err: {:?}", e);
                                        stderr_done = true;
                                    }
                                    None => stderr_done = true,
                                }
                            }
                            _ = cancellation_token.cancelled() => {
                                tracing::info!("Command execution cancelled during output reading");

                                if let Some(handle) = stdin_write.take() {
                                    handle.abort();
                                }

                                // Stop memory monitoring task before returning
                                if let Some((handle, stop_tx)) = memory_monitor_handle {
                                    let _ = stop_tx.send(());
                                    let handle_clone = handle.abort_handle();
                                    match tokio::time::timeout(Duration::from_millis(500), handle).await {
                                        Ok(_) => {
                                            tracing::debug!("Memory monitor task stopped on cancellation");
                                        }
                                        Err(_) => {
                                            tracing::warn!("Memory monitor task didn't complete in time on cancellation, aborting");
                                            handle_clone.abort();
                                        }
                                    }
                                }

                                if let Some(mut child) = self.consume_child() {
                                    Self::graceful_kill_process(&mut child).await;
                                }
                                return Err(JobWorkerError::CancelledError("Command execution was cancelled during output reading".to_string()).into());
                            }
                            write_result = wait_for_stdin_writer(&mut stdin_write), if stdin_write.is_some() => {
                                match write_result {
                                    Ok(Ok(())) => stdin_write = None,
                                    Ok(Err(e)) => {
                                        if let Some(mut child) = self.consume_child() {
                                            Self::graceful_kill_process(&mut child).await;
                                        }
                                        return Err(anyhow::Error::new(e).context("failed to write command stdin"));
                                    }
                                    Err(e) => {
                                        if let Some(mut child) = self.consume_child() {
                                            Self::graceful_kill_process(&mut child).await;
                                        }
                                        return Err(anyhow::Error::new(e).context("command stdin writer task failed"));
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(mut handle) = stdin_write.take() {
                    tokio::select! {
                        write_result = &mut handle => {
                            match write_result {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => return Err(anyhow::Error::new(e).context("failed to write command stdin")),
                                Err(e) => return Err(anyhow::Error::new(e).context("command stdin writer task failed")),
                            }
                        }
                        _ = cancellation_token.cancelled() => {
                            tracing::info!("Command execution cancelled while writing stdin");
                            handle.abort();

                            if let Some(mut child) = self.consume_child()
                                && let Err(e) = child.kill().await
                            {
                                tracing::warn!("Failed to immediately terminate cancelled command: {:?}", e);
                            }
                            return Err(JobWorkerError::CancelledError("Command execution was cancelled while writing stdin".to_string()).into());
                        }
                    }
                }

                // Wait for memory monitor to finish if it was started
                if let Some((handle, stop_tx)) = memory_monitor_handle {
                    // Signal the monitoring task to stop
                    let _ = stop_tx.send(());

                    let handle_clone = handle.abort_handle();

                    // Give it a little time to finish but don't wait forever
                    match tokio::time::timeout(Duration::from_millis(500), handle).await {
                        Ok(_) => {}
                        Err(_) => {
                            tracing::warn!("Memory monitor task didn't complete in time, aborting");
                            handle_clone.abort();
                        }
                    }
                }

                let max_memory_usage = if should_monitor_memory {
                    *max_memory.lock().await
                } else {
                    0
                };

                // Calculate execution time in milliseconds
                let execution_time_ms = start_time.elapsed().as_millis() as u64;

                let exit_code = match self.consume_child() {
                    Some(mut child) => {
                        // Monitor cancellation during process execution
                        tokio::select! {
                            wait_result = child.wait() => {
                                match wait_result {
                                    Ok(status) => status,
                                    Err(e) => {
                                        tracing::error!("Failed to wait for child process: {:?}", e);
                                        std::process::ExitStatus::default() // Provide a default exit status
                                    }
                                }
                            }
                            _ = cancellation_token.cancelled() => {
                                tracing::info!("Command execution was cancelled during process execution");
                                // Gracefully kill the child process using shared function
                                Self::graceful_kill_process(&mut child).await;
                                return Err(JobWorkerError::CancelledError("Command execution was cancelled during process execution".to_string()).into());
                            }
                        }
                    }
                    None => {
                        tracing::warn!("Child process already completed or not available");
                        std::process::ExitStatus::default() // Provide a default exit status
                    }
                };

                tracing::info!(
                    "command has run: {}, started_at: {}ms, execution_time: {}ms, peak_memory: {}KB, stdout:{:?}, stderr:{:?}",
                    &data.command,
                    started_at,
                    execution_time_ms,
                    max_memory_usage/1024,
                    &stdout_messages,
                    &stderr_messages,
                );

                let exit_code_value = exit_code.code();
                let result = CommandResult {
                    exit_code: exit_code_value,
                    stdout: Some(stdout_messages.join("\n")),
                    stderr: Some(stderr_messages.join("\n")),
                    execution_time_ms: Some(execution_time_ms),
                    started_at: Some(started_at), // Use Unix timestamp in milliseconds
                    max_memory_usage_kb: if should_monitor_memory {
                        Some(max_memory_usage / 1024)
                    } else {
                        None
                    },
                };

                // Check if non-zero exit code should be treated as error
                if super::exit_is_failure(
                    data.treat_nonzero_as_error,
                    &data.success_exit_codes,
                    exit_code_value,
                ) {
                    return Err(JobWorkerError::RuntimeError(format!(
                        "Command '{}' exited with code {:?}. stderr: {}",
                        data.command,
                        exit_code_value,
                        result.stderr.as_deref().unwrap_or("")
                    ))
                    .into());
                }

                // Serialize the result
                let serialized_result = ProstMessageCodec::serialize_message(&result)?;

                Ok(serialized_result)
            }
            Err(e) => {
                tracing::error!(
                    "error in run command: {}, args: {:?}, err:{:?}",
                    &data.command,
                    &data.args,
                    &e
                );
                Err(
                    JobWorkerError::RuntimeError(std::format!("command worker error: {e:?}"))
                        .into(),
                )
            }
        }
        }.await;

        let _ = self.reset().await; // Ignore reset errors in cleanup
        // Result processing simplified
        (res, metadata)
    }
    async fn run_stream(
        &mut self,
        args: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        if Method::parse(using)? == Method::RunWithClient {
            return self.run_session(args, metadata).await;
        }
        // Set up cancellation token using manager
        let cancellation_token = self.get_cancellation_token().await;

        let mut data = ProstMessageCodec::deserialize_message::<CommandArgs>(args)
            .context("on run_stream job")?;
        let (command_str, args_vec) = parse_command_with_args(&data.command, &data.args);
        let should_monitor_memory = data.with_memory_monitoring;
        let treat_nonzero_as_error = data.treat_nonzero_as_error;
        let success_exit_codes = data.success_exit_codes.clone();
        let stdin_input = (!data.stdin.is_empty()).then(|| mem::take(&mut data.stdin));

        // Clone stream_process_pid for use within the stream
        let stream_pid_ref = self.stream_process_pid.clone();

        // Note: cancellation token is already cloned above, no need for helper

        // Note: Cancellation manager lifecycle is now handled by DI Helper system

        let mut command = Command::new(command_str.as_str());
        if !data.working_dir.is_empty() {
            command.current_dir(&data.working_dir);
        }
        configure_stdin(&mut command, stdin_input.is_some());

        let started_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("Time went backwards")
            .as_millis() as u64;

        // Start timing the command execution (for execution duration)
        let start_time = Instant::now();

        // For memory monitoring
        let max_memory = Arc::new(Mutex::new(0u64));

        tracing::info!(
            "run_stream command: {}, args: {:?}, monitor_memory: {}, started_at: {}",
            &command_str,
            &args_vec,
            should_monitor_memory,
            started_at
        );
        // let (span, cx) =
        //     Self::tracing_span_from_metadata(&metadata, APP_WORKER_NAME, "COMMAND::run_stream");
        // let _guard = span.enter();
        // let mut metadata = metadata.clone();
        // Self::inject_metadata_from_context(&mut metadata, &cx);

        let trailer = Arc::new(proto::stream_error::normal_trailer(metadata.clone()));

        // Stream_process_pid already cloned above

        let stream = stream! {
            match command
                .args(&args_vec)  // Use the cloned args vector
                .kill_on_drop(true)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                Ok(mut child) => {
                    tracing::debug!("spawned child in stream mode: {:?}", child);
                    let mut stdin_write = spawn_stdin_writer(&mut child, stdin_input);
                    let mut cancelled = false;
                    let process_id = child.id();

                    // Store the process ID for cancellation from outside the stream
                    if let Some(pid) = process_id {
                        let mut pid_guard = stream_pid_ref.write().await;
                        *pid_guard = Some(pid);
                        tracing::debug!("Set stream process PID for cancellation: {}", pid);
                    }

                    // Set up memory monitoring if enabled
                    let memory_monitor_handle = if let Some(pid) = process_id.filter(|_| should_monitor_memory) {
                        let process_pid = pid as usize;
                        let max_mem = Arc::clone(&max_memory);

                        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                        Some((tokio::spawn(monitor_memory_usage(process_pid, max_mem, rx)), tx))
                    } else {
                        None
                    };

                    // Take stdout and stderr
                    let mut stdout = match child.stdout.take() {
                        Some(stdout) => stdout,
                        None => {
                            // Error handling - create CommandResult with error message
                            let error_result = CommandResult {
                                exit_code: Some(-1),
                                stdout: None,
                                stderr: Some("=== FAILED TO CAPTURE STDOUT ===".to_string()),
                                execution_time_ms: None,
                                started_at: Some(started_at),
                                max_memory_usage_kb: None,
                            };

                            if let Ok(serialized) = ProstMessageCodec::serialize_message(&error_result) {
                                yield ResultOutputItem {
                                    item: Some(Item::Data(serialized)),
                                };
                            }

                            yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, "Failed to capture command stdout");

                            return;
                        }
                    };

                    let mut stderr = match child.stderr.take() {
                        Some(stderr) => stderr,
                        None => {
                            // Error handling - create CommandResult with error message
                            let error_result = CommandResult {
                                exit_code: Some(-1),
                                stdout: None,
                                stderr: Some("=== FAILED TO CAPTURE STDERR ===".to_string()),
                                execution_time_ms: None,
                                started_at: Some(started_at),
                                max_memory_usage_kb: None,
                            };

                            if let Ok(serialized) = ProstMessageCodec::serialize_message(&error_result) {
                                yield ResultOutputItem {
                                    item: Some(Item::Data(serialized)),
                                };
                            }

                            yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, "Failed to capture command stderr");

                            return;
                        }
                    };

                    let mut stdout_buf = Vec::with_capacity(1024);
                    let mut stderr_buf = Vec::with_capacity(1024);

                    // Track if we've seen EOF on both streams
                    let mut stdout_done = false;
                    let mut stderr_done = false;

                    // Set up buffers for processing lines
                    let mut stdout_bytes = Vec::new();
                    let mut stderr_bytes = Vec::new();

                    let mut child = child;
                    let mut process_exited = false;

                    // Stream processing loop
                    while !stdout_done || !stderr_done {
                        let stdout_fut = if !stdout_done {
                            // If stdout is not done, read from it
                            Box::pin(tokio::io::AsyncReadExt::read_buf(&mut stdout, &mut stdout_buf))
                                as Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send>>
                        } else {
                            // Otherwise, provide a future that never completes
                            Box::pin(futures::future::pending::<std::io::Result<usize>>())
                                as Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send>>
                        };

                        let stderr_fut = if !stderr_done {
                            // If stderr is not done, read from it
                            Box::pin(tokio::io::AsyncReadExt::read_buf(&mut stderr, &mut stderr_buf))
                                as Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send>>
                        } else {
                            // Otherwise, provide a future that never completes
                            Box::pin(futures::future::pending::<std::io::Result<usize>>())
                                as Pin<Box<dyn Future<Output = std::io::Result<usize>> + Send>>
                        };

                        // Read from whichever stream has data available first
                        tokio::select! {
                            stdout_result = stdout_fut, if !stdout_done => {
                                match stdout_result {
                                    Ok(0) | Err(_) => {
                                        // EOF or read error; flush a last line lacking a trailing newline
                                        // so it is not lost in either case
                                        if let Err(e) = &stdout_result {
                                            tracing::error!("Error reading from stdout: {:?}", e);
                                        }
                                        stdout_done = true;
                                        if !stdout_bytes.is_empty() {
                                            let max_memory_kb = peak_memory_kb(should_monitor_memory, &max_memory).await;
                                            if let Some(item) = stream_line_item(&stdout_bytes, false, started_at, max_memory_kb) {
                                                yield item;
                                            }
                                            stdout_bytes.clear();
                                        }
                                    },
                                    Ok(n) => {
                                        // Process the bytes we read
                                        let new_bytes = stdout_buf.split_off(stdout_buf.len() - n);
                                        stdout_bytes.extend_from_slice(&new_bytes);

                                        let mut start = 0;
                                        for (i, &b) in stdout_bytes.iter().enumerate() {
                                            if b == b'\n' {
                                                if i > start {
                                                    let max_memory_kb = peak_memory_kb(should_monitor_memory, &max_memory).await;
                                                    if let Some(item) = stream_line_item(&stdout_bytes[start..i], false, started_at, max_memory_kb) {
                                                        yield item;
                                                    }
                                                }
                                                start = i + 1;
                                            }
                                        }

                                        // Keep any incomplete line for next time
                                        if start < stdout_bytes.len() {
                                            stdout_bytes = stdout_bytes[start..].to_vec();
                                        } else {
                                            stdout_bytes.clear();
                                        }
                                    },
                                }
                            },
                            stderr_result = stderr_fut, if !stderr_done => {
                                match stderr_result {
                                    Ok(0) | Err(_) => {
                                        // EOF or read error; flush a last line lacking a trailing newline
                                        // so it is not lost in either case
                                        if let Err(e) = &stderr_result {
                                            tracing::error!("Error reading from stderr: {:?}", e);
                                        }
                                        stderr_done = true;
                                        if !stderr_bytes.is_empty() {
                                            let max_memory_kb = peak_memory_kb(should_monitor_memory, &max_memory).await;
                                            if let Some(item) = stream_line_item(&stderr_bytes, true, started_at, max_memory_kb) {
                                                yield item;
                                            }
                                            stderr_bytes.clear();
                                        }
                                    },
                                    Ok(n) => {
                                        // Process the bytes we read
                                        let new_bytes = stderr_buf.split_off(stderr_buf.len() - n);
                                        stderr_bytes.extend_from_slice(&new_bytes);

                                        let mut start = 0;
                                        for (i, &b) in stderr_bytes.iter().enumerate() {
                                            if b == b'\n' {
                                                if i > start {
                                                    let max_memory_kb = peak_memory_kb(should_monitor_memory, &max_memory).await;
                                                    if let Some(item) = stream_line_item(&stderr_bytes[start..i], true, started_at, max_memory_kb) {
                                                        yield item;
                                                    }
                                                }
                                                start = i + 1;
                                            }
                                        }

                                        // Keep any incomplete line for next time
                                        if start < stderr_bytes.len() {
                                            stderr_bytes = stderr_bytes[start..].to_vec();
                                        } else {
                                            stderr_bytes.clear();
                                        }
                                    },
                                }
                            },
                            exit_result = child.wait(), if !process_exited => {
                                match exit_result {
                                    Ok(status) => {
                                        tracing::debug!("Process exited with status: {:?}", status);
                                        // Mark as exited so we don't call wait() again,
                                        // but keep looping to drain remaining stdout/stderr.
                                        process_exited = true;
                                    },
                                    Err(e) => {
                                        tracing::error!("Error waiting for process: {:?}", e);
                                        process_exited = true;
                                    }
                                }
                            }
                            _ = cancellation_token.cancelled() => {
                                tracing::info!("Command stream execution was cancelled");
                                // Note: cancellation is already handled by the token

                                if let Some(handle) = stdin_write.take() {
                                    handle.abort();
                                }

                                // Gracefully kill the process
                                Self::graceful_kill_process(&mut child).await;

                                // Clear the PID from stream_pid_ref
                                let mut pid_guard = stream_pid_ref.write().await;
                                *pid_guard = None;
                                drop(pid_guard);

                                cancelled = true;
                                break;
                            }
                            write_result = wait_for_stdin_writer(&mut stdin_write), if stdin_write.is_some() => {
                                let message = match write_result {
                                    Ok(Ok(())) => {
                                        stdin_write = None;
                                        continue;
                                    }
                                    Ok(Err(e)) => format!("Failed to write command stdin: {e}"),
                                    Err(e) => format!("Command stdin writer task failed: {e}"),
                                };
                                Self::graceful_kill_process(&mut child).await;
                                let mut pid_guard = stream_pid_ref.write().await;
                                *pid_guard = None;
                                drop(pid_guard);
                                let error_result = stdin_write_error_result(message.clone(), started_at);
                                if let Ok(serialized) = ProstMessageCodec::serialize_message(&error_result) {
                                    yield ResultOutputItem { item: Some(Item::Data(serialized)) };
                                }
                                yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, message);
                                return;
                            }
                        }
                    }

                    // Keep monitoring stdin writes and cancellation while waiting for the child.
                    // The output streams can close before the child exits, leaving a large stdin
                    // write blocked on the pipe.
                    let exit_code = loop {
                        tokio::select! {
                            exit_result = child.wait() => {
                                break match exit_result {
                                    Ok(status) => status.code(),
                                    Err(e) => {
                                        tracing::error!("Error waiting for process: {:?}", e);
                                        None
                                    }
                                };
                            }
                            write_result = wait_for_stdin_writer(&mut stdin_write), if stdin_write.is_some() => {
                                match write_result {
                                    Ok(Ok(())) => stdin_write = None,
                                    Ok(Err(e)) => {
                                        Self::graceful_kill_process(&mut child).await;
                                        let message = format!("Failed to write command stdin: {e}");
                                        let error_result = stdin_write_error_result(message.clone(), started_at);
                                        if let Ok(serialized) = ProstMessageCodec::serialize_message(&error_result) {
                                            yield ResultOutputItem { item: Some(Item::Data(serialized)) };
                                        }
                                        yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, message);
                                        return;
                                    }
                                    Err(e) => {
                                        Self::graceful_kill_process(&mut child).await;
                                        let message = format!("Command stdin writer task failed: {e}");
                                        let error_result = stdin_write_error_result(message.clone(), started_at);
                                        if let Ok(serialized) = ProstMessageCodec::serialize_message(&error_result) {
                                            yield ResultOutputItem { item: Some(Item::Data(serialized)) };
                                        }
                                        yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, message);
                                        return;
                                    }
                                }
                            }
                            _ = cancellation_token.cancelled() => {
                                tracing::info!("Command stream execution was cancelled while waiting for process exit");
                                if let Some(handle) = stdin_write.take() {
                                    handle.abort();
                                }
                                Self::graceful_kill_process(&mut child).await;
                                cancelled = true;
                                break None;
                            }
                        }
                    };

                    // Wait for memory monitor to finish if it was started
                    if let Some((handle, stop_tx)) = memory_monitor_handle {
                        // Signal the monitoring task to stop
                        let _ = stop_tx.send(());

                        let handle_clone = handle.abort_handle();

                        // Give it a little time to finish but don't wait forever
                        match tokio::time::timeout(Duration::from_millis(500), handle).await {
                            Ok(_) => {},
                            Err(_) => {
                                tracing::warn!("Memory monitor task in stream mode didn't complete in time, aborting");
                                handle_clone.abort();
                            }
                        }
                    }

                    let max_memory_usage = if should_monitor_memory {
                        *max_memory.lock().await
                    } else {
                        0
                    };

                    // Calculate execution time
                    let execution_time_ms = start_time.elapsed().as_millis() as u64;

                    tracing::info!(
                        "command_stream completed: {}, exit_code: {:?}, execution_time: {}ms, peak_memory: {}KB",
                        &data.command,
                        exit_code,
                        execution_time_ms,
                        max_memory_usage/1024
                    );

                    let final_result = CommandResult {
                        exit_code,
                        stdout: None,
                        stderr: None,
                        execution_time_ms: Some(execution_time_ms),
                        started_at: Some(started_at),
                        max_memory_usage_kb: if should_monitor_memory {Some(max_memory_usage/1024)} else {None},
                    };

                    // Check if non-zero exit code should be treated as error
                    let exit_code_error = super::exit_is_failure(
                        treat_nonzero_as_error,
                        &success_exit_codes,
                        exit_code,
                    )
                    .then(|| format!("Command '{}' exited with code {:?}", command_str, exit_code));

                    // Serialize the final CommandResult
                    match ProstMessageCodec::serialize_message(&final_result) {
                        Ok(serialized) => {
                            yield ResultOutputItem {
                                item: Some(Item::Data(serialized)),
                            };
                        },
                        Err(e) => {
                            tracing::error!("Failed to serialize final CommandResult: {:?}", e);
                        }
                    }

                    // Reset stream process PID and cancellation helper
                    let mut pid_guard = stream_pid_ref.write().await;
                    *pid_guard = None;
                    drop(pid_guard);
                    // Note: token cleanup is handled by Manager

                    // Stream completed - cancellation monitoring cleanup is handled by process lifecycle
                    tracing::debug!("Stream completed for job, keeping cancellation monitoring active for process lifetime");

                    // Mirror run(): cancellation and a non-zero exit treated as
                    // an error are failures, the rest is result data.
                    if cancelled {
                        yield command_error_end(&trailer, StreamErrorCode::Cancelled, "Command stream execution was cancelled");
                    } else if let Some(error_msg) = exit_code_error {
                        yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, error_msg);
                    } else {
                        yield proto::stream_error::end_item((*trailer).clone());
                    }
                },
                Err(e) => {
                    tracing::error!(
                        "error in run_stream command: {}, args: {:?}, err:{:?}",
                        &command_str,  // Use the cloned command string
                        &args_vec,     // Use the cloned args vector
                        &e
                    );

                    let error_result = CommandResult {
                        exit_code: Some(-1), // Conventional error code
                        stdout: None,
                        stderr: Some(format!("Command error: {e}")),
                        execution_time_ms: Some(0),
                        started_at: Some(started_at),
                        max_memory_usage_kb: None,
                    };

                    // Serialize the error CommandResult
                    match ProstMessageCodec::serialize_message(&error_result) {
                        Ok(serialized) => {
                            yield ResultOutputItem {
                                item: Some(Item::Data(serialized)),
                            };
                        },
                        Err(e) => {
                            tracing::error!("Failed to serialize error CommandResult: {:?}", e);
                        }
                    }

                    // Reset stream process PID and cancellation helper on error
                    let mut pid_guard = stream_pid_ref.write().await;
                    *pid_guard = None;
                    drop(pid_guard);
                    // Note: token cleanup is handled by Manager

                    // Stream failed - cancellation monitoring cleanup is handled by process lifecycle
                    tracing::debug!("Stream failed for job, keeping cancellation monitoring active for process lifetime");

                    yield command_error_end(&trailer, StreamErrorCode::ExecutionFailed, format!("Failed to run command '{command_str}': {e}"));
                }
            }
        };

        Ok(Box::pin(stream))
    }

    fn supports_client_stream(&self, using: Option<&str>) -> bool {
        Method::is_client_stream(using)
    }

    fn setup_client_stream_channel(
        &mut self,
        using: Option<&str>,
    ) -> Option<mpsc::Sender<FeedData>> {
        self.supports_client_stream(using)
            .then(|| open_client_feed(&mut self.feed_receiver))
    }

    // A session waits for client input without output, so the gap between
    // chunks says nothing about a hang; stream_timeout_ms bounds it instead.
    fn skip_stream_idle_timeout(&self, using: Option<&str>) -> bool {
        Method::is_client_stream(using)
    }
}

impl CommandRunnerImpl {
    /// Starts a `run_with_client` session fed by the registered client input.
    async fn run_session(
        &mut self,
        args: &[u8],
        metadata: HashMap<String, String>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        let feed = self.feed_receiver.take().ok_or_else(|| {
            super::invalid(
                "the COMMAND run_with_client method requires client input; request it with EnqueueWithClientStream",
            )
        })?;
        let args = ProstMessageCodec::deserialize_message::<CommandSessionArgs>(args)
            .context("on run_with_client job")?;
        let size = terminal_size(args.tty_rows, args.tty_cols)?;
        let timeout = stream_timeout(args.stream_timeout_ms, self.default_stream_timeout_ms)?;
        let (program, program_args) = parse_command_with_args(&args.command, &args.args);
        let report = result::SessionReport {
            subject: format!("COMMAND '{program}'"),
            started_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("Time went backwards")
                .as_millis() as u64,
            start: Instant::now(),
            treat_nonzero_as_error: args.treat_nonzero_as_error,
            success_exit_codes: args.success_exit_codes,
        };
        let cancel = self.get_cancellation_token().await;
        let events = session::start(
            session::SessionCommand {
                program,
                args: program_args,
                working_dir: args.working_dir,
                size,
                monitor_memory: args.with_memory_monitoring,
            },
            feed,
            cancel,
            timeout,
            self.session_timings,
        )?;
        Ok(result::into_result_items(events, report, metadata))
    }
}

// CancelMonitoring implementation for CommandRunnerImpl
#[async_trait]
impl CancelMonitoring for CommandRunnerImpl {
    /// Initialize cancellation monitoring for specific job
    async fn setup_cancellation_monitoring(
        &mut self,
        job_id: JobId,
        job_data: &JobData,
    ) -> Result<Option<JobResult>> {
        // Clear helper availability check
        if let Some(helper) = &mut self.cancel_helper {
            helper.setup_monitoring_impl(job_id, job_data).await
        } else {
            tracing::debug!("No cancel monitoring configured for job {}", job_id.value);
            Ok(None)
        }
    }

    /// Cleanup cancellation monitoring
    async fn cleanup_cancellation_monitoring(&mut self) -> Result<()> {
        // A feed registered for a job that never started must not reach the next job.
        self.feed_receiver = None;
        if let Some(helper) = &mut self.cancel_helper {
            helper.cleanup_monitoring_impl().await
        } else {
            Ok(())
        }
    }

    /// Cancels active processes and cleans up resources for CommandRunnerImpl
    async fn request_cancellation(&mut self) -> Result<()> {
        // 1. Signal cancellation token
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if !token.is_cancelled() {
                token.cancel();
                tracing::debug!("CommandRunner: cancellation token signaled");
            }
        }

        // 2. Terminate CommandRunner-specific processes
        if let Some(mut child) = self.consume_child() {
            Self::graceful_kill_process(&mut child).await;
            tracing::info!("CommandRunner: cancelled child process directly");
        }

        // 3. Terminate streaming processes
        let stream_pid = {
            let mut pid_guard = self.stream_process_pid.write().await;
            pid_guard.take()
        };
        if let Some(stream_pid) = stream_pid {
            #[cfg(unix)]
            {
                use nix::sys::signal::{Signal, kill};
                use nix::unistd::Pid;

                // First try SIGTERM for graceful shutdown
                if let Err(e) = kill(Pid::from_raw(stream_pid as i32), Signal::SIGTERM) {
                    tracing::warn!(
                        "Failed to send SIGTERM to stream process {}: {}",
                        stream_pid,
                        e
                    );
                } else {
                    tracing::debug!("Sent SIGTERM to stream process {}", stream_pid);
                    // Give it a moment for graceful shutdown
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    if kill(Pid::from_raw(stream_pid as i32), None).is_ok() {
                        tracing::warn!(
                            "Stream process {} still running, sending SIGKILL",
                            stream_pid
                        );
                        let _ = kill(Pid::from_raw(stream_pid as i32), Signal::SIGKILL);
                    }
                }
            }
            #[cfg(windows)]
            {
                tracing::debug!("Windows stream process termination not implemented");
            }
            tracing::info!(
                "CommandRunner: cancelled stream process by PID: {}",
                stream_pid
            );
        }

        Ok(())
    }

    /// Complete state reset for pool recycling
    /// Resets CommandRunner-specific state (stream_process_pid etc.) to prevent state contamination for next job
    async fn reset_for_pooling(&mut self) -> Result<()> {
        self.feed_receiver = None;
        let has_active_stream_process = {
            let pid_guard = self.stream_process_pid.read().await;
            pid_guard.is_some()
        };

        if has_active_stream_process {
            // Maintain cancellation monitoring during streaming process execution
            // Rely on automatic cleanup (timeout-based) when process terminates
            tracing::debug!(
                "CommandRunner has active streaming process - keeping cancellation monitoring active"
            );
        } else {
            // Cleanup cancellation monitoring only when process terminates
            if let Some(helper) = &mut self.cancel_helper {
                helper.reset_for_pooling_impl().await?;
            } else {
                self.cleanup_cancellation_monitoring().await?;
            }
        }

        // CommandRunner-specific state reset (non-streaming only)
        if !has_active_stream_process {
            let mut pid_guard = self.stream_process_pid.write().await;
            *pid_guard = None;
        }

        tracing::debug!(
            "CommandRunner reset for pooling (streaming active: {})",
            has_active_stream_process
        );
        Ok(())
    }
}

impl UseCancelMonitoringHelper for CommandRunnerImpl {
    fn cancel_monitoring_helper(&self) -> Option<&CancelMonitoringHelper> {
        self.cancel_helper.as_ref()
    }
}

// test CommandRunnerImpl run with command '/usr/bin/sleep' and arg '10'
#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobworkerp::runner::CommandArgs;
    use futures::StreamExt;
    use tokio::time::{Duration, sleep};

    #[tokio::test]
    async fn test_run() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo".to_string(),
            args: vec!["Hello, World!".to_string()],
            with_memory_monitoring: true,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(res.0.is_ok());
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();

        let binding = result.stdout.unwrap_or_default();
        let stdout = &binding;
        assert!(stdout.contains("Hello, World!"));

        assert!(result.execution_time_ms.is_some());

        assert!(result.started_at.is_some());

        assert!(result.max_memory_usage_kb.is_some());

        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn test_run_without_memory_monitoring() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo".to_string(),
            args: vec!["No memory monitoring".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(res.0.is_ok());
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();

        // Memory monitoring should be None when disabled
        assert!(result.max_memory_usage_kb.is_none());
    }

    #[tokio::test]
    async fn test_run_writes_stdin() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/cat".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: "stdin for normal execution\n".to_string(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&res.0.unwrap()).unwrap();
        assert_eq!(result.stdout.as_deref(), Some("stdin for normal execution"));
        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn test_run_cancels_while_waiting_for_stdin_writer() {
        use crate::runner::cancellation_helper::CancelMonitoringHelper;
        use crate::runner::test_common::mock::MockCancellationManager;

        let cancellation_token = CancellationToken::new();
        let cancel_helper = CancelMonitoringHelper::new(Box::new(
            MockCancellationManager::new_with_token(cancellation_token.clone()),
        ));
        let mut runner = CommandRunnerImpl::new_with_cancel_monitoring(cancel_helper);
        let arg = CommandArgs {
            // Close output immediately, keep stdin open, and do not read from it.
            // This leaves the stdin writer blocked after the output readers finish.
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exec 1>&- 2>&-; sleep 30".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: "x".repeat(1024 * 1024),
        };
        let arg = ProstMessageCodec::serialize_message(&arg).unwrap();

        let execution = tokio::spawn(async move { runner.run(&arg, HashMap::new(), None).await });
        sleep(Duration::from_millis(100)).await;
        cancellation_token.cancel();

        let (result, _) = tokio::time::timeout(Duration::from_secs(1), execution)
            .await
            .expect("cancellation should not wait for the blocked stdin writer")
            .unwrap();
        let error = result.expect_err("cancelled command should return an error");
        assert!(error.to_string().contains("cancelled while writing stdin"));
    }

    #[tokio::test]
    async fn test_run_with_error() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/non_existent_command".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should return an error for non-existent command
        assert!(res.0.is_err());
    }

    #[tokio::test]
    async fn test_run_stream() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo".to_string(),
            args: vec!["Stream test".to_string()],
            with_memory_monitoring: true,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let stream_result = runner
            .run_stream(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(stream_result.is_ok());
        let mut stream = stream_result.unwrap();

        let mut found_stdout_data = false;
        let mut found_final_result = false;
        let mut found_end = false;

        // Collect all items from the stream
        while let Some(item) = stream.next().await {
            match item.item {
                Some(Item::Data(data)) => {
                    // Deserialize the data as CommandResult
                    let result = ProstMessageCodec::deserialize_message::<CommandResult>(&data);
                    assert!(
                        result.is_ok(),
                        "Should be able to deserialize the data as CommandResult"
                    );

                    let result = result.unwrap();
                    println!(
                        "Stream result: exit_code: {:?}, stdout: {:?}, stderr: {:?}, execution_time_ms: {:?}",
                        result.exit_code,
                        result.stdout.as_ref(),
                        result.stderr.as_ref(),
                        result.execution_time_ms
                    );

                    if let Some(stdout) = result.stdout {
                        // This is an intermediate output, should contain our test string
                        let stdout_str = &stdout;
                        if stdout_str.contains("Stream test") {
                            found_stdout_data = true;
                        }
                    } else if result.exit_code.is_some() && result.execution_time_ms.is_some() {
                        // This is the final result packet
                        found_final_result = true;
                    }
                }
                Some(Item::End(_)) => {
                    found_end = true;
                    break;
                }
                Some(Item::FinalCollected(_)) | None => {}
            }
        }

        assert!(
            found_stdout_data,
            "Stream should produce CommandResult with stdout data"
        );
        assert!(
            found_final_result,
            "Stream should produce a final CommandResult with exit code and execution time"
        );
        assert!(found_end, "Stream should produce an end marker");
    }

    #[tokio::test]
    async fn test_run_stream_writes_stdin() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/cat".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: "stdin for stream execution\n".to_string(),
        };

        let mut stream = runner
            .run_stream(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await
            .unwrap();
        let mut stdout = Vec::new();
        let mut found_end = false;
        while let Some(item) = stream.next().await {
            match item.item {
                Some(Item::Data(data)) => {
                    let result =
                        ProstMessageCodec::deserialize_message::<CommandResult>(&data).unwrap();
                    if let Some(line) = result.stdout {
                        stdout.push(line);
                    }
                }
                Some(Item::End(_)) => {
                    found_end = true;
                    break;
                }
                Some(Item::FinalCollected(_)) | None => {}
            }
        }

        assert_eq!(stdout, vec!["stdin for stream execution"]);
        assert!(found_end);
    }

    #[tokio::test]
    async fn test_run_stream_cancels_while_waiting_for_stdin_writer() {
        use crate::runner::cancellation_helper::CancelMonitoringHelper;
        use crate::runner::test_common::mock::MockCancellationManager;

        let cancellation_token = CancellationToken::new();
        let cancel_helper = CancelMonitoringHelper::new(Box::new(
            MockCancellationManager::new_with_token(cancellation_token.clone()),
        ));
        let mut runner = CommandRunnerImpl::new_with_cancel_monitoring(cancel_helper);
        let arg = CommandArgs {
            // Close output immediately, keep stdin open, and do not read from it.
            // This makes the output readers finish while the stdin writer is blocked.
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exec 1>&- 2>&-; sleep 30".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: "x".repeat(16 * 1024 * 1024),
        };
        let arg = ProstMessageCodec::serialize_message(&arg).unwrap();

        let execution = tokio::spawn(async move {
            let mut stream = runner.run_stream(&arg, HashMap::new(), None).await.unwrap();
            while let Some(item) = stream.next().await {
                if matches!(item.item, Some(Item::End(_))) {
                    break;
                }
            }
        });
        sleep(Duration::from_millis(100)).await;
        cancellation_token.cancel();

        tokio::time::timeout(Duration::from_secs(1), execution)
            .await
            .expect("cancellation should abort the blocked stdin writer while waiting for exit")
            .unwrap();
    }

    /// Runs `script` via bash in stream mode and returns the (stdout, stderr)
    /// lines of the intermediate Data items.
    async fn stream_output_lines(script: &str) -> (Vec<String>, Vec<String>) {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };
        let mut stream = runner
            .run_stream(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await
            .unwrap();
        let (mut stdout, mut stderr) = (vec![], vec![]);
        while let Some(item) = stream.next().await {
            if let Some(Item::Data(data)) = item.item {
                let result =
                    ProstMessageCodec::deserialize_message::<CommandResult>(&data).unwrap();
                stdout.extend(result.stdout);
                stderr.extend(result.stderr);
            }
        }
        (stdout, stderr)
    }

    #[tokio::test]
    async fn test_run_stream_emits_unterminated_last_stdout_line() {
        let (stdout, stderr) = stream_output_lines("printf 'a\\nb'").await;
        assert_eq!(stdout, vec!["a", "b"]);
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn test_run_stream_emits_unterminated_last_stderr_line() {
        let (stdout, stderr) = stream_output_lines("printf 'a\\nb' >&2").await;
        assert!(stdout.is_empty());
        assert_eq!(stderr, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn test_run_stream_does_not_duplicate_terminated_last_line() {
        let (stdout, _) = stream_output_lines("printf 'a\\nb\\n'").await;
        assert_eq!(stdout, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn test_run_stream_emits_single_unterminated_line() {
        let (stdout, _) = stream_output_lines("printf 'x'").await;
        assert_eq!(stdout, vec!["x"]);
    }

    #[tokio::test]
    async fn test_run_stream_emits_nothing_for_empty_output() {
        let (stdout, stderr) = stream_output_lines("true").await;
        assert!(stdout.is_empty());
        assert!(stderr.is_empty());
    }

    #[tokio::test]
    async fn test_run_stream_with_multiple_lines() {
        use std::io::{self, Write};

        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec![
                "-c".to_string(),
                "echo 'Line 1'; sleep 0.1; echo 'Line 2'; sleep 0.1; echo 'Line 3'".to_string(),
            ],
            with_memory_monitoring: true,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        eprintln!("\n=== Starting stream test with multiple lines ===");

        let stream_result = runner
            .run_stream(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(stream_result.is_ok());
        let stream = stream_result.unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(bool, bool, usize)>(10);

        // Spawn a task to process the stream so we can see real-time output
        tokio::spawn(async move {
            let mut stream = stream;
            let mut found_final_result = false;
            let mut found_end = false;
            let mut line_count = 0;
            let start_time = Instant::now();

            eprintln!("Stream processing started...");
            io::stderr().flush().unwrap();

            // Process all items from the stream
            while let Some(item) = stream.next().await {
                let elapsed = start_time.elapsed().as_millis();

                match item.item {
                    Some(Item::Data(data)) => {
                        // Deserialize the data as CommandResult
                        let result = ProstMessageCodec::deserialize_message::<CommandResult>(&data);
                        assert!(
                            result.is_ok(),
                            "Should be able to deserialize the data as CommandResult"
                        );

                        let result = result.unwrap();

                        if let Some(stdout) = result.stdout {
                            // This is an intermediate output line
                            let stdout_str = &stdout;
                            eprintln!("[{}ms] STDOUT: {}", elapsed, stdout_str.trim());
                            io::stderr().flush().unwrap();

                            if stdout_str.contains("Line") {
                                line_count += 1;
                            }
                        } else if let Some(stderr) = result.stderr {
                            // This is an error or stderr output
                            let stderr_str = &stderr;
                            eprintln!("[{}ms] STDERR: {}", elapsed, stderr_str.trim());
                            io::stderr().flush().unwrap();

                            if stderr_str.contains("Line") {
                                line_count += 1;
                            }
                        } else if result.exit_code.is_some() && result.execution_time_ms.is_some() {
                            // This is the final result packet
                            eprintln!(
                                "[{}ms] RESULT: exit_code={:?}, execution_time={}ms",
                                elapsed,
                                result.exit_code,
                                result.execution_time_ms.unwrap_or(0)
                            );
                            io::stderr().flush().unwrap();

                            found_final_result = true;
                        }

                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Some(Item::End(_)) => {
                        eprintln!("[{elapsed}ms] END marker received");
                        io::stderr().flush().unwrap();
                        found_end = true;
                        break;
                    }
                    Some(Item::FinalCollected(_)) => {
                        eprintln!("[{elapsed}ms] FinalCollected item received");
                        io::stderr().flush().unwrap();
                    }
                    None => {
                        eprintln!("[{elapsed}ms] Empty item received");
                        io::stderr().flush().unwrap();
                    }
                }
            }

            eprintln!(
                "Stream processing completed: lines={line_count}, final_result={found_final_result}, end_marker={found_end}"
            );
            io::stderr().flush().unwrap();

            // Send results back to the test
            let _ = tx.send((found_final_result, found_end, line_count)).await;
        });

        // Wait for the stream processing to complete and get results
        if let Some((found_final_result, found_end, line_count)) = rx.recv().await {
            assert!(
                line_count >= 3,
                "Stream should capture at least 3 lines of output"
            );
            assert!(
                found_final_result,
                "Stream should produce a final CommandResult"
            );
            assert!(found_end, "Stream should produce an end marker");
            eprintln!("=== Stream test with multiple lines completed successfully ===\n");
            io::stderr().flush().unwrap();
        } else {
            panic!("Failed to receive results from stream processing task");
        }
    }

    #[tokio::test]
    async fn test_graceful_cancel() {
        eprintln!("=== Starting graceful cancellation test ===");

        // Test approach: Execute a long-running command and then test cancel on a separate runner
        // This verifies the cancel() method works when there's a child process

        let mut runner1 = CommandRunnerImpl::new();
        let mut runner2 = CommandRunnerImpl::new();

        let arg = CommandArgs {
            command: "/bin/sleep".to_string(),
            // Still running when runner2 is cancelled below
            args: vec!["0.3".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let arg_bytes = ProstMessageCodec::serialize_message(&arg).unwrap();
        let metadata = HashMap::new();

        // Start the command and immediately prepare for cancellation test
        let start_time = std::time::Instant::now();

        // First, start a command that we will cancel
        let execution_task =
            tokio::spawn(async move { runner1.run(&arg_bytes, metadata, None).await });

        // Wait a moment, then test cancel on the second runner (which has no active process)
        sleep(Duration::from_millis(100)).await;
        use crate::runner::cancellation::CancelMonitoring;
        runner2.request_cancellation().await.unwrap(); // This should not panic
        eprintln!("Cancel on runner2 (no active process) completed successfully");

        // Wait for the original command to complete or timeout
        let result = tokio::time::timeout(Duration::from_secs(5), execution_task).await;

        let elapsed = start_time.elapsed();
        eprintln!("Total execution time: {elapsed:?}");

        match result {
            Ok(task_result) => {
                let (execution_result, _metadata) = task_result.unwrap();
                match execution_result {
                    Ok(bytes) => {
                        let command_result =
                            ProstMessageCodec::deserialize_message::<CommandResult>(&bytes)
                                .unwrap();
                        eprintln!("Exit code: {:?}", command_result.exit_code);
                        // Sleep should complete normally since we didn't cancel runner1
                        assert_eq!(
                            command_result.exit_code,
                            Some(0),
                            "Sleep should complete normally"
                        );
                    }
                    Err(e) => {
                        eprintln!("Command failed unexpectedly: {e}");
                        panic!("Sleep command should complete successfully");
                    }
                }
            }
            Err(_) => {
                panic!("Command should complete within 5 seconds");
            }
        }

        eprintln!("=== Graceful cancellation test completed ===");
    }

    // Note: Complex cancellation tests moved to app-wrapper integration tests
    // runner crate level tests focus on basic functionality only

    // ============================================================
    // collect_stream tests
    // ============================================================

    /// Helper function to create a mock stream from CommandResult chunks
    fn create_mock_command_stream(
        chunks: Vec<CommandResult>,
        metadata: HashMap<String, String>,
    ) -> BoxStream<'static, ResultOutputItem> {
        use prost::Message;
        let stream = async_stream::stream! {
            for chunk in chunks {
                yield ResultOutputItem {
                    item: Some(Item::Data(chunk.encode_to_vec())),
                };
            }
            yield ResultOutputItem {
                item: Some(Item::End(proto::jobworkerp::data::Trailer { metadata, ..Default::default() })),
            };
        };
        Box::pin(stream)
    }

    #[tokio::test]
    async fn test_collect_stream_single_chunk() {
        let runner = CommandRunnerImpl::new();
        let chunk = CommandResult {
            stdout: Some("Hello, World!".to_string()),
            stderr: None,
            exit_code: Some(0),
            execution_time_ms: Some(100),
            started_at: Some(1234567890),
            max_memory_usage_kb: Some(1024),
        };

        let mut metadata = HashMap::new();
        metadata.insert("key".to_string(), "value".to_string());

        let stream = create_mock_command_stream(vec![chunk], metadata.clone());
        let (result_bytes, result_metadata) = runner.collect_stream(stream, None).await.unwrap();

        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.stdout, Some("Hello, World!".to_string()));
        assert_eq!(result.stderr, None);
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.execution_time_ms, Some(100));
        assert_eq!(result.started_at, Some(1234567890));
        assert_eq!(result.max_memory_usage_kb, Some(1024));
        assert_eq!(result_metadata.get("key"), Some(&"value".to_string()));
    }

    #[tokio::test]
    async fn test_collect_stream_multiple_chunks_concatenates_stdout_stderr() {
        let runner = CommandRunnerImpl::new();
        let chunks = vec![
            CommandResult {
                stdout: Some("Hello, ".to_string()),
                stderr: Some("Error1 ".to_string()),
                exit_code: None,
                execution_time_ms: None,
                started_at: None,
                max_memory_usage_kb: None,
            },
            CommandResult {
                stdout: Some("World!".to_string()),
                stderr: Some("Error2".to_string()),
                exit_code: Some(0),
                execution_time_ms: Some(200),
                started_at: Some(1234567890),
                max_memory_usage_kb: Some(2048),
            },
        ];

        let stream = create_mock_command_stream(chunks, HashMap::new());
        let (result_bytes, _) = runner.collect_stream(stream, None).await.unwrap();

        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.stdout, Some("Hello, World!".to_string()));
        assert_eq!(result.stderr, Some("Error1 Error2".to_string()));
        assert_eq!(result.exit_code, Some(0));
        assert_eq!(result.execution_time_ms, Some(200));
    }

    #[tokio::test]
    async fn test_collect_stream_uses_last_exit_code() {
        let runner = CommandRunnerImpl::new();
        let chunks = vec![
            CommandResult {
                stdout: Some("part1".to_string()),
                stderr: None,
                exit_code: Some(1), // intermediate exit code
                execution_time_ms: Some(50),
                started_at: Some(100),
                max_memory_usage_kb: Some(512),
            },
            CommandResult {
                stdout: Some("part2".to_string()),
                stderr: None,
                exit_code: Some(0), // final exit code
                execution_time_ms: Some(100),
                started_at: Some(200),
                max_memory_usage_kb: Some(1024),
            },
        ];

        let stream = create_mock_command_stream(chunks, HashMap::new());
        let (result_bytes, _) = runner.collect_stream(stream, None).await.unwrap();

        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.stdout, Some("part1part2".to_string()));
        assert_eq!(result.exit_code, Some(0)); // last chunk's exit_code
        assert_eq!(result.execution_time_ms, Some(100)); // last chunk's value
        assert_eq!(result.started_at, Some(200)); // last chunk's value
        assert_eq!(result.max_memory_usage_kb, Some(1024)); // last chunk's value
    }

    #[tokio::test]
    async fn test_collect_stream_empty_chunks() {
        let runner = CommandRunnerImpl::new();
        let chunks: Vec<CommandResult> = vec![];

        let stream = create_mock_command_stream(chunks, HashMap::new());
        let (result_bytes, _) = runner.collect_stream(stream, None).await.unwrap();

        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.stdout, None);
        assert_eq!(result.stderr, None);
        assert_eq!(result.exit_code, None);
    }

    #[tokio::test]
    async fn test_run_with_nonzero_exit_code_default_behavior() {
        // Default: treat_nonzero_as_error = false, so non-zero exit code is NOT an error
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exit 1".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should succeed (backward compatible behavior)
        assert!(
            res.0.is_ok(),
            "Default behavior should not treat non-zero exit code as error"
        );
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.exit_code, Some(1));
    }

    #[tokio::test]
    async fn test_run_with_nonzero_exit_code_as_error() {
        // treat_nonzero_as_error = true, so non-zero exit code IS an error
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec![
                "-c".to_string(),
                "echo 'error message' >&2; exit 1".to_string(),
            ],
            with_memory_monitoring: false,
            treat_nonzero_as_error: true,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should fail
        assert!(
            res.0.is_err(),
            "Should return error when treat_nonzero_as_error is true and exit code is non-zero"
        );
        let err = res.0.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("exit"),
            "Error message should contain exit code info"
        );
    }

    #[tokio::test]
    async fn test_run_with_zero_exit_code_and_treat_as_error() {
        // treat_nonzero_as_error = true, but exit code is 0 -> success
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exit 0".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: true,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should succeed
        assert!(
            res.0.is_ok(),
            "Zero exit code should succeed even with treat_nonzero_as_error=true"
        );
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn test_run_with_custom_success_exit_codes() {
        // success_exit_codes = [0, 1], so exit code 1 should be success
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exit 1".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should succeed because exit code 1 is in success_exit_codes
        assert!(
            res.0.is_ok(),
            "Exit code 1 should be treated as success when in success_exit_codes"
        );
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        assert_eq!(result.exit_code, Some(1));
    }

    #[tokio::test]
    async fn test_run_with_custom_success_exit_codes_failure() {
        // success_exit_codes = [0, 1], so exit code 2 should be error
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/bash".to_string(),
            args: vec!["-c".to_string(), "exit 2".to_string()],
            with_memory_monitoring: false,
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        // Should fail because exit code 2 is NOT in success_exit_codes
        assert!(
            res.0.is_err(),
            "Exit code 2 should be treated as error when not in success_exit_codes"
        );
    }

    fn command_args(command: &str, args: &[&str], treat_nonzero_as_error: bool) -> Vec<u8> {
        ProstMessageCodec::serialize_message(&CommandArgs {
            command: command.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
            with_memory_monitoring: false,
            treat_nonzero_as_error,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        })
        .unwrap()
    }

    /// Drains a COMMAND stream and returns its Data results and End trailer.
    async fn drain_command_stream(
        runner: &mut CommandRunnerImpl,
        arg: &[u8],
    ) -> (Vec<CommandResult>, proto::jobworkerp::data::Trailer) {
        let mut stream = runner.run_stream(arg, HashMap::new(), None).await.unwrap();
        let mut results = Vec::new();
        while let Some(item) = stream.next().await {
            match item.item {
                Some(Item::Data(data)) => results
                    .push(ProstMessageCodec::deserialize_message::<CommandResult>(&data).unwrap()),
                Some(Item::End(trailer)) => return (results, trailer),
                Some(Item::FinalCollected(_)) | None => {}
            }
        }
        panic!("COMMAND stream ended without an End item");
    }

    fn assert_command_error(
        trailer: &proto::jobworkerp::data::Trailer,
        code: proto::jobworkerp::data::StreamErrorCode,
    ) {
        let error = trailer.error.as_ref().expect("End must carry the failure");
        assert_eq!(error.code, code as i32, "{error:?}");
        assert_eq!(error.origin, "COMMAND");
        assert!(!trailer.metadata.contains_key("__command_exit_error"));
    }

    #[tokio::test]
    async fn stream_end_reports_success_and_result_data_failures_without_error() {
        let mut runner = CommandRunnerImpl::new();
        let (_, trailer) =
            drain_command_stream(&mut runner, &command_args("/bin/true", &[], true)).await;
        assert_eq!(trailer.error, None);

        // A non-zero exit is result data unless treat_nonzero_as_error is set.
        let (results, trailer) = drain_command_stream(
            &mut runner,
            &command_args("/bin/bash", &["-c", "exit 3"], false),
        )
        .await;
        assert_eq!(trailer.error, None);
        assert!(results.iter().any(|r| r.exit_code == Some(3)));
    }

    #[tokio::test]
    async fn stream_end_reports_nonzero_exit_treated_as_error() {
        let mut runner = CommandRunnerImpl::new();
        let arg = command_args("/bin/bash", &["-c", "exit 3"], true);
        let (results, trailer) = drain_command_stream(&mut runner, &arg).await;
        assert!(results.iter().any(|r| r.exit_code == Some(3)));
        assert_command_error(
            &trailer,
            proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
        );

        let stream = runner.run_stream(&arg, HashMap::new(), None).await.unwrap();
        assert!(runner.collect_stream(stream, None).await.is_err());
    }

    #[tokio::test]
    async fn stream_end_reports_spawn_failure_after_the_error_result() {
        let mut runner = CommandRunnerImpl::new();
        let (results, trailer) = drain_command_stream(
            &mut runner,
            &command_args("/nonexistent/command-for-test", &[], false),
        )
        .await;
        assert!(!results.is_empty(), "the error CommandResult is still sent");
        assert_command_error(
            &trailer,
            proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
        );
    }

    #[tokio::test]
    async fn stream_end_reports_cancellation() {
        use crate::runner::cancellation_helper::CancelMonitoringHelper;
        use crate::runner::test_common::mock::MockCancellationManager;

        let cancellation_token = CancellationToken::new();
        let cancel_helper = CancelMonitoringHelper::new(Box::new(
            MockCancellationManager::new_with_token(cancellation_token.clone()),
        ));
        let mut runner = CommandRunnerImpl::new_with_cancel_monitoring(cancel_helper);
        let arg = command_args("/bin/bash", &["-c", "echo started; sleep 30"], false);
        let canceller = tokio::spawn(async move {
            sleep(Duration::from_millis(300)).await;
            cancellation_token.cancel();
        });
        let (_, trailer) = tokio::time::timeout(
            Duration::from_secs(10),
            drain_command_stream(&mut runner, &arg),
        )
        .await
        .expect("cancellation must end the stream");
        canceller.await.unwrap();
        assert_command_error(
            &trailer,
            proto::jobworkerp::data::StreamErrorCode::Cancelled,
        );
    }

    #[tokio::test]
    async fn test_collect_stream_with_exit_code_error() {
        let runner = CommandRunnerImpl::new();
        let chunks: Vec<CommandResult> = vec![
            CommandResult {
                stdout: Some("output".to_string()),
                stderr: Some("error output".to_string()),
                exit_code: None,
                execution_time_ms: None,
                started_at: None,
                max_memory_usage_kb: None,
            },
            CommandResult {
                stdout: None,
                stderr: None,
                exit_code: Some(1),
                execution_time_ms: Some(100),
                started_at: Some(200),
                max_memory_usage_kb: None,
            },
        ];

        let items = chunks
            .into_iter()
            .map(|chunk| ResultOutputItem {
                item: Some(Item::Data(
                    ProstMessageCodec::serialize_message(&chunk).unwrap(),
                )),
            })
            .chain(std::iter::once(command_error_end(
                &Trailer::default(),
                StreamErrorCode::ExecutionFailed,
                "Command 'test' exited with code Some(1)",
            )));
        let result = runner
            .collect_stream(futures::stream::iter(items).boxed(), None)
            .await;

        let err = result.expect_err("a failed End must fail the collect");
        assert!(
            err.downcast_ref::<proto::stream_error::StreamFailedError>()
                .is_some()
        );
        let err_str = format!("{err:#}");
        assert!(err_str.contains("exited with code"), "{err_str}");
        assert!(
            err_str.contains("error output"),
            "stderr is kept: {err_str}"
        );
    }

    #[tokio::test]
    async fn test_run_with_working_dir() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "pwd".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "/tmp".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(res.0.is_ok());
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();

        let stdout = result.stdout.unwrap_or_default();
        assert!(stdout.trim().eq("/tmp") || stdout.trim().ends_with("/tmp"));
    }

    // An invalid UTF-8 line, then more than a pipe buffer (64KB) of output.
    const LONG_OUTPUT_AFTER_INVALID_LINE: &str =
        r"printf '\343\201\n'; head -c 200000 /dev/zero | tr '\0' a; printf '\nend\n'";

    /// Runs `sh -c script` without streaming, failing instead of hanging if the
    /// output is not read to the end.
    async fn run_shell(script: &str) -> CommandResult {
        let mut runner = CommandRunnerImpl::new();
        let arg = command_args("sh", &["-c", script], false);
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            runner.run(&arg, HashMap::new(), None),
        )
        .await
        .expect("run() must read the output to the end");
        ProstMessageCodec::deserialize_message::<CommandResult>(&res.0.unwrap()).unwrap()
    }

    fn assert_long_output_after_invalid_line(output: &str) {
        let lines: Vec<&str> = output.split('\n').collect();
        assert_eq!(3, lines.len());
        assert_eq!("\u{FFFD}", lines[0]);
        assert_eq!(200_000, lines[1].len());
        assert!(lines[1].bytes().all(|b| b == b'a'));
        assert_eq!("end", lines[2]);
    }

    #[tokio::test]
    async fn run_reads_stdout_past_an_invalid_utf8_line() {
        let result = run_shell(LONG_OUTPUT_AFTER_INVALID_LINE).await;
        assert_eq!(Some(0), result.exit_code);
        assert_long_output_after_invalid_line(&result.stdout.unwrap());
    }

    #[tokio::test]
    async fn run_reads_stderr_past_an_invalid_utf8_line() {
        let result = run_shell(&format!("{{ {LONG_OUTPUT_AFTER_INVALID_LINE}; }} >&2")).await;
        assert_eq!(Some(0), result.exit_code);
        assert_long_output_after_invalid_line(&result.stderr.unwrap());
    }

    #[tokio::test]
    async fn run_keeps_lines_after_a_short_invalid_utf8_line() {
        let result = run_shell(r"printf 'a\n\343\201\nb\n'").await;
        assert_eq!(Some("a\n\u{FFFD}\nb"), result.stdout.as_deref());
    }

    #[tokio::test]
    async fn run_strips_carriage_returns_and_keeps_empty_and_unterminated_lines() {
        let result = run_shell(r"printf 'x\r\n\ny'").await;
        assert_eq!(Some("x\n\ny"), result.stdout.as_deref());
    }

    #[test]
    fn test_parse_command_with_args_unit() {
        // args non-empty: command is not split
        let (cmd, args) = parse_command_with_args("echo hello", &["world".to_string()]);
        assert_eq!(cmd, "echo hello");
        assert_eq!(args, vec!["world"]);

        // args empty, simple command with arguments
        let (cmd, args) = parse_command_with_args("/bin/echo Hello World", &[]);
        assert_eq!(cmd, "/bin/echo");
        assert_eq!(args, vec!["Hello", "World"]);

        // args empty, quoted arguments
        let (cmd, args) = parse_command_with_args("/bin/echo 'Hello World'", &[]);
        assert_eq!(cmd, "/bin/echo");
        assert_eq!(args, vec!["Hello World"]);

        // args empty, double-quoted arguments
        let (cmd, args) = parse_command_with_args("/bin/echo \"Hello World\"", &[]);
        assert_eq!(cmd, "/bin/echo");
        assert_eq!(args, vec!["Hello World"]);

        // args empty, command only (no arguments)
        let (cmd, args) = parse_command_with_args("/bin/echo", &[]);
        assert_eq!(cmd, "/bin/echo");
        assert!(args.is_empty());

        // args empty, empty command string
        let (cmd, args) = parse_command_with_args("", &[]);
        assert_eq!(cmd, "");
        assert!(args.is_empty());

        // quoted path with spaces is treated as a single executable
        let (cmd, args) = parse_command_with_args("'/opt/My App/bin/tool'", &[]);
        assert_eq!(cmd, "/opt/My App/bin/tool");
        assert!(args.is_empty());

        // quoted path with spaces and arguments
        let (cmd, args) = parse_command_with_args("'/opt/My App/bin/tool' --flag value", &[]);
        assert_eq!(cmd, "/opt/My App/bin/tool");
        assert_eq!(args, vec!["--flag", "value"]);

        // unquoted path with spaces is split (expected POSIX behavior)
        let (cmd, args) = parse_command_with_args("/opt/My App/bin/tool", &[]);
        assert_eq!(cmd, "/opt/My");
        assert_eq!(args, vec!["App/bin/tool"]);

        // path with spaces via args field is preserved as-is
        let (cmd, args) = parse_command_with_args("/opt/My App/bin/tool", &["--flag".to_string()]);
        assert_eq!(cmd, "/opt/My App/bin/tool");
        assert_eq!(args, vec!["--flag"]);
    }

    #[tokio::test]
    async fn test_run_with_args_in_command() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo Hello World".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(res.0.is_ok());
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        let stdout = result.stdout.unwrap_or_default();
        assert!(stdout.contains("Hello World"));
        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn test_run_with_quoted_args_in_command() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo 'Hello World'".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let res = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(res.0.is_ok());
        let result_bytes = res.0.unwrap();
        let result =
            ProstMessageCodec::deserialize_message::<CommandResult>(&result_bytes).unwrap();
        let stdout = result.stdout.unwrap_or_default();
        assert!(stdout.contains("Hello World"));
        assert_eq!(result.exit_code, Some(0));
    }

    #[tokio::test]
    async fn test_run_stream_with_args_in_command() {
        let mut runner = CommandRunnerImpl::new();
        let arg = CommandArgs {
            command: "/bin/echo Stream auto-split test".to_string(),
            args: vec![],
            with_memory_monitoring: false,
            treat_nonzero_as_error: false,
            success_exit_codes: vec![],
            working_dir: "".to_string(),
            stdin: String::new(),
        };

        let stream_result = runner
            .run_stream(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;

        assert!(stream_result.is_ok());
        let mut stream = stream_result.unwrap();

        let mut found_stdout_data = false;
        let mut found_final_result = false;
        let mut found_end = false;

        while let Some(item) = stream.next().await {
            match item.item {
                Some(Item::Data(data)) => {
                    let result =
                        ProstMessageCodec::deserialize_message::<CommandResult>(&data).unwrap();
                    if let Some(stdout) = result.stdout {
                        if stdout.contains("Stream auto-split test") {
                            found_stdout_data = true;
                        }
                    } else if result.exit_code.is_some() && result.execution_time_ms.is_some() {
                        found_final_result = true;
                    }
                }
                Some(Item::End(_)) => {
                    found_end = true;
                    break;
                }
                Some(Item::FinalCollected(_)) | None => {}
            }
        }

        assert!(
            found_stdout_data,
            "Stream should produce CommandResult with stdout containing auto-split args"
        );
        assert!(
            found_final_result,
            "Stream should produce a final CommandResult with exit code and execution time"
        );
        assert!(found_end, "Stream should produce an end marker");
    }
}

// CommandRunnerImpl uses the blanket implementation of CancellableRunner
// The streaming support is provided through the UseCancelMonitoringHelper trait
