// Streaming version of RunTaskExecutor
// Separated from run.rs for better code organization

use crate::workflow::{
    definition::{
        transform::{UseExpressionTransformer, UseJqAndTemplateTransformer},
        workflow::{self, RunJobRunner, RunJobWorker, errors::StandardErrorType},
    },
    execute::{
        context::{
            RunningJobGuard, TaskContext, WorkflowContext, WorkflowStreamEvent, scope_log_secrets,
        },
        expression::UseExpression,
        task::{
            NamedTimeouts, StreamTaskExecutorTrait,
            child_job::{self, ChildJobStage},
            ensure_child_job_can_start, register_started_child_job,
            run::{alias, job_timeout, resolve_run_task_timeout_sec},
        },
    },
};
use anyhow::{Context, Result};
use app::app::job::execute::{JobExecutorWrapper, WorkerForEnqueue};
use command_utils::trace::Tracing;
use futures::stream::BoxStream;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::{
    JobId, QueueType, ResponseType, RunnerId, StreamingType, WorkerData,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::sync::RwLock;

/// RunStreamTaskExecutor - Streaming version of RunTaskExecutor
///
/// This executor implements `TaskExecutorTrait` and internally uses streaming execution.
/// It enqueues jobs with `streaming=true` and `broadcast_results=true`, allowing:
/// - Intermediate results to be accessed via `JobResultService/ListenStream`
/// - Final results to be collected and stored in `TaskContext.raw_output`
pub struct RunStreamTaskExecutor {
    workflow_context: Arc<RwLock<WorkflowContext>>,
    default_task_timeout: Option<Duration>,
    named_timeouts: Arc<NamedTimeouts>,
    task: workflow::RunTask,
    job_executor_wrapper: Arc<JobExecutorWrapper>,
    metadata: Arc<HashMap<String, String>>,
}

impl UseExpression for RunStreamTaskExecutor {}
impl UseJqAndTemplateTransformer for RunStreamTaskExecutor {}
impl UseExpressionTransformer for RunStreamTaskExecutor {}
impl Tracing for RunStreamTaskExecutor {}

impl RunStreamTaskExecutor {
    pub fn new(
        workflow_context: Arc<RwLock<WorkflowContext>>,
        default_task_timeout: Option<Duration>,
        named_timeouts: Arc<NamedTimeouts>,
        job_executor_wrapper: Arc<JobExecutorWrapper>,
        task: workflow::RunTask,
        metadata: Arc<HashMap<String, String>>,
    ) -> Self {
        Self {
            workflow_context,
            default_task_timeout,
            named_timeouts,
            task,
            job_executor_wrapper,
            metadata,
        }
    }
}

type ResultItemStream = BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>;

/// Handle for a started streaming job, containing all info needed to collect results
pub struct StreamingJobHandle {
    pub job_id: JobId,
    pub runner_id: RunnerId,
    pub runner_name: String,
    pub runner_data: proto::jobworkerp::data::RunnerData,
    /// Worker name - None for Runner-based jobs (temporary worker), Some for Worker-based jobs
    pub worker_name: Option<String>,
    pub runner_spec: Option<Box<dyn jobworkerp_runner::runner::RunnerSpec + Send + Sync>>,
    pub using: Option<String>,
    pub timeout_sec: u32,
}

/// Preparation result containing everything needed for streaming
struct StreamingPreparation {
    handle: StreamingJobHandle,
    position: String,
    task_context: TaskContext,
    output_adapter: Option<ProcessOutputAdapter>,
    /// Subscribed before the job was enqueued, so no item can be missed.
    stream: ResultItemStream,
    running_job_guard: RunningJobGuard,
}

struct ProcessOutputAdapter {
    return_type: workflow::ProcessReturnType,
    input: serde_json::Value,
}

fn apply_output_adapter(
    output: serde_json::Value,
    adapter: Option<ProcessOutputAdapter>,
) -> Result<serde_json::Value> {
    if let Some(adapter) = adapter {
        alias::adapt_process_return_output(
            alias::unwrap_collected_exit(output),
            adapter.return_type,
            &adapter.input,
        )
    } else {
        Ok(output)
    }
}

fn validate_child_stream_end(
    runner_name: &str,
    trailer: Option<&proto::jobworkerp::data::Trailer>,
) -> Result<()> {
    // Every runner terminates its stream with an End, so a missing End means
    // the stream was cut off rather than completed.
    let trailer = trailer
        .ok_or_else(|| anyhow::anyhow!("{runner_name} child stream ended without an End item"))?;
    proto::stream_error::ensure_end_success(trailer).context("child stream failed")
}

/// Streaming execution must collect a runner result to forward stream items, so
/// `await: false` (fire-and-forget) is incompatible with `useStreaming: true`.
/// Reject it uniformly across every run.* instance with one positioned error.
async fn reject_await_false_for_streaming(
    await_completion: bool,
    task_context: &TaskContext,
) -> Result<(), Box<workflow::Error>> {
    if await_completion {
        return Ok(());
    }
    let pos = task_context.position.read().await.as_error_instance();
    Err(workflow::errors::ErrorFactory::new().configuration(
        "run.await=false is not supported with streaming execution".to_string(),
        Some(pos),
        Some("useStreaming=true requires collecting a runner result".to_string()),
    ))
}

impl StreamTaskExecutorTrait<'_> for RunStreamTaskExecutor {
    fn execute_stream(
        &self,
        cx: Arc<opentelemetry::Context>,
        task_name: Arc<String>,
        task_context: TaskContext,
    ) -> impl futures::Stream<Item = Result<WorkflowStreamEvent, Box<workflow::Error>>> + Send {
        // Clone all required values
        let workflow_context = self.workflow_context.clone();
        let job_executor_wrapper = self.job_executor_wrapper.clone();
        let task = self.task.clone();
        let base_metadata = self.metadata.clone();
        let default_timeout = self.default_task_timeout;
        let named_timeouts = self.named_timeouts.clone();

        // Create channel for streaming events
        let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<
            Result<WorkflowStreamEvent, Box<workflow::Error>>,
        >();

        // Spawn a task that handles the entire execution
        // This avoids the stream! macro's blocking yield behavior
        let listener = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            // Run preparation phase
            // Set inside the spawned task: task-local values do not cross spawns.
            let prep_result = scope_log_secrets(
                &workflow_context,
                prepare_streaming_job(
                    &workflow_context,
                    &job_executor_wrapper,
                    &task,
                    &base_metadata,
                    default_timeout,
                    &named_timeouts,
                    &cx,
                    &task_name,
                    task_context,
                ),
            )
            .await;

            let prep = match prep_result {
                Ok(p) => p,
                Err(e) => {
                    let _ = event_tx.send(Err(e));
                    return;
                }
            };

            let job_id = prep.handle.job_id;
            let job_id_value = job_id.value;
            let position = prep.position.clone();
            let mut task_context = prep.task_context;
            let stream = prep.stream;

            // Emit StreamingJobStarted immediately
            let _ = event_tx.send(Ok(WorkflowStreamEvent::streaming_job_started(
                job_id,
                &prep.handle.runner_name,
                prep.handle.worker_name.clone(),
                &position,
            )));

            // Process stream and forward events
            let output = process_stream(
                stream,
                job_id_value,
                &prep.handle,
                &job_executor_wrapper,
                &event_tx,
                prep.running_job_guard,
                job_timeout(prep.handle.timeout_sec),
            )
            .await;

            // Set output on task context
            match output {
                Ok(o) => {
                    let output = match apply_output_adapter(o, prep.output_adapter) {
                        Ok(output) => output,
                        Err(e) => {
                            tracing::error!(error = ?e, job_id = %job_id_value, "Failed to adapt streaming run alias process output");
                            let _ = event_tx.send(Err(workflow::errors::ErrorFactory::new()
                                .runtime(
                                    "Failed to adapt run alias process output".to_string(),
                                    Some(position.clone()),
                                    Some(e.to_string()),
                                )));
                            return;
                        }
                    };
                    task_context.set_raw_output(output);
                }
                Err(e) => {
                    tracing::error!(error = ?e, job_id = %job_id_value, "Failed to process stream");
                    let _ = event_tx.send(Err(child_job::to_workflow_error(
                        e,
                        StandardErrorType::Runtime,
                        "Failed to process streaming result",
                        Some(position.clone()),
                    )));
                    return;
                }
            }

            // Position cleanup
            task_context.remove_position().await; // "worker"/"runner"/"function"
            task_context.remove_position().await; // "run"

            // Emit StreamingJobCompleted
            let _ = event_tx.send(Ok(WorkflowStreamEvent::streaming_job_completed(
                job_id,
                None, // job_result_id
                &position,
                task_context,
            )));

            // Channel is dropped when this task ends, signaling end of stream
        }));

        // Return stream from channel receiver. The closure owns the listener
        // so dropping the stream aborts it: that only stops listening, the
        // child job stays registered for an explicit cancellation. Without
        // the capture the listener would be aborted right here.
        futures::StreamExt::map(
            tokio_stream::wrappers::UnboundedReceiverStream::new(event_rx),
            move |event| {
                let _owned_listener = &listener;
                event
            },
        )
    }
}

/// Prepare streaming job: evaluate expressions, start job, return handle
#[allow(clippy::too_many_arguments)]
async fn prepare_streaming_job(
    workflow_context: &Arc<RwLock<WorkflowContext>>,
    job_executor_wrapper: &Arc<JobExecutorWrapper>,
    task: &workflow::RunTask,
    base_metadata: &Arc<HashMap<String, String>>,
    default_timeout: Option<Duration>,
    named_timeouts: &NamedTimeouts,
    cx: &Arc<opentelemetry::Context>,
    task_name: &Arc<String>,
    task_context: TaskContext,
) -> Result<StreamingPreparation, Box<workflow::Error>> {
    let workflow::RunTask {
        metadata: task_metadata,
        timeout,
        run,
        ..
    } = task;

    // === 1. Timeout setting ===
    let timeout_sec =
        resolve_run_task_timeout_sec(timeout.as_ref(), named_timeouts, default_timeout)?;

    // === 2. Metadata merge ===
    let mut metadata = (**base_metadata).clone();
    for (k, v) in task_metadata {
        if !metadata.contains_key(k)
            && let Some(v) = v.as_str()
        {
            metadata.insert(k.clone(), v.to_string());
        }
    }
    RunStreamTaskExecutor::inject_metadata_from_context(&mut metadata, cx);
    let metadata = Arc::new(metadata);

    // === 3. Position setup ===
    task_context.add_position_name("run".to_string()).await;

    // === 4. Expression evaluation ===
    let expression = match RunStreamTaskExecutor::expression(
        &*workflow_context.read().await,
        Arc::new(task_context.clone()),
    )
    .await
    {
        Ok(e) => e,
        Err(mut e) => {
            let pos = task_context.position.read().await;
            e.position(&pos);
            return Err(e);
        }
    };

    let child_job_scope =
        match ensure_child_job_can_start(workflow_context, task_context.child_job_scope.as_ref())
            .await
        {
            Ok(scope) => scope,
            Err(e) => return Err(child_job_gate_error(e, &task_context).await),
        };

    // === 5. Start job based on configuration ===
    let ((handle, stream), output_adapter) = match run {
        // Worker configuration
        workflow::RunTaskConfiguration::Worker(workflow::RunWorker {
            await_,
            worker:
                RunJobWorker {
                    arguments,
                    name: worker_name,
                    using,
                },
        }) => {
            task_context.add_position_name("worker".to_string()).await;
            reject_await_false_for_streaming(*await_, &task_context).await?;

            let args = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                arguments.clone(),
                &expression,
            ) {
                Ok(args) => args,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("arguments".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            // Capture position before await to avoid blocking_read() in async context
            let pos_for_err = task_context.position.read().await.as_error_instance();
            (
                start_worker_streaming_job_static(
                    job_executor_wrapper,
                    metadata.clone(),
                    worker_name,
                    args,
                    timeout_sec,
                    using.clone(),
                )
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, position = %pos_for_err, "Failed to start streaming job by jobworkerp (function)");
                    child_job::to_workflow_error(e, StandardErrorType::Runtime, "Failed to start streaming job by jobworkerp", Some(pos_for_err))
                })?,
                None,
            )
        }

        // Function(WorkerFunction) configuration
        workflow::RunTaskConfiguration::Function(workflow::RunFunction {
            await_,
            function:
                workflow::RunJobFunction::WorkerFunction {
                    arguments,
                    using,
                    worker_name,
                },
        }) => {
            task_context.add_position_name("function".to_string()).await;
            reject_await_false_for_streaming(*await_, &task_context).await?;

            let args = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                arguments.clone(),
                &expression,
            ) {
                Ok(args) => args,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("arguments".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            // Capture position before await to avoid blocking_read() in async context
            let pos_for_err = task_context.position.read().await.as_error_instance();
            (
                start_worker_streaming_job_static(
                    job_executor_wrapper,
                    metadata.clone(),
                    worker_name,
                    args,
                    timeout_sec,
                    using.clone(),
                )
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, position = %pos_for_err, "Failed to start streaming job by jobworkerp (worker function)");
                    child_job::to_workflow_error(e, StandardErrorType::Runtime, "Failed to start streaming job by jobworkerp", Some(pos_for_err))
                })?,
                None,
            )
        }

        // Runner configuration
        workflow::RunTaskConfiguration::Runner(workflow::RunRunner {
            await_,
            runner:
                RunJobRunner {
                    arguments,
                    name: runner_name,
                    options,
                    settings,
                    using,
                },
        }) => {
            task_context.add_position_name("runner".to_string()).await;
            reject_await_false_for_streaming(*await_, &task_context).await?;

            let args = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                arguments.clone(),
                &expression,
            ) {
                Ok(args) => args,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("arguments".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            let transformed_settings = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                settings.clone(),
                &expression,
            ) {
                Ok(s) => s,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("settings".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            let evaluated_options =
                child_job::evaluate_worker_options(options, &task_context, &expression).await?;
            // Capture position before await to avoid blocking_read() in async context
            let pos_for_err = task_context.position.read().await.as_error_instance();
            (
                start_runner_streaming_job_static(
                    job_executor_wrapper,
                    metadata.clone(),
                    timeout_sec,
                    runner_name,
                    Some(transformed_settings),
                    evaluated_options,
                    args,
                    task_name,
                    using.clone(),
                )
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, position = %pos_for_err, "Failed to start streaming runner job by jobworkerp");
                    child_job::to_workflow_error(e, StandardErrorType::Runtime, "Failed to start streaming runner job by jobworkerp", Some(pos_for_err))
                })?,
                None,
            )
        }

        // Function(RunnerFunction) configuration
        workflow::RunTaskConfiguration::Function(workflow::RunFunction {
            await_,
            function:
                workflow::RunJobFunction::RunnerFunction {
                    arguments,
                    options,
                    runner_name,
                    settings,
                    using,
                },
        }) => {
            task_context.add_position_name("function".to_string()).await;
            reject_await_false_for_streaming(*await_, &task_context).await?;

            let args = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                arguments.clone(),
                &expression,
            ) {
                Ok(args) => args,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("arguments".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            let transformed_settings = match RunStreamTaskExecutor::transform_map(
                task_context.input.clone(),
                settings.clone(),
                &expression,
            ) {
                Ok(s) => s,
                Err(mut e) => {
                    task_context
                        .position
                        .write()
                        .await
                        .push("settings".to_string());
                    e.position(&*task_context.position.read().await);
                    return Err(e);
                }
            };

            let evaluated_options =
                child_job::evaluate_worker_options(options, &task_context, &expression).await?;
            // Capture position before await to avoid blocking_read() in async context
            let pos_for_err = task_context.position.read().await.as_error_instance();
            (
                start_runner_streaming_job_static(
                    job_executor_wrapper,
                    metadata.clone(),
                    timeout_sec,
                    runner_name,
                    Some(transformed_settings),
                    evaluated_options,
                    args,
                    task_name,
                    using.clone(),
                )
                .await
                .map_err(|e| {
                    tracing::error!(error = ?e, position = %pos_for_err, "Failed to start streaming runner function job by jobworkerp");
                    child_job::to_workflow_error(e, StandardErrorType::Runtime, "Failed to start streaming runner job by jobworkerp", Some(pos_for_err))
                })?,
                None,
            )
        }

        // Open Workflow-style/jobworkerp extension aliases backed by
        // existing jobworkerp runners.
        workflow::RunTaskConfiguration::Shell(_)
        | workflow::RunTaskConfiguration::Container(_)
        | workflow::RunTaskConfiguration::Workflow(_) => {
            let normalized =
                alias::resolve_run_alias::<RunStreamTaskExecutor>(run, &task_context, &expression)
                    .await?
                    .for_streaming();
            reject_await_false_for_streaming(normalized.await_completion, &task_context).await?;
            let output_adapter = if normalized.produces_process_result() {
                Some(ProcessOutputAdapter {
                    return_type: normalized.return_type,
                    input: task_context.input.as_ref().clone(),
                })
            } else {
                None
            };

            let pos_for_err = task_context.position.read().await.as_error_instance();
            let started = start_runner_streaming_job_static(
                job_executor_wrapper,
                metadata.clone(),
                timeout_sec,
                normalized.runner_name,
                normalized.settings,
                None,
                normalized.arguments,
                task_name,
                normalized.using,
            )
            .await
            .map_err(|e| {
                tracing::error!(error = ?e, position = %pos_for_err, "Failed to start streaming run alias by jobworkerp");
                child_job::to_workflow_error(e, StandardErrorType::Runtime, "Failed to start streaming run alias by jobworkerp", Some(pos_for_err))
            })?;
            (started, output_adapter)
        }

        // run.script has no streaming output (the PYTHON_COMMAND runner does not
        // implement run_stream), so it cannot run under useStreaming: true.
        // run.script still works inside a streaming workflow when the task itself
        // sets useStreaming: false (the default), which routes it to the
        // non-streaming executor.
        workflow::RunTaskConfiguration::Script(_) => {
            let pos = task_context.position.read().await.as_error_instance();
            return Err(workflow::errors::ErrorFactory::new().configuration(
                "run.script does not support useStreaming: true".to_string(),
                Some(pos),
                Some("Set useStreaming: false (the default) on the script task.".to_string()),
            ));
        }
    };

    let running_job_guard = match register_started_child_job(
        workflow_context,
        job_executor_wrapper,
        &child_job_scope,
        handle.job_id,
    )
    .await
    {
        Ok(guard) => guard,
        Err(e) => return Err(child_job_gate_error(e, &task_context).await),
    };

    let position = task_context.position.read().await.as_json_pointer();

    Ok(StreamingPreparation {
        handle,
        position,
        task_context,
        output_adapter,
        stream,
        running_job_guard,
    })
}

async fn child_job_gate_error(
    e: anyhow::Error,
    task_context: &TaskContext,
) -> Box<workflow::Error> {
    child_job::to_workflow_error(
        e.context(ChildJobStage::Enqueue),
        StandardErrorType::Runtime,
        "Failed to start streaming child job",
        Some(task_context.position.read().await.as_error_instance()),
    )
}

/// Process stream: forward events to channel and collect output.
///
/// `item_timeout` bounds the wait for each stream item; `None` waits forever.
async fn process_stream(
    mut stream: ResultItemStream,
    job_id: i64,
    handle: &StreamingJobHandle,
    job_executor_wrapper: &Arc<JobExecutorWrapper>,
    event_tx: &tokio::sync::mpsc::UnboundedSender<
        Result<WorkflowStreamEvent, Box<workflow::Error>>,
    >,
    running_job_guard: RunningJobGuard,
    item_timeout: Option<Duration>,
) -> Result<serde_json::Value> {
    use app::app::job::execute::UseJobExecutor;
    use futures::StreamExt;
    use proto::jobworkerp::data::result_output_item::Item;

    let mut final_collected_bytes: Option<Vec<u8>> = None;
    let mut all_data_chunks: Vec<Vec<u8>> = Vec::new();
    let mut end_trailer = None;

    // `Some(waited)` when the stream went idle for longer than `item_timeout`.
    let idle_timeout = loop {
        let next = match item_timeout {
            Some(item_timeout) => tokio::time::timeout(item_timeout, stream.next())
                .await
                .map_err(|_| item_timeout),
            None => Ok(stream.next().await),
        };
        match next {
            Ok(Some(item)) => {
                match item.item {
                    Some(Item::Data(data)) => {
                        // Forward to UI for real-time display
                        tracing::trace!(
                            "process_stream: received Data chunk for job {}, size={}",
                            job_id,
                            data.len()
                        );
                        let _ = event_tx.send(Ok(WorkflowStreamEvent::streaming_data(
                            JobId { value: job_id },
                            data.clone(),
                        )));
                        // Collect all chunks for later aggregation
                        all_data_chunks.push(data);
                    }
                    Some(Item::End(trailer)) => {
                        tracing::debug!("Stream ended for job {}", job_id);
                        end_trailer = Some(trailer);
                        break None;
                    }
                    Some(Item::FinalCollected(data)) => {
                        // Use FinalCollected as the authoritative task output
                        final_collected_bytes = Some(data);
                    }
                    None => {}
                }
            }
            Ok(None) => {
                // Stream ended without End message
                tracing::debug!("Stream closed without End message for job {}", job_id);
                break None;
            }
            Err(waited) => {
                tracing::warn!(
                    "Timeout waiting for stream item for job {} ({:?}), ending stream processing",
                    job_id,
                    waited
                );
                break Some(waited);
            }
        }
    };

    // Only a finished stream proves the job ended; after an idle timeout the
    // job may still be running, so leave it registered for cancellation.
    if let Some(waited) = idle_timeout {
        return Err(JobWorkerError::TimeoutError(format!(
            "no stream item from job {job_id} within {waited:?}"
        )))
        .context(ChildJobStage::Wait);
    }
    running_job_guard.mark_completed();

    validate_child_stream_end(&handle.runner_data.name, end_trailer.as_ref())?;

    // Prefer FinalCollected (properly aggregated by runner)
    // Otherwise, use runner_spec.collect_stream to properly aggregate Data chunks
    let output_bytes = if let Some(bytes) = final_collected_bytes {
        tracing::debug!("Using FinalCollected for job {}", job_id);
        bytes
    } else if !all_data_chunks.is_empty() {
        // No FinalCollected - use runner_spec to aggregate chunks
        if let Some(runner_spec) = handle.runner_spec.as_ref() {
            tracing::debug!(
                "Using runner_spec.collect_stream for job {} ({} chunks)",
                job_id,
                all_data_chunks.len()
            );
            // Create a stream from collected chunks
            let chunk_stream = futures::stream::iter(all_data_chunks.into_iter().map(|data| {
                proto::jobworkerp::data::ResultOutputItem {
                    item: Some(Item::Data(data)),
                }
            }))
            .chain(futures::stream::once(async {
                proto::jobworkerp::data::ResultOutputItem {
                    item: Some(Item::End(proto::jobworkerp::data::Trailer::default())),
                }
            }));
            // An empty output here would silently drop everything the child streamed.
            let (bytes, _metadata) = runner_spec
                .collect_stream(Box::pin(chunk_stream), handle.using.as_deref())
                .await
                .with_context(|| format!("failed to collect the stream of job {job_id}"))
                .context(ChildJobStage::Decode)?;
            bytes
        } else {
            // No runner_spec available - concatenate all chunks as fallback
            // This may not produce semantically correct output for all runner types,
            // but preserves all data rather than losing chunks
            tracing::warn!(
                "No runner_spec available for job {}, concatenating {} chunks as fallback",
                job_id,
                all_data_chunks.len()
            );
            all_data_chunks.concat()
        }
    } else {
        tracing::warn!(
            "No FinalCollected or Data received for job {}, using empty output",
            job_id
        );
        Vec::new()
    };

    tracing::debug!(
        "Stream collected for job {}: {} bytes",
        job_id,
        output_bytes.len()
    );

    // Transform collected bytes to JSON output
    job_executor_wrapper
        .transform_raw_output(
            &handle.runner_id,
            &handle.runner_data,
            output_bytes.as_slice(),
            handle.using.as_deref(),
        )
        .await
}

/// Enqueues a streaming child job under a reserved id, subscribed to its
/// result stream beforehand.
///
/// Redis pub/sub drops messages without a subscriber, so subscribing after the
/// enqueue loses the whole stream of a job that finishes first.
async fn enqueue_subscribed_streaming_job(
    job_executor_wrapper: &JobExecutorWrapper,
    metadata: Arc<HashMap<String, String>>,
    worker: WorkerForEnqueue,
    job_args: Vec<u8>,
    timeout_sec: u32,
    using: Option<String>,
) -> Result<(JobId, ResultItemStream)> {
    use app::app::job::UseJobApp;
    use app::app::job::execute::UseJobExecutor;
    use app::app::job_result::UseJobResultApp;

    let job_id = job_executor_wrapper
        .job_app()
        .generate_job_id()
        .context(ChildJobStage::Enqueue)?;
    // Must precede the enqueue: no worker may see the job before this exists.
    // On an enqueue failure, returning drops (and so closes) the subscription.
    let stream = job_executor_wrapper
        .job_result_app()
        .subscribe_new_job_stream(
            &job_id,
            job_timeout(timeout_sec).map(|d| d.as_millis() as u64),
        )
        .await
        .context(ChildJobStage::Wait)?;
    // StreamingType::Internal makes the runner stream internally and send the
    // aggregated result as FinalCollected; the app layer returns without
    // waiting on Hybrid, so the result stream is the only source of the output.
    job_executor_wrapper
        .enqueue_with_worker_or_temp(
            metadata,
            worker,
            job_args,
            None, // uniq_key
            timeout_sec,
            Some(job_id),
            StreamingType::Internal,
            using,
            None, // streaming always collects a result, so no NoResult override
        )
        .await
        .context(ChildJobStage::Enqueue)?;
    Ok((job_id, stream))
}

/// Start a worker streaming job, returning its handle and result stream.
async fn start_worker_streaming_job_static(
    job_executor_wrapper: &Arc<JobExecutorWrapper>,
    metadata: Arc<HashMap<String, String>>,
    worker_name: &str,
    args: serde_json::Value,
    timeout_sec: u32,
    using: Option<String>,
) -> Result<(StreamingJobHandle, ResultItemStream)> {
    use app::app::job::execute::{UseJobExecutor, UseRunnerSpecFactory};

    let (wid, worker_data, rid, rdata, job_args) = job_executor_wrapper
        .resolve_worker_and_transform_args(worker_name, &args, using.as_deref())
        .await
        .context(ChildJobStage::Prepare)?;

    // For streaming jobs, use the existing worker (with worker_id) to preserve pooling.
    // This is critical for heavy resources like local LLMs where use_static=true enables
    // runner instance reuse without re-initialization.
    let (job_id, stream) = enqueue_subscribed_streaming_job(
        job_executor_wrapper,
        metadata,
        WorkerForEnqueue::existing(wid, worker_data),
        job_args,
        timeout_sec,
        using.clone(),
    )
    .await?;

    // Get RunnerSpec for stream collection
    let runner_spec = job_executor_wrapper
        .runner_spec_factory()
        .create_runner_spec_by_name(&rdata.name, false)
        .await;

    let handle = StreamingJobHandle {
        job_id,
        runner_id: rid,
        runner_name: rdata.name.clone(),
        runner_data: rdata,
        worker_name: Some(worker_name.to_string()), // Worker-based job has real worker
        runner_spec,
        using,
        timeout_sec,
    };
    Ok((handle, stream))
}

/// Start a runner streaming job on a temporary worker, returning its handle
/// and result stream.
#[allow(clippy::too_many_arguments)]
async fn start_runner_streaming_job_static(
    job_executor_wrapper: &Arc<JobExecutorWrapper>,
    metadata: Arc<HashMap<String, String>>,
    timeout_sec: u32,
    runner_name: &str,
    settings: Option<serde_json::Value>,
    options: Option<workflow::WorkerOptions>,
    args: serde_json::Value,
    task_name: &str,
    using: Option<String>,
) -> Result<(StreamingJobHandle, ResultItemStream)> {
    use app::app::job::execute::{UseJobExecutor, UseRunnerSpecFactory};

    use infra::infra::runner::rows::RunnerWithSchema;

    let runner = child_job::find_runner(job_executor_wrapper, runner_name).await?;

    let (rid, rdata) = match &runner {
        RunnerWithSchema {
            id: Some(rid),
            data: Some(rdata),
            ..
        } => (*rid, rdata.clone()),
        _ => {
            return Err(anyhow::anyhow!(
                "Runner '{}' has no id or data",
                runner_name
            ));
        }
    };

    // Setup runner settings
    let runner_settings = job_executor_wrapper
        .setup_runner_and_settings(&runner, settings)
        .await
        .context(ChildJobStage::Settings)?;

    // Create temporary worker for streaming
    // Use NoResult response_type to avoid waiting for job completion
    let worker_name = format!("{}_streaming_{}", task_name, runner_name);
    let mut worker_data = child_job::function_options_to_worker_data(options, &worker_name)
        .unwrap_or(WorkerData {
            name: worker_name.clone(),
            description: String::new(),
            runner_id: None,
            runner_settings: vec![],
            periodic_interval: 0,
            channel: None,
            queue_type: QueueType::Normal as i32,
            response_type: ResponseType::NoResult as i32,
            store_success: true,
            store_failure: true,
            use_static: false,
            retry_policy: None,
            broadcast_results: true,
        });
    worker_data.runner_id = Some(rid);
    worker_data.runner_settings = runner_settings;
    // Override response_type and store settings for streaming
    worker_data.response_type = ResponseType::NoResult as i32;
    worker_data.store_success = true;
    worker_data.store_failure = true;
    worker_data.broadcast_results = true;

    let job_args = job_executor_wrapper
        .transform_job_args(&rid, &rdata, &args, using.as_deref())
        .await
        .context(ChildJobStage::Prepare)?;
    let worker = job_executor_wrapper
        .worker_for_enqueue(worker_data)
        .await
        .context(ChildJobStage::Enqueue)?;
    let (job_id, stream) = enqueue_subscribed_streaming_job(
        job_executor_wrapper,
        metadata,
        worker,
        job_args,
        timeout_sec,
        using.clone(),
    )
    .await?;

    // Get RunnerSpec for stream collection
    let runner_spec = job_executor_wrapper
        .runner_spec_factory()
        .create_runner_spec_by_name(&rdata.name, false)
        .await;

    let handle = StreamingJobHandle {
        job_id,
        runner_id: rid,
        runner_name: rdata.name.clone(),
        runner_data: rdata,
        worker_name: None, // Runner-based job uses temporary worker
        runner_spec,
        using,
        timeout_sec,
    };
    Ok((handle, stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_idle_timeout_is_a_timeout_error() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(
                app::module::test::create_rdb_chan_test_app(false, false)
                    .await
                    .unwrap(),
            );
            let job_executor_wrapper = Arc::new(JobExecutorWrapper::new(app_module));
            let handle = StreamingJobHandle {
                job_id: JobId { value: 1 },
                runner_id: RunnerId { value: 1 },
                runner_name: "COMMAND".to_string(),
                runner_data: proto::jobworkerp::data::RunnerData {
                    name: "COMMAND".to_string(),
                    ..Default::default()
                },
                worker_name: None,
                runner_spec: None,
                using: None,
                timeout_sec: 1,
            };
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let guard =
                crate::workflow::execute::context::ChildJobScope::new_root().guard(handle.job_id);
            // A stream that never yields stands for a child that stopped sending.
            let silent = futures::StreamExt::boxed(futures::stream::pending());

            let error = process_stream(
                silent,
                1,
                &handle,
                &job_executor_wrapper,
                &event_tx,
                guard,
                Some(Duration::from_millis(50)),
            )
            .await
            .unwrap_err();
            assert!(format!("{error:#}").contains("within 50ms"), "{error:#}");
            let error =
                child_job::to_workflow_error(error, StandardErrorType::Runtime, "failed", None);
            assert_eq!(error.type_.0, StandardErrorType::Timeout.uri(), "{error:?}");
        });
    }

    #[test]
    fn collect_stream_failure_is_a_task_error_not_an_empty_output() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(
                app::module::test::create_rdb_chan_test_app(false, false)
                    .await
                    .unwrap(),
            );
            let job_executor_wrapper = Arc::new(JobExecutorWrapper::new(app_module));
            let handle = StreamingJobHandle {
                job_id: JobId { value: 2 },
                runner_id: RunnerId { value: 1 },
                runner_name: "SANDBOX".to_string(),
                runner_data: proto::jobworkerp::data::RunnerData {
                    name: "SANDBOX".to_string(),
                    ..Default::default()
                },
                worker_name: None,
                runner_spec: Some(Box::new(
                    jobworkerp_runner::runner::sandbox::SandboxRunner::new(),
                )),
                using: None,
                timeout_sec: 5,
            };
            let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
            let guard =
                crate::workflow::execute::context::ChildJobScope::new_root().guard(handle.job_id);
            // A chunk the runner cannot decode makes its collect_stream fail.
            let stream = futures::StreamExt::boxed(futures::stream::iter([
                proto::jobworkerp::data::ResultOutputItem {
                    item: Some(proto::jobworkerp::data::result_output_item::Item::Data(
                        vec![0xff, 0xff, 0xff],
                    )),
                },
                proto::stream_error::normal_end_item(HashMap::new()),
            ]));

            let result = process_stream(
                stream,
                2,
                &handle,
                &job_executor_wrapper,
                &event_tx,
                guard,
                None,
            )
            .await;
            let error = result.expect_err("a failed collection must not become an empty output");
            assert!(
                format!("{error:#}").contains("collect"),
                "unexpected error: {error:#}"
            );
        });
    }

    #[test]
    fn output_adapter_applies_process_return_for_streaming_aliases() {
        let output = apply_output_adapter(
            json!({"exitCode": 0, "stdout": "streamed", "stderr": ""}),
            Some(ProcessOutputAdapter {
                return_type: workflow::ProcessReturnType::Stdout,
                input: json!({"original": true}),
            }),
        )
        .unwrap();

        assert_eq!(output, json!("streamed"));
    }

    #[test]
    fn output_adapter_keeps_raw_output_when_not_alias_process() {
        let raw = json!({"exitCode": 0, "stdout": "streamed"});

        let output = apply_output_adapter(raw.clone(), None).unwrap();

        assert_eq!(output, raw);
    }

    #[test]
    fn sandbox_stream_with_normal_end_is_accepted() {
        let trailer = proto::jobworkerp::data::Trailer::default();

        assert!(validate_child_stream_end("SANDBOX", Some(&trailer)).is_ok());
    }

    #[test]
    fn sandbox_stream_error_end_is_a_failure() {
        let trailer = proto::stream_error::error_trailer(
            std::collections::HashMap::new(),
            proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
            "sandbox execution failed",
            "SANDBOX",
        );

        let error = validate_child_stream_end("SANDBOX", Some(&trailer)).unwrap_err();

        assert!(format!("{error:#}").contains("EXECUTION_FAILED"));
    }

    #[test]
    fn sandbox_stream_with_malformed_error_end_is_a_failure() {
        let trailer = proto::jobworkerp::data::Trailer {
            metadata: std::collections::HashMap::from([(
                proto::stream_error::STREAM_ERROR_METADATA_KEY.to_string(),
                "not-json".to_string(),
            )]),
            ..Default::default()
        };

        let error = validate_child_stream_end("SANDBOX", Some(&trailer)).unwrap_err();

        assert!(format!("{error:#}").contains("malformed"));
    }

    #[test]
    fn sandbox_stream_without_end_is_a_failure() {
        let error = validate_child_stream_end("SANDBOX", None).unwrap_err();

        assert!(error.to_string().contains("without an End"));
    }

    #[test]
    fn child_without_end_is_a_failure_for_every_runner() {
        let error = validate_child_stream_end("COMMAND", None).unwrap_err();
        assert!(error.to_string().contains("COMMAND"));
    }

    #[test]
    fn non_sandbox_child_end_is_inspected() {
        let normal = proto::stream_error::normal_trailer(std::collections::HashMap::new());
        assert!(validate_child_stream_end("COMMAND", Some(&normal)).is_ok());

        let failed = proto::stream_error::error_trailer(
            std::collections::HashMap::new(),
            proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
            "command failed",
            "COMMAND",
        );
        let error = validate_child_stream_end("COMMAND", Some(&failed)).unwrap_err();
        assert!(
            error
                .downcast_ref::<proto::stream_error::StreamFailedError>()
                .is_some()
        );

        let legacy = proto::jobworkerp::data::Trailer {
            metadata: std::collections::HashMap::from([(
                proto::stream_error::LEGACY_PLUGIN_STREAM_ERROR_KEY.to_string(),
                "plugin failed".to_string(),
            )]),
            ..Default::default()
        };
        assert!(validate_child_stream_end("MyPlugin", Some(&legacy)).is_err());
    }

    #[tokio::test]
    async fn await_true_is_allowed_under_streaming() {
        let task_context = TaskContext::new_empty();
        reject_await_false_for_streaming(true, &task_context)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn await_false_is_rejected_under_streaming() {
        let task_context = TaskContext::new_empty();
        let err = reject_await_false_for_streaming(false, &task_context)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("run.await=false is not supported with streaming execution")
        );
    }
}
