//! Execution core shared by the DOCKER methods: streams the output of a
//! started process as events without buffering it, and stops the process on
//! cancellation, the time limit or when the events are dropped.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bollard::Docker;
use bollard::container::LogOutput;
use bollard::query_parameters::{KillContainerOptions, RemoveContainerOptions};
use command_utils::util::datetime;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use jobworkerp_base::error::JobWorkerError;
use prost::bytes::Bytes;
use proto::jobworkerp::data::ResultOutputItem;
use tokio::io::AsyncWrite;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::exec_slot::ExecSlot;
use super::result;
use crate::jobworkerp::runner::{DockerArgs, DockerResult};
use crate::runner::FeedData;
use crate::runner::client_feed::{TerminalInput, spawn_client_feed};
use crate::runner::sleep_until;
use crate::runner::stream_collect::{STDERR, STDOUT};

pub(super) type OutputStream =
    Pin<Box<dyn Stream<Item = std::result::Result<LogOutput, bollard::errors::Error>> + Send>>;

/// Output and termination of a started process.
#[derive(Debug)]
pub(super) enum DockerEvent {
    Output {
        stream: &'static str,
        data: Bytes,
    },
    /// The process exited; a run-mode container has already been removed.
    Exited {
        exit_code: Option<i32>,
    },
    /// The cancellation token fired; the process is being stopped.
    Cancelled,
    /// The overall time limit passed; the process is being stopped.
    TimedOut,
    /// The output stream broke (the process is being stopped) or cleaning up
    /// after the exit failed.
    Failed(anyhow::Error),
}

/// Values reported with the result of an execution.
#[derive(Debug, Clone)]
pub(super) struct ExecutionContext {
    pub(super) container_id: String,
    pub(super) clock: ExecutionClock,
    /// Names the execution in messages ("Docker exec" / "Docker container").
    pub(super) subject: &'static str,
}

/// When a job started; taken before the image pull and container or exec
/// creation, so the reported execution time includes them.
#[derive(Debug, Clone, Copy)]
pub(super) struct ExecutionClock {
    /// Unix time in seconds
    pub(super) started_at: u64,
    start_time: std::time::Instant,
}

impl ExecutionClock {
    pub(super) fn start() -> Self {
        Self {
            started_at: u64::try_from(datetime::now_seconds()).unwrap_or(0),
            start_time: std::time::Instant::now(),
        }
    }

    pub(super) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.start_time.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// Spawns cleanup on the current Tokio runtime; drops can run outside one.
pub(super) fn spawn_on_current_runtime<F>(future: F, what: &str) -> Option<JoinHandle<()>>
where
    F: Future<Output = ()> + Send + 'static,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(handle.spawn(future)),
        Err(_) => {
            tracing::warn!("no Tokio runtime to {}", what);
            None
        }
    }
}

/// Kills a container; failures are only logged because the caller restarts
/// or removes the container afterwards anyway.
pub(super) async fn kill_container(docker: Docker, container_id: String) {
    if let Err(e) = docker
        .kill_container(&container_id, None::<KillContainerOptions>)
        .await
    {
        tracing::warn!("failed to kill Docker container {}: {}", container_id, e);
    }
}

/// Removes a container, killing its process if it still runs.
pub(super) async fn remove_container_forced(
    docker: &Docker,
    container_id: &str,
) -> std::result::Result<(), bollard::errors::Error> {
    let options = RemoveContainerOptions {
        force: true,
        ..Default::default()
    };
    docker.remove_container(container_id, Some(options)).await
}

/// One-off run-mode container, removed when the execution does not finish
/// normally (cancellation, time limit, dropped stream or run future).
#[derive(Debug)]
pub(super) struct ContainerGuard {
    docker: Docker,
    id: String,
    armed: bool,
}

impl ContainerGuard {
    pub(super) fn new(docker: Docker, id: String) -> Self {
        Self {
            docker,
            id,
            armed: true,
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Reads the exit code of the exited process and removes the container.
    async fn finish(mut self) -> Result<Option<i32>> {
        let exit_code = self
            .docker
            .inspect_container(&self.id, None)
            .await
            .ok()
            .and_then(|i| i.state)
            .and_then(|s| s.exit_code.map(|c| c as i32));
        self.armed = false;
        remove_container_forced(&self.docker, &self.id)
            .await
            .map_err(JobWorkerError::DockerError)?;
        Ok(exit_code)
    }
}

impl Drop for ContainerGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (docker, id) = (self.docker.clone(), std::mem::take(&mut self.id));
        let what = format!("remove Docker container {id}");
        spawn_on_current_runtime(
            async move {
                if let Err(e) = remove_container_forced(&docker, &id).await {
                    tracing::warn!("failed to remove Docker container {}: {}", id, e);
                }
            },
            &what,
        );
    }
}

/// Exec in the exec-mode resident container. Stops the exec (by killing the
/// container) when it does not finish normally.
#[derive(Debug)]
pub(super) struct ExecGuard {
    slot: Arc<ExecSlot>,
    generation: u64,
    docker: Docker,
    container_id: String,
    exec_id: String,
    finished: bool,
}

impl ExecGuard {
    pub(super) fn new(
        slot: Arc<ExecSlot>,
        docker: Docker,
        container_id: String,
        exec_id: String,
    ) -> Self {
        let generation = slot.begin();
        Self {
            slot,
            generation,
            docker,
            container_id,
            exec_id,
            finished: false,
        }
    }

    /// Reads the exit code of the exited exec.
    async fn finish(mut self) -> Option<i32> {
        let exit_code = self
            .docker
            .inspect_exec(&self.exec_id)
            .await
            .ok()
            .and_then(|i| i.exit_code.map(|c| c as i32));
        self.finished = true;
        self.slot.finish(self.generation);
        exit_code
    }
}

impl Drop for ExecGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.slot.abort(
                Some(self.generation),
                kill_container(self.docker.clone(), self.container_id.clone()),
            );
        }
    }
}

pub(super) enum ExecutionTarget {
    Container(ContainerGuard),
    Exec(ExecGuard),
}

impl ExecutionTarget {
    async fn finish(self) -> Result<Option<i32>> {
        match self {
            Self::Container(guard) => guard.finish().await,
            Self::Exec(guard) => Ok(guard.finish().await),
        }
    }
}

/// A process whose output is attached and which is running.
pub(super) struct StartedExecution {
    output: OutputStream,
    target: ExecutionTarget,
    context: ExecutionContext,
    /// Forwards client input to the process's stdin while its output streams.
    client_feed: Option<tokio_util::task::AbortOnDropHandle<()>>,
}

impl StartedExecution {
    pub(super) fn new(
        output: OutputStream,
        target: ExecutionTarget,
        clock: ExecutionClock,
    ) -> Self {
        let (container_id, subject) = match &target {
            ExecutionTarget::Container(guard) => (guard.id.clone(), "Docker container"),
            ExecutionTarget::Exec(guard) => (guard.container_id.clone(), "Docker exec"),
        };
        Self {
            output,
            target,
            context: ExecutionContext {
                container_id,
                clock,
                subject,
            },
            client_feed: None,
        }
    }

    /// Writes client input to the process's stdin until the final feed, the
    /// cancellation or the end of the output.
    pub(super) fn with_client_feed(
        mut self,
        feed: tokio::sync::mpsc::Receiver<FeedData>,
        stdin: Pin<Box<dyn AsyncWrite + Send>>,
        cancel: &CancellationToken,
    ) -> Self {
        self.client_feed = Some(spawn_client_feed(
            feed,
            TerminalInput(stdin),
            cancel.clone(),
        ));
        self
    }

    /// Runs to the end and returns the whole result (the `run` method).
    pub(super) async fn collect_result(
        self,
        cancel: CancellationToken,
        args: &DockerArgs,
    ) -> Result<DockerResult> {
        let (events, context) = self.into_events(cancel, None);
        result::collect_run_result(events, args, &context).await
    }

    /// Streams the result items as the output arrives (the `run_stream` method).
    pub(super) fn into_result_stream(
        self,
        cancel: CancellationToken,
        timeout: Option<Duration>,
        args: DockerArgs,
        metadata: HashMap<String, String>,
    ) -> BoxStream<'static, ResultOutputItem> {
        let (events, context) = self.into_events(cancel, timeout);
        result::into_result_items(events, args, context, metadata)
    }

    /// Streams the output as events until the process exits, `cancel` fires or
    /// `timeout` passes (measured from now).
    fn into_events(
        self,
        cancel: CancellationToken,
        timeout: Option<Duration>,
    ) -> (BoxStream<'static, DockerEvent>, ExecutionContext) {
        let StartedExecution {
            mut output,
            target,
            context,
            client_feed,
        } = self;
        let deadline = timeout.and_then(|timeout| tokio::time::Instant::now().checked_add(timeout));
        let subject = context.subject;
        let events = async_stream::stream! {
            let _client_feed = client_feed;
            let deadline_passed = sleep_until(deadline);
            tokio::pin!(deadline_passed);
            let cancelled = cancel.cancelled();
            tokio::pin!(cancelled);
            // `None` when the process exited, otherwise the event that stopped it.
            let stopped = loop {
                let wake = tokio::select! {
                    item = output.next() => Wake::Output(item),
                    _ = &mut cancelled => Wake::Stop(DockerEvent::Cancelled),
                    _ = &mut deadline_passed => Wake::Stop(DockerEvent::TimedOut),
                };
                match wake {
                    Wake::Output(Some(Ok(log))) => {
                        if let Some(event) = output_event(log) {
                            yield event;
                        }
                    }
                    Wake::Output(Some(Err(e))) => {
                        // The process may still be running and its output is
                        // incomplete, so it is stopped and the job fails.
                        tracing::error!("Docker output stream error: {}", e);
                        let error = anyhow::Error::from(JobWorkerError::DockerError(e))
                            .context(format!("{subject} output stream broke before the exit"));
                        break Some(DockerEvent::Failed(error));
                    }
                    Wake::Output(None) => break None,
                    Wake::Stop(event) => break Some(event),
                }
            };
            match stopped {
                Some(event) => {
                    // Dropping the target stops the process.
                    drop(target);
                    yield event;
                }
                None => {
                    yield match target.finish().await {
                        Ok(exit_code) => DockerEvent::Exited { exit_code },
                        Err(e) => DockerEvent::Failed(e),
                    };
                }
            }
        }
        .boxed();
        (events, context)
    }
}

enum Wake {
    Output(Option<std::result::Result<LogOutput, bollard::errors::Error>>),
    Stop(DockerEvent),
}

fn output_event(log: LogOutput) -> Option<DockerEvent> {
    let (stream, data) = match log {
        LogOutput::StdOut { message } | LogOutput::Console { message } => (STDOUT, message),
        LogOutput::StdErr { message } => (STDERR, message),
        LogOutput::StdIn { .. } => return None,
    };
    Some(DockerEvent::Output { stream, data })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Client whose calls fail at once: nothing listens on port 1.
    fn unreachable_docker() -> Docker {
        Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION).unwrap()
    }

    fn output(items: Vec<std::result::Result<LogOutput, bollard::errors::Error>>) -> OutputStream {
        Box::pin(futures::stream::iter(items))
    }

    fn exec_target(slot: &Arc<ExecSlot>) -> ExecutionTarget {
        ExecutionTarget::Exec(ExecGuard::new(
            slot.clone(),
            unreachable_docker(),
            "c1".to_string(),
            "e1".to_string(),
        ))
    }

    #[tokio::test]
    async fn a_broken_output_stream_fails_and_stops_the_exec() {
        let slot = Arc::new(ExecSlot::default());
        let broken = bollard::errors::Error::DockerStreamError {
            error: "connection reset".to_string(),
        };
        let execution = StartedExecution::new(
            output(vec![
                Ok(LogOutput::StdOut {
                    message: "a".into(),
                }),
                Err(broken),
            ]),
            exec_target(&slot),
            ExecutionClock::start(),
        );
        let (events, _) = execution.into_events(CancellationToken::new(), None);
        let events: Vec<_> = events.collect().await;

        assert_eq!(events.len(), 2, "{events:?}");
        assert!(matches!(events[0], DockerEvent::Output { .. }));
        assert!(
            matches!(&events[1], DockerEvent::Failed(e) if format!("{e:#}").contains("connection reset")),
            "{events:?}"
        );
        // The exec may still be running, so the container must be reset.
        assert!(slot.restarts_before_next_exec().await);
    }

    #[tokio::test]
    async fn a_closed_output_stream_reports_the_exit() {
        let slot = Arc::new(ExecSlot::default());
        let execution =
            StartedExecution::new(output(vec![]), exec_target(&slot), ExecutionClock::start());
        let (events, _) = execution.into_events(CancellationToken::new(), None);
        let events: Vec<_> = events.collect().await;

        assert!(
            matches!(events[..], [DockerEvent::Exited { exit_code: None }]),
            "{events:?}"
        );
        assert!(!slot.restarts_before_next_exec().await);
    }

    #[tokio::test]
    async fn execution_time_includes_the_preparation_before_the_start() {
        let clock = ExecutionClock::start();
        // Stands for pulling the image and creating the container.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let slot = Arc::new(ExecSlot::default());
        let result = StartedExecution::new(output(vec![]), exec_target(&slot), clock)
            .collect_result(CancellationToken::new(), &DockerArgs::default())
            .await
            .unwrap();
        assert!(result.execution_time_ms.unwrap() >= 50, "{result:?}");
        assert_eq!(result.started_at, Some(clock.started_at));
    }

    #[test]
    fn console_output_is_reported_as_stdout_and_stdin_is_ignored() {
        let event = output_event(LogOutput::Console {
            message: "x".into(),
        });
        assert!(matches!(event, Some(DockerEvent::Output { stream, .. }) if stream == STDOUT));
        let event = output_event(LogOutput::StdErr {
            message: "x".into(),
        });
        assert!(matches!(event, Some(DockerEvent::Output { stream, .. }) if stream == STDERR));
        assert!(
            output_event(LogOutput::StdIn {
                message: "x".into()
            })
            .is_none()
        );
    }
}
