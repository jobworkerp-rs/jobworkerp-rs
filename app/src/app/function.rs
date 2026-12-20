use super::job::{JobApp, UseJobApp};
use super::runner::RunnerApp;
use super::worker::WorkerApp;
use super::{runner::UseRunnerApp, worker::UseWorkerApp};
use crate::app::job::execute::{UseJobExecutor, WorkerForEnqueue};
use crate::app::job_result::{UseJobResultApp, spawn_subscribed_listener, with_deadline};
use crate::app::runner::{RunnerDataWithDescriptor, UseRunnerParserWithCache, find_method_schema};
use anyhow::Result;
use async_stream::stream;
use async_trait::async_trait;
use core::fmt;
use helper::{FunctionCallHelper, McpNameConverter};
use infra::infra::runner::rows::RunnerWithSchema;
use infra::infra::{IdGeneratorWrapper, UseIdGenerator};
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::moka::{MokaCacheImpl, UseMokaCache};
use proto::ProtobufHelper;
use proto::jobworkerp::data::RunnerData;
use proto::jobworkerp::data::{RunnerType, StreamingType, WorkerId};
use proto::jobworkerp::function::data::{FunctionResult, FunctionSpecs, WorkerOptions};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use stream_result::ResultStreamMode;

pub mod converter;
pub mod function_set;
pub mod helper;
pub mod stream_result;

/// Result type from listen_result_by_job_id: (JobResult, Option<stream>).
pub type JobListenResult = Result<(
    proto::jobworkerp::data::JobResult,
    Option<futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>>,
)>;

/// Result of enqueuing a function for LLM tool execution (Phase A of 2-stage split).
/// When `is_streaming` is true, the job was enqueued with StreamingType::Internal
/// and `result` is None — caller must use `await_function_result()` to get the result.
/// When `is_streaming` is false, `result` contains the already-completed value.
pub struct EnqueuedFunction {
    pub job_id: proto::jobworkerp::data::JobId,
    pub runner_name: String,
    pub result: Option<serde_json::Value>,
    /// The untransformed job result, for protocol adapters that need runner
    /// metadata and binary output rather than the LLM-oriented JSON value.
    pub raw_result: Option<proto::jobworkerp::data::JobResult>,
    pub is_streaming: bool,
    /// Owns the prepared result listener and stream until the caller consumes them.
    pub result_handle: Option<crate::app::job_result::ResultListenerHandle>,
    /// Method name for multi-method runners (e.g. "streaming" from "jwp-list-workers___streaming").
    /// Used to decode job results with the correct proto schema.
    pub using: Option<String>,
}

/// A worker called by name, resolved once together with its runner: the argument
/// wrapping and the enqueue must see the same worker, so it is not looked up again.
pub struct ResolvedWorkerCall {
    pub worker_id: WorkerId,
    pub worker_data: proto::jobworkerp::data::WorkerData,
    pub runner_id: proto::jobworkerp::data::RunnerId,
    pub runner_data: RunnerData,
    /// The method from the `<worker>___<method>` form of the name.
    pub using: Option<String>,
}

impl ResolvedWorkerCall {
    fn into_enqueue_target(self) -> WorkerForEnqueue {
        WorkerForEnqueue::existing(self.worker_id, self.worker_data)
    }
}

impl std::fmt::Debug for EnqueuedFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EnqueuedFunction")
            .field("job_id", &self.job_id)
            .field("runner_name", &self.runner_name)
            .field("result", &self.result)
            .field("raw_result", &self.raw_result.as_ref().map(|_| "..."))
            .field("is_streaming", &self.is_streaming)
            .field("result_handle", &self.result_handle.as_ref().map(|_| "..."))
            .field("using", &self.using)
            .finish()
    }
}

#[async_trait]
pub trait FunctionApp:
    UseWorkerApp
    + UseRunnerApp
    + UseIdGenerator
    + UseMokaCache<Arc<String>, Vec<FunctionSpecs>>
    + converter::FunctionSpecConverter
    + FunctionCallHelper
    + infra::workflow::UseWorkflowLoader
    + fmt::Debug
    + Send
    + Sync
    + 'static
{
    async fn find_functions(
        &self,
        exclude_runner: bool,
        exclude_worker: bool,
    ) -> Result<Vec<FunctionSpecs>> {
        self.find_functions_all(exclude_runner, exclude_worker, false)
            .await
    }

    async fn find_functions_all(
        &self,
        exclude_runner: bool,
        exclude_worker: bool,
        include_full: bool, // Include full function specs with schema (large data)
    ) -> Result<Vec<FunctionSpecs>> {
        let mut functions = Vec::new();

        if !exclude_runner {
            let runners = self
                .runner_app()
                .find_runner_list(include_full, None, None)
                .await?;
            for runner in runners {
                if let Some(specs) = Self::callable_runner_specs(runner) {
                    functions.push(specs);
                }
            }
        }

        if !exclude_worker {
            let workers = self
                .worker_app()
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            for worker in workers {
                if let Some(wid) = worker.id
                    && let Some(data) = worker.data
                    && let Some(runner_id) = data.runner_id
                    && let Some(runner) = self.runner_app().find_runner(&runner_id).await?
                    && runner.id == Some(runner_id)
                {
                    // warn only
                    match Self::callable_worker_specs(wid, data, runner, None) {
                        Ok(Some(specs)) => {
                            functions.push(specs);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::warn!("Failed to convert worker to function specs: {:?}", e);
                        }
                    }
                }
            }
        }

        Ok(functions)
    }
    /// Runs a runner as a function. `mode` selects whether the stream yields
    /// every chunk or only the collected result (for callers that return one result).
    #[allow(clippy::too_many_arguments)]
    fn handle_runner_for_front<'a>(
        &'a self,
        metadata: Arc<HashMap<String, String>>,
        name: &'a str,
        runner_settings: Option<serde_json::Value>,
        worker_options: Option<WorkerOptions>,
        arg_json: serde_json::Value,
        uniq_key: Option<String>,
        timeout_sec: u32,
        streaming: bool,
        mode: ResultStreamMode,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<FunctionResult>> + Send + 'a>> {
        let future = async move {
            tracing::debug!(
                "handle_runner_for_front: runner_name: {:?}, uniq_key: {:?}, streaming: {}",
                name,
                uniq_key,
                streaming
            );
            let (runner_name, tool_name_opt) =
                if let Some((server_name, tool_name)) = Self::divide_names(name) {
                    (server_name, Some(tool_name))
                } else {
                    (name.to_string(), None)
                };
            let runner = self
                .runner_app()
                .find_runner_by_name(&runner_name)
                .await?
                .ok_or(JobWorkerError::NotFound(format!(
                    "Runner with name '{runner_name}' not found"
                )))?;
            // XXX serialize worker options to JSON... (transform function for WorkerOptions)
            let worker_params = worker_options
                .map(serde_json::to_value)
                .unwrap_or_else(|| Ok(serde_json::json!({})))?;
            let worker_data = self
                .create_worker_data(&runner, runner_settings, Some(worker_params))
                .await?;
            if let RunnerWithSchema {
                id: Some(_id),
                data: Some(runner_data),
                ..
            } = &runner
            {
                if mode == ResultStreamMode::Collected {
                    ensure_callable_as_function(runner_data, tool_name_opt.as_deref())?;
                }
                let streaming_type = if streaming {
                    StreamingType::Response
                } else {
                    StreamingType::None
                };
                match self
                    .setup_worker_and_enqueue_with_json_full_output(
                        metadata,
                        runner_data.name.as_str(),
                        worker_data,
                        arg_json,
                        uniq_key,
                        timeout_sec,
                        streaming_type,
                        tool_name_opt.clone(),
                    )
                    .await
                {
                    Ok((jid, jres, stream_opt)) => {
                        let job_id = jid.value.to_string();
                        let started_at = chrono::Utc::now().timestamp_millis();

                        let runner_name = Some(runner_data.name.clone());

                        Ok(self.process_job_result_to_stream(
                            job_id,
                            started_at,
                            jres,
                            stream_opt,
                            runner_name,
                            tool_name_opt,
                            mode,
                        ))
                    }
                    Err(e) => {
                        tracing::error!("Error setting up worker and enqueueing job: {:?}", e);
                        Err(e)
                    }
                }
            } else {
                tracing::error!("Runner not found");
                Err(JobWorkerError::NotFound("Runner not found".to_string()).into())
            }
        };
        stream_or_error(future)
    }

    // for LLM_CHAT, mcp proxy; `mode` as in `handle_runner_for_front`
    #[allow(clippy::too_many_arguments)]
    fn handle_worker_call_for_front<'a>(
        &'a self,
        meta: Arc<HashMap<String, String>>,
        name: &'a str,
        arguments: serde_json::Value,
        unique_key: Option<String>,
        job_timeout_sec: u32,
        streaming: bool, // TODO if true, use streaming job
        mode: ResultStreamMode,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<FunctionResult>> + Send + 'a>> {
        let future = async move {
            tracing::info!("runner not found, run as worker: {:?}", &name);
            let call = self.resolve_worker_call(name).await?;
            if mode == ResultStreamMode::Collected {
                ensure_callable_as_function(&call.runner_data, call.using.as_deref())?;
            }
            let runner_name = Some(call.runner_data.name.clone());
            let using = call.using.clone();
            let streaming_type = if streaming {
                StreamingType::Response
            } else {
                StreamingType::None
            };
            let (jid, jres, stream_opt) = self
                .enqueue_worker_call(
                    meta,
                    call,
                    arguments,
                    unique_key,
                    job_timeout_sec,
                    streaming_type,
                )
                .await?;
            Ok(self.process_job_result_to_stream(
                jid.value.to_string(),
                chrono::Utc::now().timestamp_millis(),
                jres,
                stream_opt,
                runner_name,
                using,
                mode,
            ))
        };
        stream_or_error(future)
    }

    // Common method to process job execution results into FunctionResult stream.
    // In `ResultStreamMode::Collected` only the terminal item is yielded, and it
    // carries the whole stream collected into one result.
    #[allow(clippy::too_many_arguments)]
    fn process_job_result_to_stream<'a>(
        &'a self,
        job_id: String,
        started_at: i64,
        jres: Option<proto::jobworkerp::data::JobResult>,
        stream_opt: Option<
            futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>,
        >,
        runner_name: Option<String>,
        using: Option<String>, // Method name for multi-method runners (MCP/Plugin)
        mode: ResultStreamMode,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<FunctionResult>> + Send + 'a>> {
        use futures::StreamExt;
        use proto::jobworkerp::data::{ResultOutputItem, ResultStatus, result_output_item::Item};
        use proto::jobworkerp::function::data::FunctionExecutionInfo;

        let collected = mode == ResultStreamMode::Collected;
        let last_info = move |job_id: &str, metadata| {
            let completed_at = chrono::Utc::now().timestamp_millis();
            FunctionExecutionInfo {
                job_id: job_id.to_string(),
                started_at,
                completed_at: Some(completed_at),
                execution_time_ms: Some(completed_at - started_at),
                metadata,
            }
        };

        Box::pin(stream! {
                // Handle streaming case
            if let Some(mut result_stream) = stream_opt {
                let mut accumulator = stream_result::ResultStreamAccumulator::default();
                while let Some(item) = result_stream.next().await {
                    match item.item {
                        Some(Item::Data(data)) => {
                            if collected {
                                accumulator.push(ResultOutputItem { item: Some(Item::Data(data)) })?;
                                continue;
                            }
                            let rname = require_runner_name(runner_name.as_deref())?;
                            let decoded_output = self
                                .decode_job_result_output(None, Some(rname), &data, using.as_deref())
                                .await?;

                            // Yield intermediate result without metadata
                            yield Ok(FunctionResult {
                                output: decoded_output.to_string(),
                                status: Some(ResultStatus::Success as i32),
                                error_message: None,
                                error_code: None,
                                last_info: None,
                            });
                        }
                        Some(Item::End(trailer)) => {
                            // Yield final result with metadata; a failed End
                            // carries the failure into the terminal result.
                            let (status, error_message, error_code) =
                                match proto::stream_error::inspect_end(&trailer) {
                                    proto::stream_error::StreamErrorOutcome::Success => {
                                        (ResultStatus::Success, None, None)
                                    }
                                    proto::stream_error::StreamErrorOutcome::Failed(error) => (
                                        proto::stream_error::result_status_for(error.code),
                                        Some(error.message),
                                        Some(
                                            proto::stream_error::code_to_json_str(error.code)
                                                .to_string(),
                                        ),
                                    ),
                                };
                            let output = if collected && status == ResultStatus::Success {
                                let rname = require_runner_name(runner_name.as_deref())?;
                                accumulator.push(ResultOutputItem { item: Some(Item::End(trailer.clone())) })?;
                                match accumulator
                                    .collect(self.runner_spec_factory(), rname, using.as_deref())
                                    .await?
                                {
                                    Some(bytes) => self
                                        .decode_job_result_output(None, Some(rname), &bytes, using.as_deref())
                                        .await?
                                        .to_string(),
                                    None => String::new(),
                                }
                            } else {
                                String::new()
                            };

                            yield Ok(FunctionResult {
                                output,
                                status: Some(status as i32),
                                error_message,
                                error_code,
                                last_info: Some(last_info(&job_id, trailer.metadata)),
                            });
                            break;
                        }
                        Some(Item::FinalCollected(data)) => {
                            // FinalCollected is the runner's own aggregate; it ends the stream.
                            let output = if collected {
                                let rname = require_runner_name(runner_name.as_deref())?;
                                self.decode_job_result_output(None, Some(rname), &data, using.as_deref())
                                    .await?
                                    .to_string()
                            } else {
                                String::new()
                            };

                            yield Ok(FunctionResult {
                                output,
                                status: Some(ResultStatus::Success as i32),
                                error_message: None,
                                error_code: None,
                                last_info: Some(last_info(&job_id, HashMap::new())),
                            });
                            break;
                        }
                        None => {
                            // Skip empty items
                        }
                    }
                }
            } else if let Some(job_result) = jres {
                // Handle non-streaming case with direct result
                let completed_at = chrono::Utc::now().timestamp_millis();

                if let Some(result_data) = job_result.data {
                    let status = result_data.status();
                    let raw_output = if let Some(output_data) = result_data.output {
                        output_data.items
                    } else {
                        Vec::new()
                    };

                    // Decode the output using runner information
                    let decoded_output = if let Some(ref rname) = runner_name {
                        match self.decode_job_result_output(None, Some(rname), &raw_output, using.as_deref()).await {
                            Ok(decoded) => decoded.to_string(),
                            Err(_) => String::from_utf8_lossy(&raw_output).to_string(),
                        }
                    } else {
                        String::from_utf8_lossy(&raw_output).to_string()
                    };

                    // error result
                    let (error_message, error_code) = if status != ResultStatus::Success {
                        (
                            Some("Job execution failed".to_string()),
                            Some("EXECUTION_ERROR".to_string()),
                        )
                    } else {
                        (None, None)
                    };

                    yield Ok(FunctionResult {
                        output: decoded_output,
                        status: Some(status as i32),
                        error_message,
                        error_code,
                        last_info: Some(FunctionExecutionInfo {
                            job_id,
                            started_at,
                            completed_at: Some(completed_at),
                            execution_time_ms: Some(completed_at - started_at),
                            metadata: HashMap::new(),
                        }),
                    });
                } else {
                    yield Err(JobWorkerError::RuntimeError("Job result data is empty".to_string()).into());
                }
            } else {
                yield Err(JobWorkerError::RuntimeError("No result or stream available".to_string()).into());
            }
        })
    }

    fn transform_function_arguments(
        &self,
        rt: RunnerType,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Option<serde_json::Map<String, serde_json::Value>> {
        transform_function_arguments_impl(rt, arguments)
    }
    /// Find a single function by runner ID
    async fn find_function_by_runner_id(
        &self,
        runner_id: &proto::jobworkerp::data::RunnerId,
    ) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        match self.runner_app().find_runner(runner_id).await? {
            Some(runner) => Ok(Self::callable_runner_specs(runner)),
            None => Ok(None),
        }
    }

    /// Find a single function by worker ID
    async fn find_function_by_worker_id(
        &self,
        worker_id: &proto::jobworkerp::data::WorkerId,
        using: Option<&str>,
    ) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        match self.worker_app().find(worker_id).await? {
            Some(proto::jobworkerp::data::Worker {
                id: Some(wid),
                data: Some(data),
            }) if data.runner_id.is_some() => {
                let runner_id = data.runner_id.unwrap();
                if let Some(runner) = self.runner_app().find_runner(&runner_id).await? {
                    Self::callable_worker_specs(wid, data, runner, using)
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// Find a single function by runner name
    async fn find_function_by_runner_name(&self, runner_name: &str) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        match self.runner_app().find_runner_by_name(runner_name).await? {
            Some(runner) => Ok(Self::callable_runner_specs(runner)),
            None => Ok(None),
        }
    }

    /// Find a single function by worker name
    async fn find_function_by_worker_name(&self, worker_name: &str) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        match self.worker_app().find_by_name(worker_name).await? {
            Some(proto::jobworkerp::data::Worker {
                id: Some(wid),
                data: Some(data),
            }) if data.runner_id.is_some() => {
                let runner_id = data.runner_id.unwrap();
                if let Some(runner) = self.runner_app().find_runner(&runner_id).await? {
                    Self::callable_worker_specs(wid, data, runner, None)
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// Find a single function by FunctionUsing
    ///
    /// When FunctionUsing contains using specified,
    /// returns FunctionSpecs for that specific using only.
    /// When using is None, returns the full Runner's FunctionSpecs.
    async fn find_function_by_using(
        &self,
        function_using: &proto::jobworkerp::function::data::FunctionUsing,
    ) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        use proto::jobworkerp::function::data::function_id;

        let function_id = match function_using.function_id.as_ref() {
            Some(id) => id,
            None => return Ok(None),
        };

        match &function_id.id {
            Some(function_id::Id::RunnerId(runner_id)) => {
                if let Some(using) = &function_using.using {
                    // Specific using requested - return single tool FunctionSpecs
                    self.find_function_by_runner_using(runner_id, using).await
                } else {
                    // No using - return full Runner FunctionSpecs
                    self.find_function_by_runner_id(runner_id).await
                }
            }
            Some(function_id::Id::WorkerId(worker_id)) => {
                // Pass using to find_function_by_worker_id
                if let Some(using) = &function_using.using {
                    self.find_function_by_worker_id(worker_id, Some(using.as_str()))
                        .await
                } else {
                    self.find_function_by_worker_id(worker_id, None).await
                }
            }
            None => {
                tracing::warn!("FunctionId has no id set. Returning None.");
                Ok(None)
            }
        }
    }

    /// Find a single function for a specific Runner using
    ///
    /// Returns FunctionSpecs with single tool schema for MCP/Plugin runners,
    /// None when the method is a client streaming method (not a function),
    /// or error if the runner doesn't support usings.
    async fn find_function_by_runner_using(
        &self,
        runner_id: &proto::jobworkerp::data::RunnerId,
        using: &str,
    ) -> Result<Option<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        match self.runner_app().find_runner(runner_id).await? {
            Some(runner) => Self::convert_runner_using_to_function_specs(runner, using),
            None => Ok(None),
        }
    }

    /// Convert multiple FunctionUsings to FunctionSpecs
    async fn convert_function_usings_to_specs(
        &self,
        function_usings: &[proto::jobworkerp::function::data::FunctionUsing],
        context_name: &str,
    ) -> Result<Vec<FunctionSpecs>>
    where
        Self: Send + 'static,
    {
        let mut functions = Vec::new();
        let mut skipped_count = 0u64;

        for function_using in function_usings {
            match self.find_function_by_using(function_using).await? {
                Some(specs) => functions.push(specs),
                None => {
                    skipped_count += 1;
                    if let Some(function_id) = &function_using.function_id {
                        if let Some(id) = &function_id.id {
                            use proto::jobworkerp::function::data::function_id;
                            match id {
                                function_id::Id::RunnerId(runner_id) => {
                                    tracing::warn!(
                                        "Runner not found or not callable as a function for id: {} in context: {}. Skipping.",
                                        runner_id.value,
                                        context_name
                                    );
                                }
                                function_id::Id::WorkerId(worker_id) => {
                                    tracing::warn!(
                                        "Worker not found or not callable as a function for id: {} in context: {}. Skipping.",
                                        worker_id.value,
                                        context_name
                                    );
                                }
                            }
                        } else {
                            tracing::warn!(
                                "FunctionId has no id set in context: {}. Skipping this target.",
                                context_name
                            );
                        }
                    } else {
                        tracing::warn!(
                            "FunctionUsing has no function_id in context: {}. Skipping this target.",
                            context_name
                        );
                    }
                }
            }
        }

        // Log metrics for skipped targets
        if skipped_count > 0 {
            tracing::info!(
                target: "metrics",
                skipped_targets = skipped_count,
                context = context_name,
                total_targets = function_usings.len(),
                "Skipped targets during FunctionUsing to FunctionSpecs conversion"
            );
        }

        Ok(functions)
    }

    /// Build WorkerData from runner and request parameters (shared by create/upsert).
    async fn build_worker_data_for_request(
        &self,
        runner_name: Option<String>,
        runner_id: Option<proto::jobworkerp::data::RunnerId>,
        name: String,
        description: Option<String>,
        settings_json: Option<String>,
        worker_options: Option<WorkerOptions>,
    ) -> Result<(proto::jobworkerp::data::WorkerData, String)> {
        let runner = self.find_runner(runner_name, runner_id).await?;

        let runner_settings_value = settings_json
            .map(|json| {
                serde_json::from_str::<serde_json::Value>(&json).map_err(|e| {
                    JobWorkerError::InvalidParameter(format!(
                        "Invalid JSON in settings_json: {}",
                        e
                    ))
                })
            })
            .transpose()?;

        // WORKFLOW runner: delegate to workflow-specific build path
        if runner
            .data
            .as_ref()
            .is_some_and(|d| d.runner_type() == RunnerType::Workflow)
        {
            return self
                .build_workflow_worker_data(
                    &runner,
                    name,
                    description,
                    runner_settings_value,
                    worker_options,
                )
                .await;
        }

        let runner_settings_bytes = self
            .setup_runner_and_settings(&runner, runner_settings_value)
            .await?;

        let runner_id = runner
            .id
            .ok_or_else(|| JobWorkerError::InvalidParameter("Runner ID is missing".to_string()))?;
        let worker_data = self.build_worker_data_from_options(
            name.clone(),
            description.unwrap_or_default(),
            runner_id,
            runner_settings_bytes,
            worker_options,
        )?;

        self.validate_worker_options(&worker_data)?;

        Ok((worker_data, name))
    }

    /// Build WorkerData for WORKFLOW runner with workflow-specific validation.
    ///
    /// Parses and validates the workflow definition, extracts `document.summary`
    /// as the worker description (when not explicitly provided), and encodes the
    /// workflow into `WorkflowRunnerSettings` protobuf for storage.
    async fn build_workflow_worker_data(
        &self,
        runner: &infra::infra::runner::rows::RunnerWithSchema,
        name: String,
        description: Option<String>,
        settings_json: Option<serde_json::Value>,
        worker_options: Option<WorkerOptions>,
    ) -> Result<(proto::jobworkerp::data::WorkerData, String)> {
        use jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings;
        use jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource;
        use prost::Message;

        let settings = settings_json.ok_or_else(|| {
            JobWorkerError::InvalidParameter(
                "settings_json is required for WORKFLOW runner".to_string(),
            )
        })?;

        let settings_descriptor = match (runner.id.as_ref(), runner.data.as_ref()) {
            (Some(rid), Some(rdata)) => self
                .parse_proto_with_cache(rid, rdata)
                .await?
                .get_runner_settings_message()?,
            _ => None,
        }
        .ok_or_else(|| {
            JobWorkerError::InvalidParameter("WORKFLOW runner has no settings schema".to_string())
        })?;
        let (workflow_source, workflow_context, allow_workflow_source_override) =
            parse_workflow_worker_settings(settings_descriptor, settings)?;
        let (workflow_url, workflow_data) = match workflow_source {
            WorkflowSource::WorkflowUrl(url) => (Some(url), None),
            WorkflowSource::WorkflowData(data) => (None, Some(data)),
        };

        // Load and validate workflow definition via WorkflowLoader
        let workflow_schema = self
            .workflow_loader()
            .load_workflow(
                workflow_url.as_deref(),
                workflow_data.as_deref(),
                true, // validate
            )
            .await?;

        // Extract summary for description fallback
        let summary = workflow_schema
            .document
            .summary
            .as_ref()
            .map(|s| s.to_string());
        let resolved_description = description.or(summary).unwrap_or_default();

        // Validate workflow_context if provided
        if let Some(ref ctx) = workflow_context {
            let parsed: serde_json::Value = serde_json::from_str(ctx).map_err(|e| {
                JobWorkerError::InvalidParameter(format!("Invalid workflow_context JSON: {}", e))
            })?;
            if !parsed.is_object() {
                return Err(JobWorkerError::InvalidParameter(
                    "workflow_context must be a JSON object".to_string(),
                )
                .into());
            }
        }

        // Serialize validated workflow as inline JSON for storage.
        // Always store as WorkflowData (snapshot) even when loaded from URL,
        // to eliminate external dependency at execution time.
        let workflow_json = serde_json::to_string(&workflow_schema)?;

        // Encode WorkflowRunnerSettings to protobuf bytes
        let proto_settings = WorkflowRunnerSettings {
            workflow_source: Some(WorkflowSource::WorkflowData(workflow_json)),
            workflow_context,
            allow_workflow_source_override,
        };
        let mut runner_settings_bytes = Vec::new();
        proto_settings.encode(&mut runner_settings_bytes)?;

        // Build WorkerData
        let runner_id = runner
            .id
            .ok_or_else(|| JobWorkerError::InvalidParameter("Runner ID is missing".to_string()))?;
        let worker_data = self.build_worker_data_from_options(
            name.clone(),
            resolved_description,
            runner_id,
            runner_settings_bytes,
            worker_options,
        )?;

        self.validate_worker_options(&worker_data)?;

        Ok((worker_data, name))
    }

    /// Create a Worker from any Runner with detailed configuration
    async fn create_worker_from_runner(
        &self,
        runner_name: Option<String>,
        runner_id: Option<proto::jobworkerp::data::RunnerId>,
        name: String,
        description: Option<String>,
        settings_json: Option<String>,
        worker_options: Option<WorkerOptions>,
    ) -> Result<(WorkerId, String)> {
        let (worker_data, name) = self
            .build_worker_data_for_request(
                runner_name,
                runner_id,
                name,
                description,
                settings_json,
                worker_options,
            )
            .await?;
        let worker_id = self.worker_app().create(&worker_data).await?;
        Ok((worker_id, name))
    }

    /// Upsert a Worker from any Runner: update if name exists, create otherwise
    async fn upsert_worker_from_runner(
        &self,
        runner_name: Option<String>,
        runner_id: Option<proto::jobworkerp::data::RunnerId>,
        name: String,
        description: Option<String>,
        settings_json: Option<String>,
        worker_options: Option<WorkerOptions>,
    ) -> Result<(WorkerId, String)> {
        let (worker_data, name) = self
            .build_worker_data_for_request(
                runner_name,
                runner_id,
                name,
                description,
                settings_json,
                worker_options,
            )
            .await?;
        let worker_id = self.worker_app().upsert_by_name(&worker_data).await?;
        Ok((worker_id, name))
    }

    // for LLM function calling (LLM_CHAT runner)
    async fn call_function_for_llm(
        &self,
        meta: Arc<HashMap<String, String>>,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        timeout_sec: u32,
    ) -> Result<serde_json::Value> {
        tracing::debug!("call_tool: {}: {:?}", name, &arguments);
        // self.handle_create_workflow(name, arguments, rid, rdata)

        match self.find_runner_by_name_with_mcp(name).await {
            // Streaming-only methods cannot run through run(); execute them as an
            // Internal stream and collect it, as LLM streaming chat does.
            Ok(Some((runner, tool_name_opt)))
                if runner.data.as_ref().is_some_and(|rdata| {
                    is_streaming_only_method(rdata, tool_name_opt.as_deref())
                }) =>
            {
                let enqueued = self
                    .handle_enqueue_for_llm(meta, runner, tool_name_opt, arguments, timeout_sec)
                    .await?;
                self.await_enqueued_function(enqueued).await
            }
            Ok(Some((
                RunnerWithSchema {
                    id: Some(rid),
                    data: Some(rdata),
                    ..
                },
                tool_name_opt,
            ))) => {
                // match rdata.runner_type() {
                //    rt if rt == RunnerType::CreateWorkflow as i32 => {
                //        // CREATE_WORKFLOW-specific processing
                //        // (Arguments are raw workflow definitions, but REUSABLE_WORKFLOW arguments must be specified with json_data)
                //            .await
                //    }
                // }
                // Standard runner processing
                let arguments = self.transform_function_arguments(rdata.runner_type(), arguments);
                tracing::debug!("call_function_for_llm: {}: {arguments:#?}", rid.value);
                // Re-create runner object with schema for standard handling
                let runner = RunnerWithSchema {
                    id: Some(rid),
                    data: Some(rdata),
                    settings_schema: String::new(),
                    method_json_schema_map: Some(proto::jobworkerp::data::MethodJsonSchemaMap {
                        schemas: std::collections::HashMap::new(),
                    }),
                };
                self.handle_runner_call_from_llm(
                    meta,
                    arguments,
                    runner,
                    tool_name_opt,
                    None,
                    None,
                    timeout_sec,
                    false,
                )
                .await
            }
            Ok(Some((runner, tool_name_opt))) => {
                self.handle_runner_call_from_llm(
                    meta,
                    arguments,
                    runner,
                    tool_name_opt,
                    None,
                    None,
                    timeout_sec,
                    false,
                ) // XXX default worker params, non streaming
                .await
            }
            Ok(None) => {
                let call = self
                    .resolve_worker_call(name)
                    .await
                    .inspect_err(|e| tracing::error!("Failed to find worker: {}", e))?;
                if is_streaming_only_method(&call.runner_data, call.using.as_deref()) {
                    let enqueued = self
                        .handle_worker_enqueue_for_llm(meta, call, arguments, timeout_sec)
                        .await?;
                    self.await_enqueued_function(enqueued).await
                } else {
                    self.handle_worker_call_for_llm(
                        meta,
                        &call.worker_data,
                        call.using,
                        arguments,
                        None,
                        false,
                    )
                    .await
                }
            }
            Err(e) => {
                tracing::error!("error: {:#?}", &e);
                Err(e)
            }
        }
    }

    /// Common logic for enqueuing a runner-based function for LLM tool execution.
    #[allow(clippy::too_many_arguments)]
    async fn handle_enqueue_for_llm(
        &self,
        meta: Arc<HashMap<String, String>>,
        runner: RunnerWithSchema,
        tool_name_opt: Option<String>,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        timeout_sec: u32,
    ) -> Result<EnqueuedFunction> {
        let rdata = runner
            .data
            .as_ref()
            .ok_or_else(|| JobWorkerError::NotFound("Runner data not found".to_string()))?;
        ensure_callable_as_function(rdata, tool_name_opt.as_deref())?;
        let supports_streaming = check_method_supports_streaming(rdata, tool_name_opt.as_deref());
        let deadline = streaming_deadline(supports_streaming, timeout_sec)?;
        // Internal: results streamed via server-side channel, not exposed to client.
        // None: non-streaming runners return results in a single response.
        let streaming_type = if supports_streaming {
            StreamingType::Internal
        } else {
            StreamingType::None
        };
        let runner_name = rdata.name.clone();
        let prepare = async {
            let arguments = self.transform_function_arguments(rdata.runner_type(), arguments);
            let (settings, args) =
                Self::prepare_runner_call_arguments(arguments.unwrap_or_default()).await?;
            let worker_data = self.create_worker_data(&runner, settings, None).await?;
            Ok::<_, anyhow::Error>((args, worker_data))
        };
        let (args, worker_data) = with_deadline(deadline, "function preparation", prepare).await?;

        if supports_streaming {
            let rid_ref = runner
                .id
                .as_ref()
                .ok_or_else(|| JobWorkerError::NotFound("Runner id not found".to_string()))?;
            let rdata_ref = runner
                .data
                .as_ref()
                .ok_or_else(|| JobWorkerError::NotFound("Runner data not found".to_string()))?;
            // Pre-generate job_id and subscribe BEFORE enqueue so a job that
            // finishes immediately cannot publish its result unobserved.
            let job_id = proto::jobworkerp::data::JobId {
                value: self.id_generator().generate_id()?,
            };
            let (job_args, result_handle) = prepare_streaming_pair(
                deadline,
                self.transform_job_args(rid_ref, rdata_ref, &args, tool_name_opt.as_deref()),
                spawn_subscribed_listener(self.job_result_app().clone(), job_id, deadline),
            )
            .await?;

            // Use overrides to set NoResult response_type so enqueue returns immediately
            let streaming_overrides = streaming_no_wait_overrides();

            let using_for_result = tool_name_opt.clone();
            let enqueue_future = self.job_app().enqueue_job_with_temp_worker(
                meta,
                worker_data,
                job_args,
                None,
                0,
                proto::jobworkerp::data::Priority::Medium as i32,
                (timeout_sec as u64) * 1000,
                Some(job_id),
                streaming_type,
                tool_name_opt,
                streaming_overrides,
            );
            await_streaming_enqueue(deadline, enqueue_future).await?;

            Ok(EnqueuedFunction {
                job_id,
                runner_name,
                result: None,
                raw_result: None,
                is_streaming: true,
                result_handle: Some(result_handle),
                using: using_for_result,
            })
        } else {
            // Non-streaming: enqueue and wait for result (Direct response)
            let using_for_result = tool_name_opt.clone();
            let (job_id, job_result, _stream) = self
                .setup_worker_and_enqueue_with_json_full_output(
                    meta,
                    &runner_name,
                    worker_data,
                    args,
                    None,
                    timeout_sec,
                    streaming_type,
                    tool_name_opt,
                )
                .await?;

            let raw_result = job_result.clone();
            let result = if let Some(jr) = job_result {
                let rid = runner
                    .id
                    .ok_or_else(|| JobWorkerError::NotFound("Runner id not found".to_string()))?;
                let rdata = runner
                    .data
                    .as_ref()
                    .ok_or_else(|| JobWorkerError::NotFound("Runner data not found".to_string()))?;
                match self.extract_job_result_output(jr) {
                    Ok(bytes) => Some(
                        self.transform_raw_output(&rid, rdata, &bytes, using_for_result.as_deref())
                            .await?,
                    ),
                    Err(e) => {
                        return Err(e);
                    }
                }
            } else {
                None
            };

            Ok(EnqueuedFunction {
                job_id,
                runner_name,
                result,
                raw_result,
                is_streaming: false,
                result_handle: None,
                using: using_for_result,
            })
        }
    }

    /// Phase A: Enqueue a function for LLM tool execution and return immediately.
    /// For streaming-capable runners, enqueues with StreamingType::Internal (returns immediately).
    /// For non-streaming runners, enqueues with StreamingType::None (waits for completion).
    /// For streaming calls, `timeout_sec == 0` leaves preparation and result collection unbounded.
    /// A positive timeout bounds preparation and result collection; once enqueue begins, enqueue
    /// is awaited to completion even if that deadline passes.
    async fn enqueue_function_for_llm(
        &self,
        meta: Arc<HashMap<String, String>>,
        name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        timeout_sec: u32,
    ) -> Result<EnqueuedFunction> {
        tracing::debug!("enqueue_function_for_llm: {}: {:?}", name, &arguments);

        match self.find_runner_by_name_with_mcp(name).await {
            Ok(Some((runner, tool_name_opt))) => {
                self.handle_enqueue_for_llm(meta, runner, tool_name_opt, arguments, timeout_sec)
                    .await
            }
            Ok(None) => {
                let call = self.resolve_worker_call(name).await?;
                self.handle_worker_enqueue_for_llm(meta, call, arguments, timeout_sec)
                    .await
            }
            Err(e) => {
                tracing::error!("enqueue_function_for_llm error: {:#?}", &e);
                Err(e)
            }
        }
    }

    /// Resolves a worker called by name and its runner. Without its runner the
    /// arguments cannot be wrapped for it, so the call fails instead of passing them
    /// through.
    async fn resolve_worker_call(&self, name: &str) -> Result<ResolvedWorkerCall> {
        let (worker_id, worker_data, using) = self
            .find_worker_by_name_with_mcp(name)
            .await?
            .ok_or_else(|| {
                JobWorkerError::WorkerNotFound(format!("worker or method not found: {name}"))
            })?;
        let (runner_id, runner_data) = self.find_worker_runner(&worker_data).await?;
        Ok(ResolvedWorkerCall {
            worker_id,
            worker_data,
            runner_id,
            runner_data,
            using,
        })
    }

    /// The runner of a worker; a worker without a registered runner is an error.
    async fn find_worker_runner(
        &self,
        worker_data: &proto::jobworkerp::data::WorkerData,
    ) -> Result<(proto::jobworkerp::data::RunnerId, RunnerData)> {
        let runner = match worker_data.runner_id.as_ref() {
            Some(runner_id) => self.runner_app().find_runner(runner_id).await?,
            None => None,
        };
        match runner {
            Some(RunnerWithSchema {
                id: Some(runner_id),
                data: Some(runner_data),
                ..
            }) => Ok((runner_id, runner_data)),
            _ => Err(JobWorkerError::NotFound(format!(
                "runner of worker '{}' not found: {:?}",
                worker_data.name, worker_data.runner_id
            ))
            .into()),
        }
    }

    /// The job arguments for a resolved worker: `arguments` wrapped for its runner
    /// and method, then encoded with the runner's schema.
    async fn worker_call_job_args(
        &self,
        call: &ResolvedWorkerCall,
        arguments: serde_json::Value,
    ) -> Result<Vec<u8>> {
        let using = call.using.as_deref();
        let arguments =
            prepare_worker_call_arguments(call.runner_data.runner_type(), using, arguments)?;
        self.transform_job_args(&call.runner_id, &call.runner_data, &arguments, using)
            .await
    }

    /// Wraps `arguments` for the resolved worker and enqueues them to that worker.
    async fn enqueue_worker_call(
        &self,
        meta: Arc<HashMap<String, String>>,
        call: ResolvedWorkerCall,
        arguments: serde_json::Value,
        uniq_key: Option<String>,
        timeout_sec: u32,
        streaming_type: StreamingType,
    ) -> Result<(
        proto::jobworkerp::data::JobId,
        Option<proto::jobworkerp::data::JobResult>,
        Option<futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>>,
    )> {
        let job_args = self.worker_call_job_args(&call, arguments).await?;
        let using = call.using.clone();
        self.enqueue_with_worker_or_temp(
            meta,
            call.into_enqueue_target(),
            job_args,
            uniq_key,
            timeout_sec,
            None,
            streaming_type,
            using,
            None,
        )
        .await
    }

    /// Worker part of `enqueue_function_for_llm`, for a worker resolved by
    /// `resolve_worker_call`.
    async fn handle_worker_enqueue_for_llm(
        &self,
        meta: Arc<HashMap<String, String>>,
        call: ResolvedWorkerCall,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        timeout_sec: u32,
    ) -> Result<EnqueuedFunction> {
        let using = call.using.clone();
        ensure_callable_as_function(&call.runner_data, using.as_deref())?;
        let supports_streaming =
            check_method_supports_streaming(&call.runner_data, using.as_deref());
        let deadline = streaming_deadline(supports_streaming, timeout_sec)?;
        let runner_name = call.runner_data.name.clone();
        let arguments = serde_json::Value::Object(arguments.unwrap_or_default());

        if supports_streaming {
            let job_id = proto::jobworkerp::data::JobId {
                value: self.id_generator().generate_id()?,
            };
            let (job_args, result_handle) = prepare_streaming_pair(
                deadline,
                self.worker_call_job_args(&call, arguments),
                spawn_subscribed_listener(self.job_result_app().clone(), job_id, deadline),
            )
            .await?;

            let enqueue_future = self.enqueue_with_worker_or_temp(
                meta,
                call.into_enqueue_target(),
                job_args,
                None,
                timeout_sec,
                Some(job_id),
                StreamingType::Internal,
                using.clone(),
                streaming_no_wait_overrides(),
            );
            await_streaming_enqueue(deadline, enqueue_future).await?;

            Ok(EnqueuedFunction {
                job_id,
                runner_name,
                result: None,
                raw_result: None,
                is_streaming: true,
                result_handle: Some(result_handle),
                using,
            })
        } else {
            let (job_id, job_result, _stream) = self
                .enqueue_worker_call(
                    meta,
                    call,
                    arguments,
                    None,
                    timeout_sec,
                    StreamingType::None,
                )
                .await?;

            let raw_result = job_result.clone();
            let result = if let Some(jr) = job_result {
                match self.extract_job_result_output(jr) {
                    Ok(bytes) => {
                        match self
                            .decode_job_result_output(
                                None,
                                Some(&runner_name),
                                &bytes,
                                using.as_deref(),
                            )
                            .await
                        {
                            Ok(json) => Some(json),
                            Err(_) => Some(serde_json::Value::String(
                                String::from_utf8_lossy(&bytes).to_string(),
                            )),
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to extract worker result: {:?}", e);
                        None
                    }
                }
            } else {
                None
            };

            Ok(EnqueuedFunction {
                job_id,
                runner_name,
                result,
                raw_result,
                is_streaming: false,
                result_handle: None,
                using,
            })
        }
    }

    /// Completes a function call enqueued by `enqueue_function_for_llm`: an
    /// already-completed result is returned as is, and a streaming call is
    /// awaited through `await_function_result`.
    async fn await_enqueued_function(
        &self,
        enqueued: EnqueuedFunction,
    ) -> Result<serde_json::Value> {
        match (enqueued.result, enqueued.result_handle) {
            (Some(value), _) => Ok(value),
            (None, Some(handle)) => {
                self.await_function_result(handle, &enqueued.runner_name, enqueued.using.as_deref())
                    .await
            }
            (None, None) => Err(anyhow::anyhow!("No result or result_handle available")),
        }
    }

    /// Awaits the result of a function enqueued with a streaming execution,
    /// through the result listener that was subscribed before enqueue.
    /// The whole stream is aggregated into one result (FinalCollected is
    /// authoritative; otherwise the runner's collect_stream merges the chunks).
    async fn await_function_result(
        &self,
        result_handle: crate::app::job_result::ResultListenerHandle,
        runner_name: &str,
        using: Option<&str>,
    ) -> Result<serde_json::Value> {
        let crate::app::job_result::PreparedJobResult {
            result: job_result,
            stream,
        } = result_handle.await?;
        crate::app::job_result::ensure_successful_job_result(&job_result)?;

        if let Some(mut stream) = stream {
            let mut accumulator = stream_result::ResultStreamAccumulator::default();
            while let Some(item) = stream.next_stream_item().await? {
                if accumulator.push(item)? {
                    break;
                }
            }
            if let Some(data) = accumulator
                .collect(self.runner_spec_factory(), runner_name, using)
                .await?
            {
                return self
                    .decode_job_result_output(None, Some(runner_name), &data, using)
                    .await;
            }
        }

        // Fallback: use direct output from job result (non-streaming)
        let output = job_result
            .data
            .as_ref()
            .and_then(|r| r.output.as_ref().map(|o| &o.items));

        if let Some(output_bytes) = output {
            if !output_bytes.is_empty() {
                self.decode_job_result_output(None, Some(runner_name), output_bytes, using)
                    .await
            } else {
                Err(
                    JobWorkerError::RuntimeError("Job completed but output is empty".to_string())
                        .into(),
                )
            }
        } else {
            Err(
                JobWorkerError::RuntimeError("Job completed but no output found".to_string())
                    .into(),
            )
        }
    }

    /// Streaming version of call_function_for_llm.
    ///
    /// Used by MCP Server for streaming tool execution. A tool call returns
    /// one result, so the stream yields only the terminal item (the one with
    /// `last_info`), which carries the whole job output collected into one result.
    fn call_function_for_llm_streaming<'a>(
        &'a self,
        meta: Arc<HashMap<String, String>>,
        name: &'a str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
        timeout_sec: u32,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = Result<FunctionResult>> + Send + 'a>> {
        use futures::StreamExt;

        Box::pin(async_stream::stream! {
            tracing::debug!("call_function_for_llm_streaming: {}: {:?}", name, &arguments);

            match self.find_runner_by_name_with_mcp(name).await {
                Ok(Some((
                    RunnerWithSchema {
                        id: Some(rid),
                        data: Some(rdata),
                        ..
                    },
                    tool_name_opt,
                ))) => {
                    let supports_streaming = check_method_supports_streaming(&rdata, tool_name_opt.as_deref());

                    let arguments = self.transform_function_arguments(rdata.runner_type(), arguments);
                    let _runner = RunnerWithSchema {
                        id: Some(rid),
                        data: Some(rdata.clone()),
                        settings_schema: String::new(),
                        method_json_schema_map: None,
                    };
                    let (settings, args) = match Self::prepare_runner_call_arguments(
                        arguments.unwrap_or_default(),
                    ).await {
                        Ok((s, a)) => (s, a),
                        Err(e) => {
                            yield Err(e);
                            return;
                        }
                    };

                    let stream = self.handle_runner_for_front(
                        meta,
                        name,
                        settings,
                        None,
                        args,
                        None,
                        timeout_sec,
                        supports_streaming, // streaming enabled
                        ResultStreamMode::Collected,
                    );

                    let mut stream = std::pin::pin!(stream);
                    while let Some(result) = stream.next().await {
                        yield result;
                    }
                }
                Ok(Some((runner, tool_name_opt))) => {
                    if let Some(rdata) = &runner.data {
                        let supports_streaming = check_method_supports_streaming(rdata, tool_name_opt.as_deref());

                        let arguments = self.transform_function_arguments(rdata.runner_type(), arguments);
                        let (settings, args) = match Self::prepare_runner_call_arguments(
                            arguments.unwrap_or_default(),
                        ).await {
                            Ok((s, a)) => (s, a),
                            Err(e) => {
                                yield Err(e);
                                return;
                            }
                        };

                        let stream = self.handle_runner_for_front(
                            meta,
                            name,
                            settings,
                            None,
                            args,
                            None,
                            timeout_sec,
                            supports_streaming, // streaming enabled
                            ResultStreamMode::Collected,
                        );

                        let mut stream = std::pin::pin!(stream);
                        while let Some(result) = stream.next().await {
                            yield result;
                        }
                    } else {
                        yield Err(JobWorkerError::NotFound("Runner data not found".to_string()).into());
                    }
                }
                Ok(None) => {
                    // Worker-based call with streaming
                    let args = json!(arguments.unwrap_or_default());
                    let stream = self.handle_worker_call_for_front(
                        meta,
                        name,
                        args,
                        None,
                        timeout_sec,
                        // Streaming is requested by default; the actual streaming
                        // behavior is determined by the worker's job execution.
                        true,
                        ResultStreamMode::Collected,
                    );

                    let mut stream = std::pin::pin!(stream);
                    while let Some(result) = stream.next().await {
                        yield result;
                    }
                }
                Err(e) => {
                    tracing::error!("error: {:#?}", &e);
                    yield Err(e);
                }
            }
        })
    }
}

/// Create overrides for streaming no-wait pattern used by `enqueue_function_for_llm`.
///
/// This intentionally overrides the worker's `response_type` (typically `Direct`) to `NoResult`
/// so that `enqueue_job` / `enqueue_job_with_temp_worker` returns immediately without blocking.
/// The caller then listens for results via a pre-started `listen_result_by_job_id` handle.
///
/// `store_success: true` is required so that `complete_job` persists the `job_result` record,
/// which `listen_result_by_job_id` reads as a fallback when pubsub delivery is missed.
/// Note: `complete_job` → `cleanup_job` deletes the *job* record, but the `job_result` row
/// remains. Accumulated result rows should be cleaned up via the `delete_bulk` API.
///
/// `broadcast_results: true` enables pubsub notification so the pre-started listener can
/// receive the result in real-time without polling.
///
/// Note: These overrides propagate to retry/periodic re-enqueue via `build_retry_job()` /
/// `build_next_periodic_job()`, which snapshot resolved values. This is intentional — the
/// caller manages result delivery independently of the worker's default response_type.
fn streaming_no_wait_overrides() -> Option<proto::jobworkerp::data::JobExecutionOverrides> {
    Some(proto::jobworkerp::data::JobExecutionOverrides {
        response_type: Some(proto::jobworkerp::data::ResponseType::NoResult as i32),
        store_success: Some(true),
        store_failure: Some(true),
        broadcast_results: Some(true),
        retry_policy: None, // Falls back to worker's default retry_policy via resolve_job_params
    })
}

fn streaming_deadline(
    supports_streaming: bool,
    timeout_sec: u32,
) -> Result<Option<tokio::time::Instant>> {
    if !supports_streaming || timeout_sec == 0 {
        return Ok(None);
    }
    tokio::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(u64::from(timeout_sec)))
        .map(Some)
        .ok_or_else(|| {
            JobWorkerError::TimeoutError("streaming deadline is out of range".into()).into()
        })
}

async fn await_streaming_enqueue<T>(
    deadline: Option<tokio::time::Instant>,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
        return Err(JobWorkerError::TimeoutError("function enqueue timeout".into()).into());
    }
    future.await
}

async fn prepare_streaming_pair<A, B>(
    deadline: Option<tokio::time::Instant>,
    transform: impl std::future::Future<Output = Result<A>>,
    subscribe: impl std::future::Future<Output = Result<B>>,
) -> Result<(A, B)> {
    with_deadline(deadline, "function preparation", async {
        tokio::try_join!(transform, subscribe)
    })
    .await
}

/// Check if the runner method supports streaming output.
/// Returns false only when the method is explicitly marked as NonStreaming.
/// Both, Streaming, and unknown/unset values default to true (streaming supported).
fn check_method_supports_streaming(rdata: &RunnerData, tool_name_opt: Option<&str>) -> bool {
    if let Some(map) = &rdata.method_proto_map {
        let method_name = tool_name_opt.unwrap_or(proto::DEFAULT_METHOD_NAME);
        if let Some(schema) = map.schemas.get(method_name) {
            return schema.output_type
                != proto::jobworkerp::data::StreamingOutputType::NonStreaming as i32;
        }
    }
    true
}

/// Function calls have no client input feed, so a method that requires one
/// would wait for input that never arrives.
fn ensure_callable_as_function(rdata: &RunnerData, using: Option<&str>) -> Result<()> {
    if find_method_schema(rdata, using).is_some_and(|schema| schema.require_client_stream) {
        return Err(JobWorkerError::InvalidParameter(format!(
            "method '{}' of runner '{}' requires client stream input and cannot be called as a function",
            using.unwrap_or(proto::DEFAULT_METHOD_NAME),
            rdata.name
        ))
        .into());
    }
    Ok(())
}

/// Streaming-only methods have no `run()`, so a non-streaming tool call must
/// execute them as an Internal stream and collect it. `Both` keeps `run()`,
/// which already returns the whole result and keeps `JobData.timeout` as the
/// overall limit.
fn is_streaming_only_method(rdata: &RunnerData, using: Option<&str>) -> bool {
    find_method_schema(rdata, using).is_some_and(|schema| {
        schema.output_type == proto::jobworkerp::data::StreamingOutputType::Streaming as i32
    })
}

fn require_runner_name(runner_name: Option<&str>) -> Result<&str> {
    runner_name.ok_or_else(|| {
        JobWorkerError::NotFound("Runner name not found for decoding".to_string()).into()
    })
}

#[derive(Debug)]
pub struct FunctionAppImpl {
    runner_app: Arc<dyn crate::app::runner::RunnerApp>,
    worker_app: Arc<dyn crate::app::worker::WorkerApp>,
    job_app: Arc<dyn crate::app::job::JobApp>,
    job_result_app: Arc<dyn crate::app::job_result::JobResultApp>,
    id_generator: Arc<IdGeneratorWrapper>,
    function_cache: memory_utils::cache::moka::MokaCacheImpl<Arc<String>, Vec<FunctionSpecs>>,
    descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    runner_factory: Arc<jobworkerp_runner::runner::factory::RunnerSpecFactory>,
    job_queue_config: infra::infra::JobQueueConfig,
    worker_config: crate::app::WorkerConfig,
    workflow_loader: Arc<infra::workflow::WorkflowLoader>,
}

impl FunctionAppImpl {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        runner_app: Arc<dyn crate::app::runner::RunnerApp>,
        worker_app: Arc<dyn crate::app::worker::WorkerApp>,
        job_app: Arc<dyn crate::app::job::JobApp>,
        job_result_app: Arc<dyn crate::app::job_result::JobResultApp>,
        id_generator: Arc<IdGeneratorWrapper>,
        descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
        runner_factory: Arc<jobworkerp_runner::runner::factory::RunnerSpecFactory>,
        mc_config: &memory_utils::cache::stretto::MemoryCacheConfig,
        job_queue_config: infra::infra::JobQueueConfig,
        worker_config: crate::app::WorkerConfig,
        workflow_loader: Arc<infra::workflow::WorkflowLoader>,
    ) -> Self {
        let function_cache = memory_utils::cache::moka::MokaCacheImpl::new(
            &memory_utils::cache::moka::MokaCacheConfig {
                num_counters: mc_config.num_counters,
                ttl: Some(std::time::Duration::from_secs(60)), // 60 seconds TTL
            },
        );

        Self {
            runner_app,
            worker_app,
            job_app,
            job_result_app,
            id_generator,
            function_cache,
            descriptor_cache,
            runner_factory,
            job_queue_config,
            worker_config,
            workflow_loader,
        }
    }
}

impl UseRunnerApp for FunctionAppImpl {
    fn runner_app(&self) -> Arc<dyn RunnerApp + 'static> {
        self.runner_app.clone()
    }
}

impl UseWorkerApp for FunctionAppImpl {
    fn worker_app(&self) -> &Arc<dyn WorkerApp + 'static> {
        &self.worker_app
    }
}
impl UseJobApp for FunctionAppImpl {
    fn job_app(&self) -> &Arc<dyn JobApp + 'static> {
        &self.job_app
    }
}
impl UseJobResultApp for FunctionAppImpl {
    fn job_result_app(&self) -> &Arc<dyn crate::app::job_result::JobResultApp + 'static> {
        &self.job_result_app
    }
}
impl UseIdGenerator for FunctionAppImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}

impl UseMokaCache<Arc<String>, Vec<FunctionSpecs>> for FunctionAppImpl {
    fn cache(&self) -> &memory_utils::cache::moka::MokaCache<Arc<String>, Vec<FunctionSpecs>> {
        self.function_cache.cache()
    }
}
impl converter::FunctionSpecConverter for FunctionAppImpl {}
impl ProtobufHelper for FunctionAppImpl {}
impl McpNameConverter for FunctionAppImpl {}
impl UseRunnerParserWithCache for FunctionAppImpl {
    fn descriptor_cache(&self) -> &MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor> {
        &self.descriptor_cache
    }
}
impl crate::app::job::execute::UseRunnerSpecFactory for FunctionAppImpl {
    fn runner_spec_factory(&self) -> &Arc<jobworkerp_runner::runner::factory::RunnerSpecFactory> {
        &self.runner_factory
    }
}
impl UseJobExecutor for FunctionAppImpl {}
impl infra::infra::UseJobQueueConfig for FunctionAppImpl {
    fn job_queue_config(&self) -> &infra::infra::JobQueueConfig {
        &self.job_queue_config
    }
}
impl crate::app::UseWorkerConfig for FunctionAppImpl {
    fn worker_config(&self) -> &crate::app::WorkerConfig {
        &self.worker_config
    }
}
impl FunctionCallHelper for FunctionAppImpl {
    fn timeout_sec(&self) -> u32 {
        30 * 60 // 30 minutes
    }

    fn job_queue_config(&self) -> &infra::infra::JobQueueConfig {
        infra::infra::UseJobQueueConfig::job_queue_config(self)
    }

    fn worker_config(&self) -> &crate::app::WorkerConfig {
        crate::app::UseWorkerConfig::worker_config(self)
    }
}

impl FunctionApp for FunctionAppImpl {}

impl infra::workflow::UseWorkflowLoader for FunctionAppImpl {
    fn workflow_loader(&self) -> &infra::workflow::WorkflowLoader {
        &self.workflow_loader
    }
}

pub trait UseFunctionApp {
    fn function_app(&self) -> &FunctionAppImpl;
}

type FunctionResultStream<'a> =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<FunctionResult>> + Send + 'a>>;

/// The stream `future` resolves to, or a stream of its error alone, so callers of a
/// front call see setup failures as stream items.
fn stream_or_error<'a>(
    future: impl std::future::Future<Output = Result<FunctionResultStream<'a>>> + Send + 'a,
) -> FunctionResultStream<'a> {
    use futures::{StreamExt, stream};
    Box::pin(
        stream::once(future)
            .map(|result| result.unwrap_or_else(|e| Box::pin(stream::iter([Err(e)]))))
            .flatten(),
    )
}

/// Settings keys of the workflow source, in both protobuf JSON name styles.
const WORKFLOW_URL_KEYS: [&str; 2] = ["workflow_url", "workflowUrl"];
const WORKFLOW_DATA_KEYS: [&str; 2] = ["workflow_data", "workflowData"];

/// Parses the `settings_json` of a WORKFLOW worker strictly: an unknown key or a
/// mistyped value fails instead of being dropped, so a worker is never stored with
/// settings other than the ones its creator wrote. Returns the workflow source, the
/// `workflow_context` and `allow_workflow_source_override`.
fn parse_workflow_worker_settings(
    descriptor: prost_reflect::MessageDescriptor,
    settings: serde_json::Value,
) -> Result<(
    jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource,
    Option<String>,
    bool,
)> {
    use jobworkerp_runner::jobworkerp::runner::WorkflowRunnerSettings;
    let mut settings = match settings {
        serde_json::Value::Object(settings) => Ok(settings),
        _ => Err(JobWorkerError::InvalidParameter(
            "settings_json for WORKFLOW runner must be a JSON object".to_string(),
        )),
    }?;
    // An empty or null source counts as unset, so `{"workflow_url": "", "workflow_data": ...}`
    // keeps working.
    for key in WORKFLOW_URL_KEYS.iter().chain(&WORKFLOW_DATA_KEYS) {
        if settings
            .get(*key)
            .is_some_and(|v| v.is_null() || v.as_str() == Some(""))
        {
            settings.remove(*key);
        }
    }
    // Checked before parsing, which would report both as a duplicate oneof field.
    ensure_single_workflow_source(&settings)?;
    let invalid = |e: &dyn std::fmt::Display| -> anyhow::Error {
        JobWorkerError::InvalidParameter(format!("Invalid settings_json for WORKFLOW runner: {e}"))
            .into()
    };
    let WorkflowRunnerSettings {
        workflow_source,
        workflow_context,
        allow_workflow_source_override,
    } = prost_reflect::DynamicMessage::deserialize(descriptor, serde_json::Value::Object(settings))
        .map_err(|e| invalid(&e))?
        .transcode_to()
        .map_err(|e| invalid(&e))?;
    let workflow_source = workflow_source.ok_or_else(|| {
        JobWorkerError::InvalidParameter(
            "Either workflow_url or workflow_data is required in settings_json for WORKFLOW runner"
                .to_string(),
        )
    })?;
    Ok((
        workflow_source,
        workflow_context,
        allow_workflow_source_override,
    ))
}

fn ensure_single_workflow_source(
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let has_any = |keys: &[&str]| keys.iter().any(|key| settings.contains_key(*key));
    if has_any(&WORKFLOW_URL_KEYS) && has_any(&WORKFLOW_DATA_KEYS) {
        Err(JobWorkerError::InvalidParameter(
            "Only one of workflow_url or workflow_data should be specified, not both".to_string(),
        )
        .into())
    } else {
        Ok(())
    }
}

/// Whether a WORKFLOW method should receive workflow `input` wrapping.
///
/// Only the `run` method (the default, when `using` is None or `"run"`) takes
/// `WorkflowRunArgs` with an `input` field. Other methods such as `create` use a
/// different schema (`CreateWorkflowArgs` with `workflow_data`/`name`) and must not
/// be wrapped.
pub(crate) fn is_workflow_run_method(using: Option<&str>) -> bool {
    using.is_none_or(|m| m == proto::DEFAULT_METHOD_NAME)
}

/// Wrap flat JSON arguments into the 'input' field for the Workflow `run` method.
/// Used by transform_job_args to ensure args match protobuf schema before serialization.
///
/// `using` selects the workflow method: only `run` (the default) is wrapped; other
/// methods like `create` are passed through so their own schema reaches protobuf
/// conversion intact. The `contains_key("input")` guard keeps this idempotent on
/// already-wrapped payloads.
pub(crate) fn wrap_workflow_args_if_needed(
    rt: RunnerType,
    using: Option<&str>,
    arg_json: serde_json::Value,
) -> serde_json::Value {
    if rt != RunnerType::Workflow || !is_workflow_run_method(using) {
        return arg_json;
    }
    match &arg_json {
        serde_json::Value::Object(map) if !map.contains_key("input") => {
            let input_json = serde_json::to_string(&arg_json).unwrap_or_else(|_| "{}".to_string());
            serde_json::json!({"input": input_json})
        }
        serde_json::Value::String(s) => {
            serde_json::json!({"input": s.clone()})
        }
        _ => arg_json,
    }
}

/// Prepare arguments for a Worker job from an LLM/MCP tool call.
///
/// Worker tools advertise their input fields at the top level (no
/// `settings`/`arguments` wrapper), because a Worker's init settings are already
/// fixed at creation time. The payload is therefore taken verbatim as the worker's
/// flat input — a worker whose own input contains a field named `arguments` or
/// `input` keeps it intact — and then wrapped into the workflow `input` field for
/// WORKFLOW workers.
///
/// Unlike [`wrap_workflow_args_if_needed`] (used on the runner/gRPC direct path,
/// where a top-level `input` key means the payload is already protobuf-wrapped),
/// this always wraps the entire payload for WORKFLOW workers. A worker whose own
/// input schema has a top-level `input` field would otherwise be misread as
/// already-wrapped, dropping its sibling fields. Downstream `transform_job_args`
/// is idempotent (it skips wrapping when `input` is already present), so the
/// single-wrapped result here passes through unchanged.
///
/// This also differs from [`transform_function_arguments_impl`], which is used on
/// the runner direct-execution path where `{ settings, arguments }` is the real
/// schema and the `arguments` key must be unwrapped. Worker tools do not use that
/// wrapper, so no unwrapping happens here.
///
/// `using` is the worker method. Input wrapping only applies to the WORKFLOW `run`
/// method (the default), whose args are `WorkflowRunArgs` with an `input` field.
/// Other WORKFLOW methods such as `create` take a different schema
/// (`CreateWorkflowArgs` with `workflow_data`/`name`), so their payload is left
/// untouched for the method-specific protobuf conversion downstream.
///
/// The workflow input of `run` is an object or a string; any other payload is
/// rejected rather than forwarded, because forwarding it unwrapped would let it be
/// read as `WorkflowRunArgs`.
pub(crate) fn prepare_worker_call_arguments(
    runner_type: RunnerType,
    using: Option<&str>,
    arguments: serde_json::Value,
) -> Result<serde_json::Value> {
    if runner_type != RunnerType::Workflow || !is_workflow_run_method(using) {
        Ok(arguments)
    } else {
        match arguments {
            // Always wrap the whole payload as the workflow input, even when it has a
            // top-level `input` field of its own.
            serde_json::Value::Object(_) => {
                Ok(serde_json::json!({ "input": serde_json::to_string(&arguments)? }))
            }
            serde_json::Value::String(s) => Ok(serde_json::json!({ "input": s })),
            serde_json::Value::Array(_) => Err(non_input_arguments("an array")),
            serde_json::Value::Number(_) => Err(non_input_arguments("a number")),
            serde_json::Value::Bool(_) => Err(non_input_arguments("a boolean")),
            serde_json::Value::Null => Err(non_input_arguments("null")),
        }
    }
}

fn non_input_arguments(kind: &str) -> anyhow::Error {
    JobWorkerError::InvalidParameter(format!(
        "the arguments of a WORKFLOW worker are its workflow input and must be a JSON object or string, got {kind}"
    ))
    .into()
}

/// Transform `{ settings, arguments }`-wrapped arguments for the runner
/// direct-execution path of a WORKFLOW runner: unwrap the `arguments` key and wrap
/// its contents into the workflow `input` field (preserving a sibling `settings`).
///
/// Unlike [`prepare_worker_call_arguments`] (the Worker path, which never unwraps
/// `arguments`) and [`wrap_workflow_args_if_needed`] (which wraps a flat payload
/// without unwrapping), this is for the runner path where `{ settings, arguments }`
/// is the real schema, so the `arguments` key must be unwrapped first.
pub(crate) fn transform_function_arguments_impl(
    rt: RunnerType,
    arguments: Option<serde_json::Map<String, serde_json::Value>>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    if rt == RunnerType::Workflow {
        // Wrap LLM-generated flat arguments into the 'input' field expected by protobuf
        arguments.map(|mut args| {
            if args.contains_key("input") {
                return args;
            }
            // Support {settings:{...}, arguments:{...}} structured format
            if let Some(inner) = args.remove("arguments") {
                let mut result = serde_json::Map::new();
                if let Some(settings) = args.remove("settings") {
                    result.insert("settings".to_string(), settings);
                }
                let input_json = serde_json::to_string(&inner).unwrap_or_else(|_| "{}".to_string());
                result.insert("input".to_string(), serde_json::Value::String(input_json));
                result
            } else {
                let input_json = serde_json::to_string(&serde_json::Value::Object(args))
                    .unwrap_or_else(|_| "{}".to_string());
                let mut result = serde_json::Map::new();
                result.insert("input".to_string(), serde_json::Value::String(input_json));
                result
            }
        })
    } else {
        arguments
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{StreamExt, TryStreamExt};
    use serde_json::json;

    #[test]
    fn test_workflow_wraps_flat_args_into_input() {
        let args = serde_json::Map::from_iter([
            ("owner".to_string(), json!("foo")),
            ("repo".to_string(), json!("bar")),
        ]);
        let result = transform_function_arguments_impl(RunnerType::Workflow, Some(args)).unwrap();
        assert!(result.contains_key("input"));
        assert_eq!(result.len(), 1);
        let input_str = result["input"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        assert_eq!(parsed["owner"], "foo");
        assert_eq!(parsed["repo"], "bar");
    }

    #[test]
    fn streaming_deadline_is_unbounded_for_zero_and_non_streaming_calls() {
        assert!(streaming_deadline(true, 0).unwrap().is_none());
        assert!(streaming_deadline(false, 30).unwrap().is_none());
    }

    #[test]
    fn streaming_deadline_is_set_for_positive_timeout() {
        let before = tokio::time::Instant::now();
        let deadline = streaming_deadline(true, 30)
            .unwrap()
            .expect("positive timeout has a deadline");
        assert!(deadline >= before + std::time::Duration::from_secs(30));
    }

    #[test]
    fn started_enqueue_is_not_cancelled_when_deadline_expires() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(50);
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel();
            let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
            let enqueue = tokio::spawn(async move {
                await_streaming_enqueue(Some(deadline), async move {
                    let _ = started_tx.send(());
                    release_rx.await?;
                    let _ = completed_tx.send(());
                    Ok::<_, anyhow::Error>(42)
                })
                .await
            });

            started_rx.await.unwrap();
            tokio::time::sleep_until(deadline + std::time::Duration::from_millis(10)).await;
            release_tx.send(()).unwrap();
            completed_rx.await.unwrap();
            assert_eq!(enqueue.await.unwrap().unwrap(), 42);
        });
    }

    #[test]
    fn await_function_result_preserves_failure_diagnostic() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let job_id = proto::jobworkerp::data::JobId {
                value: rand::random::<i64>().abs(),
            };
            let handle = super::super::job_result::spawn_subscribed_listener(
                app.job_result_app.clone(),
                job_id,
                Some(tokio::time::Instant::now() + std::time::Duration::from_secs(5)),
            )
            .await?;
            let result_id = proto::jobworkerp::data::JobResultId {
                value: rand::random::<i64>().abs(),
            };
            let data = proto::jobworkerp::data::JobResultData {
                job_id: Some(job_id),
                worker_id: Some(proto::jobworkerp::data::WorkerId { value: 1 }),
                status: proto::jobworkerp::data::ResultStatus::FatalError as i32,
                response_type: proto::jobworkerp::data::ResponseType::NoResult as i32,
                output: Some(proto::jobworkerp::data::ResultOutput {
                    items: b"original job failure".to_vec(),
                }),
                broadcast_results: true,
                ..Default::default()
            };
            app.job_app.complete_job(&result_id, &data, None).await?;

            let error = app
                .function_app
                .await_function_result(handle, "unknown-runner", None)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("original job failure"));
            Ok(())
        })
    }

    #[test]
    fn await_function_result_does_not_poll_failed_result_stream() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct DropProbe(Arc<AtomicUsize>);
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let polls = Arc::new(AtomicUsize::new(0));
            let drops = Arc::new(AtomicUsize::new(0));
            let probe = DropProbe(drops.clone());
            let poll_counter = polls.clone();
            let stream = futures::stream::poll_fn(move |_| {
                let _keep_probe = &probe;
                poll_counter.fetch_add(1, Ordering::SeqCst);
                std::task::Poll::Ready(Some(proto::jobworkerp::data::ResultOutputItem {
                    item: Some(
                        proto::jobworkerp::data::result_output_item::Item::FinalCollected(
                            b"invalid runner protobuf".to_vec(),
                        ),
                    ),
                }))
            })
            .boxed();
            let handle =
                crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::FatalError as i32,
                            output: Some(proto::jobworkerp::data::ResultOutput {
                                items: b"original job failure".to_vec(),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(stream),
                );

            let error = app
                .function_app
                .await_function_result(handle, "unknown-runner", None)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("original job failure"));
            assert_eq!(polls.load(Ordering::SeqCst), 0);
            assert_eq!(drops.load(Ordering::SeqCst), 1);
            Ok(())
        })
    }

    #[test]
    fn await_function_result_keeps_failure_diagnostics_for_empty_or_missing_output() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let cases = [
                (
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::FatalError as i32,
                            output: Some(proto::jobworkerp::data::ResultOutput::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    "job execution failed: job completed with status FatalError",
                ),
                (
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::FatalError as i32,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    "job execution failed: job completed with status FatalError",
                ),
                (
                    proto::jobworkerp::data::JobResult::default(),
                    "job completed without result data",
                ),
            ];

            for (result, expected_diagnostic) in cases {
                let handle =
                    crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                        result, None,
                    );
                let error = app
                    .function_app
                    .await_function_result(handle, "unknown-runner", None)
                    .await
                    .unwrap_err();
                assert!(
                    format!("{error:#}").contains(expected_diagnostic),
                    "unexpected error: {error:#}"
                );
            }
            Ok(())
        })
    }

    #[test]
    fn await_function_result_preserves_success_output_fallbacks() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let direct_output_handle =
                crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::Success as i32,
                            output: Some(proto::jobworkerp::data::ResultOutput::default()),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                );
            let direct_error = app
                .function_app
                .await_function_result(direct_output_handle, "unknown-runner", None)
                .await
                .unwrap_err();
            assert!(direct_error.to_string().contains("output is empty"));

            let direct_output_handle =
                crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::Success as i32,
                            output: Some(proto::jobworkerp::data::ResultOutput {
                                items: b"direct output".to_vec(),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                );
            let direct_decode_error = app
                .function_app
                .await_function_result(direct_output_handle, "unknown-runner", None)
                .await
                .unwrap_err();
            assert!(direct_decode_error.to_string().contains("Not found runner"));

            let stream = futures::stream::iter([proto::jobworkerp::data::ResultOutputItem {
                item: Some(
                    proto::jobworkerp::data::result_output_item::Item::FinalCollected(
                        b"stream output".to_vec(),
                    ),
                ),
            }])
            .boxed();
            let stream_handle =
                crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::Success as i32,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(stream),
                );
            let stream_error = app
                .function_app
                .await_function_result(stream_handle, "unknown-runner", None)
                .await
                .unwrap_err();
            assert!(stream_error.to_string().contains("Not found runner"));
            Ok(())
        })
    }

    fn failed_end_stream(
        code: proto::jobworkerp::data::StreamErrorCode,
    ) -> futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem> {
        futures::stream::iter([proto::stream_error::error_end_item(
            HashMap::new(),
            code,
            "runner failed",
            "COMMAND",
        )])
        .boxed()
    }

    #[test]
    fn function_result_stream_reports_a_failed_end() -> Result<()> {
        use proto::jobworkerp::data::{ResultStatus, StreamErrorCode};
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            for (code, status, error_code) in [
                (
                    StreamErrorCode::ExecutionFailed,
                    ResultStatus::MaxRetry,
                    "EXECUTION_FAILED",
                ),
                (
                    StreamErrorCode::Cancelled,
                    ResultStatus::Cancelled,
                    "CANCELLED",
                ),
                (
                    StreamErrorCode::InvalidArgument,
                    ResultStatus::OtherError,
                    "INVALID_ARGUMENT",
                ),
            ] {
                let results: Vec<_> = app
                    .function_app
                    .process_job_result_to_stream(
                        "1".to_string(),
                        0,
                        None,
                        Some(failed_end_stream(code)),
                        Some("COMMAND".to_string()),
                        None,
                        ResultStreamMode::Chunks,
                    )
                    .collect()
                    .await;
                let last = results.last().unwrap().as_ref().unwrap();
                assert_eq!(last.status, Some(status as i32), "{code:?}");
                assert_eq!(last.error_code.as_deref(), Some(error_code));
                assert_eq!(last.error_message.as_deref(), Some("runner failed"));
                assert!(last.last_info.is_some());
            }

            let normal =
                futures::stream::iter([proto::stream_error::normal_end_item(HashMap::new())])
                    .boxed();
            let results: Vec<_> = app
                .function_app
                .process_job_result_to_stream(
                    "1".to_string(),
                    0,
                    None,
                    Some(normal),
                    Some("COMMAND".to_string()),
                    None,
                    ResultStreamMode::Chunks,
                )
                .collect()
                .await;
            let last = results.last().unwrap().as_ref().unwrap();
            assert_eq!(last.status, Some(ResultStatus::Success as i32));
            assert_eq!(last.error_code, None);
            Ok(())
        })
    }

    #[test]
    fn await_function_result_fails_on_a_failed_end() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let handle =
                crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
                    proto::jobworkerp::data::JobResult {
                        data: Some(proto::jobworkerp::data::JobResultData {
                            status: proto::jobworkerp::data::ResultStatus::Success as i32,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    Some(failed_end_stream(
                        proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
                    )),
                );
            let error = app
                .function_app
                .await_function_result(handle, "COMMAND", None)
                .await
                .unwrap_err();
            assert!(
                error
                    .downcast_ref::<proto::stream_error::StreamFailedError>()
                    .is_some(),
                "{error:#}"
            );
            Ok(())
        })
    }

    #[test]
    fn result_stream_as_json_yields_the_end_failure() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let items: Vec<_> = app
                .function_app
                .result_stream_as_json(
                    failed_end_stream(proto::jobworkerp::data::StreamErrorCode::Timeout),
                    "COMMAND",
                    None,
                )
                .collect()
                .await;
            assert_eq!(items.len(), 1);
            assert!(
                items[0]
                    .as_ref()
                    .unwrap_err()
                    .downcast_ref::<proto::stream_error::StreamFailedError>()
                    .is_some()
            );

            let items: Vec<_> = app
                .function_app
                .result_stream_as_json(
                    futures::stream::iter([proto::stream_error::normal_end_item(HashMap::new())])
                        .boxed(),
                    "COMMAND",
                    None,
                )
                .collect()
                .await;
            assert!(items.is_empty());
            Ok(())
        })
    }

    fn command_chunk(
        stdout: &str,
        exit_code: Option<i32>,
    ) -> proto::jobworkerp::data::ResultOutputItem {
        use prost::Message;
        let chunk = jobworkerp_runner::jobworkerp::runner::CommandResult {
            stdout: Some(stdout.to_string()),
            exit_code,
            ..Default::default()
        };
        proto::jobworkerp::data::ResultOutputItem {
            item: Some(proto::jobworkerp::data::result_output_item::Item::Data(
                chunk.encode_to_vec(),
            )),
        }
    }

    fn success_handle(
        stream: futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>,
    ) -> crate::app::job_result::ResultListenerHandle {
        crate::app::job_result::ResultListenerHandle::from_result_and_stream_for_test(
            proto::jobworkerp::data::JobResult {
                data: Some(proto::jobworkerp::data::JobResultData {
                    status: proto::jobworkerp::data::ResultStatus::Success as i32,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Some(stream),
        )
    }

    #[test]
    fn await_function_result_collects_every_chunk_with_the_runner() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let stream = futures::stream::iter([
                command_chunk("first ", None),
                command_chunk("second", Some(0)),
                proto::stream_error::normal_end_item(HashMap::new()),
            ])
            .boxed();
            let value = app
                .function_app
                .await_function_result(success_handle(stream), "COMMAND", None)
                .await?;
            assert_eq!(value["stdout"], json!("first second"), "{value}");
            assert_eq!(value["exitCode"], json!(0), "{value}");
            Ok(())
        })
    }

    #[test]
    fn await_function_result_rejects_chunks_without_an_end() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let stream = futures::stream::iter([command_chunk("partial", None)]).boxed();
            let error = app
                .function_app
                .await_function_result(success_handle(stream), "COMMAND", None)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("End"), "{error:#}");
            Ok(())
        })
    }

    fn runner_data_with_methods(
        methods: &[(&str, proto::jobworkerp::data::StreamingOutputType, bool)],
    ) -> RunnerData {
        let schemas = methods
            .iter()
            .map(|(name, output_type, require_client_stream)| {
                (
                    name.to_string(),
                    proto::jobworkerp::data::MethodSchema {
                        output_type: *output_type as i32,
                        require_client_stream: *require_client_stream,
                        ..Default::default()
                    },
                )
            })
            .collect();
        RunnerData {
            method_proto_map: Some(proto::jobworkerp::data::MethodProtoMap { schemas }),
            ..Default::default()
        }
    }

    #[test]
    fn only_streaming_only_methods_are_streamed_for_single_result_calls() {
        use proto::jobworkerp::data::StreamingOutputType::{Both, NonStreaming, Streaming};
        let rdata = runner_data_with_methods(&[
            ("run", Streaming, false),
            ("both", Both, false),
            ("plain", NonStreaming, false),
            ("run_with_client", Streaming, true),
        ]);
        for (using, expected) in [
            (None, true),
            (Some("run"), true),
            (Some("both"), false),
            (Some("plain"), false),
            // Unknown methods fall back to the default method like enqueue validation.
            (Some("missing"), true),
        ] {
            assert_eq!(
                is_streaming_only_method(&rdata, using),
                expected,
                "{using:?}"
            );
        }
        // Runners without method schemas keep the existing non-streaming call.
        assert!(!is_streaming_only_method(&RunnerData::default(), None));

        assert!(ensure_callable_as_function(&rdata, Some("run")).is_ok());
        let error = ensure_callable_as_function(&rdata, Some("run_with_client")).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::InvalidParameter(_))
            ),
            "{error:#}"
        );
    }

    #[test]
    fn client_stream_methods_are_rejected_by_function_calls() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let meta = Arc::new(HashMap::new());
            for name in ["SANDBOX___run_with_client", "COMMAND___run_with_client"] {
                for error in [
                    app.function_app
                        .call_function_for_llm(meta.clone(), name, None, 5)
                        .await
                        .unwrap_err(),
                    app.function_app
                        .enqueue_function_for_llm(meta.clone(), name, None, 5)
                        .await
                        .unwrap_err(),
                ] {
                    assert!(
                        matches!(
                            error.downcast_ref::<JobWorkerError>(),
                            Some(JobWorkerError::InvalidParameter(message))
                                if message.contains("requires client stream input")
                        ),
                        "{error:#}"
                    );
                }
            }
            Ok(())
        })
    }

    #[test]
    fn client_stream_methods_are_not_listed_as_functions() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let method_names = |specs: &FunctionSpecs| {
                let mut names: Vec<String> = specs
                    .methods
                    .as_ref()
                    .map(|m| m.schemas.keys().cloned().collect())
                    .unwrap_or_default();
                names.sort();
                names
            };

            let functions = app.function_app.find_functions(false, true).await?;
            for (runner, expected) in [
                ("SANDBOX", vec!["run"]),
                ("DOCKER", vec!["run", "run_stream"]),
                ("COMMAND", vec!["run"]),
            ] {
                let specs = functions
                    .iter()
                    .find(|f| f.name == runner)
                    .unwrap_or_else(|| panic!("{runner} must be listed"));
                assert_eq!(method_names(specs), expected, "{runner}");

                let by_name = app
                    .function_app
                    .find_function_by_runner_name(runner)
                    .await?
                    .unwrap();
                assert_eq!(method_names(&by_name), expected, "{runner} by name");
            }

            let sandbox = app
                .runner_app
                .find_runner_by_name("SANDBOX")
                .await?
                .unwrap();
            let target = |using: &str| proto::jobworkerp::function::data::FunctionUsing {
                function_id: Some(proto::jobworkerp::function::data::FunctionId {
                    id: Some(
                        proto::jobworkerp::function::data::function_id::Id::RunnerId(
                            sandbox.id.unwrap(),
                        ),
                    ),
                }),
                using: Some(using.to_string()),
            };
            assert!(
                app.function_app
                    .find_function_by_using(&target("run_with_client"))
                    .await?
                    .is_none()
            );
            assert!(
                app.function_app
                    .find_function_by_using(&target("run"))
                    .await?
                    .is_some()
            );
            Ok(())
        })
    }

    #[test]
    fn streaming_only_method_is_enqueued_by_non_streaming_tool_calls() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let arguments = json!({
                "settings": {"vm": {"image": "python:3.12"}},
                "arguments": {"command": "echo", "args": ["hi"]}
            });
            // The streaming-only method must be accepted and enqueued. No worker
            // runs in the test app, so the accepted job times out while awaited.
            let error = app
                .function_app
                .call_function_for_llm(
                    Arc::new(HashMap::new()),
                    "SANDBOX",
                    arguments.as_object().cloned(),
                    1,
                )
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<JobWorkerError>(),
                    Some(JobWorkerError::TimeoutError(_))
                ),
                "{error:#}"
            );
            Ok(())
        })
    }

    #[test]
    fn function_result_stream_puts_the_collected_result_in_the_terminal_item() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let chunks = || {
                futures::stream::iter([
                    command_chunk("first ", None),
                    command_chunk("second", Some(0)),
                    proto::stream_error::normal_end_item(HashMap::new()),
                ])
                .boxed()
            };
            for mode in [ResultStreamMode::Collected, ResultStreamMode::Chunks] {
                let results: Vec<_> = app
                    .function_app
                    .process_job_result_to_stream(
                        "1".to_string(),
                        0,
                        None,
                        Some(chunks()),
                        Some("COMMAND".to_string()),
                        None,
                        mode,
                    )
                    .try_collect()
                    .await?;
                let terminal = results.last().unwrap();
                assert!(terminal.last_info.is_some());
                if mode == ResultStreamMode::Collected {
                    // Only the terminal item, carrying the collected result.
                    assert_eq!(results.len(), 1, "{results:?}");
                    let value: serde_json::Value = serde_json::from_str(&terminal.output)?;
                    assert_eq!(value["stdout"], json!("first second"), "{value}");
                } else {
                    assert_eq!(results.len(), 3, "{results:?}");
                    assert_eq!(terminal.output, "");
                }
            }
            Ok(())
        })
    }

    #[test]
    fn function_result_stream_collects_final_collected_and_keeps_failures() -> Result<()> {
        use proto::jobworkerp::data::ResultStatus;
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            let final_collected = {
                use prost::Message;
                jobworkerp_runner::jobworkerp::runner::CommandResult {
                    stdout: Some("aggregated".to_string()),
                    ..Default::default()
                }
                .encode_to_vec()
            };
            let results: Vec<_> = app
                .function_app
                .process_job_result_to_stream(
                    "1".to_string(),
                    0,
                    None,
                    Some(
                        futures::stream::iter([proto::jobworkerp::data::ResultOutputItem {
                            item: Some(
                                proto::jobworkerp::data::result_output_item::Item::FinalCollected(
                                    final_collected,
                                ),
                            ),
                        }])
                        .boxed(),
                    ),
                    Some("COMMAND".to_string()),
                    None,
                    ResultStreamMode::Collected,
                )
                .try_collect()
                .await?;
            let value: serde_json::Value = serde_json::from_str(&results.last().unwrap().output)?;
            assert_eq!(value["stdout"], json!("aggregated"));

            let results: Vec<_> = app
                .function_app
                .process_job_result_to_stream(
                    "1".to_string(),
                    0,
                    None,
                    Some(failed_end_stream(
                        proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
                    )),
                    Some("COMMAND".to_string()),
                    None,
                    ResultStreamMode::Collected,
                )
                .try_collect()
                .await?;
            let terminal = results.last().unwrap();
            assert_eq!(terminal.status, Some(ResultStatus::MaxRetry as i32));
            assert_eq!(terminal.error_message.as_deref(), Some("runner failed"));
            assert_eq!(terminal.output, "");
            Ok(())
        })
    }

    #[test]
    fn test_workflow_passthrough_when_input_key_exists() {
        let args =
            serde_json::Map::from_iter([("input".to_string(), json!("{\"owner\":\"foo\"}"))]);
        let result =
            transform_function_arguments_impl(RunnerType::Workflow, Some(args.clone())).unwrap();
        assert_eq!(result, args);
    }

    #[test]
    fn test_workflow_empty_args() {
        let args = serde_json::Map::new();
        let result = transform_function_arguments_impl(RunnerType::Workflow, Some(args)).unwrap();
        assert_eq!(result["input"].as_str().unwrap(), "{}");
    }

    #[test]
    fn test_workflow_none_args() {
        let result = transform_function_arguments_impl(RunnerType::Workflow, None);
        assert!(result.is_none());
    }

    #[test]
    fn test_other_runner_type_passthrough() {
        let args = serde_json::Map::from_iter([("key".to_string(), json!("value"))]);
        let result =
            transform_function_arguments_impl(RunnerType::Command, Some(args.clone())).unwrap();
        assert_eq!(result, args);
    }

    // Tests for structured {settings, arguments} format with Workflow
    #[test]
    fn test_workflow_with_structured_format() {
        let args = serde_json::Map::from_iter([
            ("settings".to_string(), json!({"timeout": 30})),
            (
                "arguments".to_string(),
                json!({"owner": "foo", "repo": "bar"}),
            ),
        ]);
        let result = transform_function_arguments_impl(RunnerType::Workflow, Some(args)).unwrap();
        // settings should be preserved
        assert!(result.contains_key("settings"));
        assert_eq!(result["settings"], json!({"timeout": 30}));
        // arguments should be wrapped into input
        assert!(result.contains_key("input"));
        let input_str = result["input"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        assert_eq!(parsed["owner"], "foo");
        assert_eq!(parsed["repo"], "bar");
        // No stale 'arguments' key
        assert!(!result.contains_key("arguments"));
    }

    #[test]
    fn test_workflow_with_structured_format_no_settings() {
        let args = serde_json::Map::from_iter([("arguments".to_string(), json!({"owner": "foo"}))]);
        let result = transform_function_arguments_impl(RunnerType::Workflow, Some(args)).unwrap();
        assert!(result.contains_key("input"));
        assert!(!result.contains_key("settings"));
        let input_str = result["input"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        assert_eq!(parsed["owner"], "foo");
    }

    // Tests for wrap_workflow_args_if_needed (gRPC direct path)
    #[test]
    fn test_wrap_workflow_args_flat() {
        let arg = json!({"owner": "foo", "repo": "bar"});
        let result = wrap_workflow_args_if_needed(RunnerType::Workflow, None, arg);
        assert!(result.is_object());
        let input_str = result["input"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        assert_eq!(parsed["owner"], "foo");
        assert_eq!(parsed["repo"], "bar");
    }

    #[test]
    fn test_wrap_workflow_args_already_has_input() {
        let arg = json!({"input": "{\"owner\":\"foo\"}"});
        let result = wrap_workflow_args_if_needed(RunnerType::Workflow, None, arg.clone());
        assert_eq!(result, arg);
    }

    #[test]
    fn test_wrap_workflow_args_non_workflow_passthrough() {
        let arg = json!({"key": "value"});
        let result = wrap_workflow_args_if_needed(RunnerType::Command, None, arg.clone());
        assert_eq!(result, arg);
    }

    #[test]
    fn test_wrap_workflow_args_empty_object() {
        let arg = json!({});
        let result = wrap_workflow_args_if_needed(RunnerType::Workflow, None, arg);
        assert_eq!(result["input"].as_str().unwrap(), "{}");
    }

    #[test]
    fn test_wrap_workflow_args_string_value() {
        let arg = json!("hello world");
        let result = wrap_workflow_args_if_needed(RunnerType::Workflow, None, arg);
        assert_eq!(result["input"].as_str().unwrap(), "hello world");
    }

    #[test]
    fn test_wrap_workflow_args_string_non_workflow_passthrough() {
        let arg = json!("hello world");
        let result = wrap_workflow_args_if_needed(RunnerType::Command, None, arg.clone());
        assert_eq!(result, arg);
    }

    #[test]
    fn test_wrap_workflow_args_create_method_passthrough() {
        // The WORKFLOW `create` method uses CreateWorkflowArgs (workflow_data/name),
        // not WorkflowRunArgs. transform_job_args must not wrap it into `input`, or the
        // create call loses its required fields.
        let arg = json!({"workflow_data": "{...}", "name": "wf"});
        let result =
            wrap_workflow_args_if_needed(RunnerType::Workflow, Some("create"), arg.clone());
        assert_eq!(
            result, arg,
            "create method args must reach protobuf conversion unwrapped"
        );
    }

    #[test]
    fn test_wrap_workflow_args_explicit_run_method_wrapped() {
        let arg = json!({"owner": "foo"});
        let result = wrap_workflow_args_if_needed(
            RunnerType::Workflow,
            Some(proto::DEFAULT_METHOD_NAME),
            arg,
        );
        assert!(
            result.get("input").and_then(|v| v.as_str()).is_some(),
            "run method args must be wrapped into 'input'"
        );
    }

    #[test]
    fn test_workflow_arguments_string_value() {
        // LLM may return arguments as a JSON string instead of an object.
        // The string is serialized as-is into the 'input' field (JSON-encoded string).
        let args = serde_json::Map::from_iter([(
            "arguments".to_string(),
            json!("{\"owner\":\"foo\",\"repo\":\"bar\"}"),
        )]);
        let result = transform_function_arguments_impl(RunnerType::Workflow, Some(args)).unwrap();
        assert!(result.contains_key("input"));
        let input_str = result["input"].as_str().unwrap();
        // The input contains the JSON string value (which itself is a JSON string)
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        // The parsed value is a string containing the original JSON
        assert!(parsed.is_string());
        let inner: serde_json::Value = serde_json::from_str(parsed.as_str().unwrap()).unwrap();
        assert_eq!(inner["owner"], "foo");
        assert_eq!(inner["repo"], "bar");
    }

    // The `prepare_worker_call_arguments` tests below pin the documented contract of
    // `FunctionService.Call` for worker names (`args_json` is the whole workflow
    // input). Callers rely on it as a boundary, so changing what they assert is a
    // breaking change.

    /// Exercise the shared WORKFLOW worker argument preparation for the default
    /// `run` method (using = None), as used by all worker enqueue paths.
    fn workflow_worker_path(args: serde_json::Map<String, serde_json::Value>) -> serde_json::Value {
        prepare_worker_call_arguments(RunnerType::Workflow, None, serde_json::Value::Object(args))
            .unwrap()
    }

    #[test]
    fn test_workflow_worker_wraps_flat_args_into_input() {
        // Worker tools advertise input at the top level; the whole payload is taken
        // verbatim as the workflow input.
        let args = serde_json::Map::from_iter([
            ("owner".to_string(), json!("foo")),
            ("repo".to_string(), json!("bar")),
        ]);
        let transformed = workflow_worker_path(args);
        let input = transformed.get("input").and_then(|v| v.as_str()).unwrap();
        let inner: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(inner["owner"], "foo");
        assert_eq!(inner["repo"], "bar");
    }

    #[test]
    fn test_workflow_worker_path_preserves_arguments_field_with_sibling() {
        // A WORKFLOW worker whose input schema has a top-level `arguments` object
        // field alongside other fields. Sending the payload as advertised must keep
        // every field, including the sibling `owner`.
        let args = serde_json::Map::from_iter([
            ("arguments".to_string(), json!({"x": 1})),
            ("owner".to_string(), json!("foo")),
        ]);
        let transformed = workflow_worker_path(args);
        let input = transformed.get("input").and_then(|v| v.as_str()).unwrap();
        let inner: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            inner["arguments"],
            json!({"x": 1}),
            "the worker's own 'arguments' field must be preserved inside input"
        );
        assert_eq!(
            inner["owner"], "foo",
            "the sibling field must not be dropped"
        );
    }

    #[test]
    fn test_workflow_worker_path_preserves_sole_arguments_field() {
        // A WORKFLOW worker whose input schema is a single `arguments` object field.
        // The client sends {"arguments": {...}} exactly as advertised; without legacy
        // unwrapping the `arguments` field survives inside the workflow input.
        let args = serde_json::Map::from_iter([("arguments".to_string(), json!({"x": 1}))]);
        let transformed = workflow_worker_path(args);
        let input = transformed.get("input").and_then(|v| v.as_str()).unwrap();
        let inner: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            inner,
            json!({"arguments": {"x": 1}}),
            "a sole 'arguments' field must survive verbatim, not be unwrapped"
        );
    }

    #[test]
    fn test_workflow_worker_path_preserves_own_input_field() {
        // A WORKFLOW worker whose input schema has a top-level `input` field of its
        // own. The whole payload must be wrapped as the workflow input — not mistaken
        // for an already-protobuf-wrapped value — so neither the worker's `input`
        // field nor its siblings are lost.
        let args = serde_json::Map::from_iter([
            ("input".to_string(), json!("foo")),
            ("other".to_string(), json!(1)),
        ]);
        let transformed = workflow_worker_path(args);
        let input = transformed.get("input").and_then(|v| v.as_str()).unwrap();
        let inner: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            inner,
            json!({"input": "foo", "other": 1}),
            "the worker's own 'input' field and siblings must be preserved inside the workflow input"
        );
    }

    #[test]
    fn test_workflow_worker_path_wrap_is_single_then_idempotent() {
        // The worker path wraps once; the downstream transform_job_args guard
        // (contains_key("input")) must then leave it unchanged (no double wrapping).
        let args = serde_json::Map::from_iter([("owner".to_string(), json!("foo"))]);
        let wrapped = workflow_worker_path(args);
        // Simulate the downstream idempotent re-wrap performed by transform_job_args.
        let rewrapped = wrap_workflow_args_if_needed(RunnerType::Workflow, None, wrapped.clone());
        assert_eq!(
            rewrapped, wrapped,
            "downstream re-wrap must be a no-op once the payload is already wrapped"
        );
    }

    #[test]
    fn test_prepare_worker_call_non_workflow_passes_through_verbatim() {
        // A non-WORKFLOW worker: the payload is left flat (no 'input' wrapping) and
        // taken verbatim, including any `arguments` field.
        let args = serde_json::Map::from_iter([
            ("arguments".to_string(), json!({"command": "date"})),
            ("name".to_string(), json!("x")),
        ]);
        let prepared = prepare_worker_call_arguments(
            RunnerType::Command,
            None,
            serde_json::Value::Object(args.clone()),
        )
        .unwrap();
        assert_eq!(prepared, serde_json::Value::Object(args));
    }

    #[test]
    fn test_prepare_worker_call_workflow_create_method_not_wrapped() {
        // A WORKFLOW worker invoked with the non-run `create` method uses
        // CreateWorkflowArgs (workflow_data/name), not WorkflowRunArgs. Its payload
        // must NOT be wrapped into `input`, or the downstream protobuf conversion
        // for create would fail to find its fields.
        let args = serde_json::Map::from_iter([
            ("workflow_data".to_string(), json!("{...}")),
            ("name".to_string(), json!("wf")),
        ]);
        let prepared = prepare_worker_call_arguments(
            RunnerType::Workflow,
            Some("create"),
            serde_json::Value::Object(args.clone()),
        )
        .unwrap();
        assert_eq!(
            prepared,
            serde_json::Value::Object(args),
            "create method args must be passed through verbatim, not wrapped into 'input'"
        );
    }

    #[test]
    fn test_prepare_worker_call_workflow_run_method_explicit_is_wrapped() {
        // Explicitly passing the default `run` method behaves like None: wrapped.
        let args = serde_json::Map::from_iter([("owner".to_string(), json!("foo"))]);
        let prepared = prepare_worker_call_arguments(
            RunnerType::Workflow,
            Some(proto::DEFAULT_METHOD_NAME),
            serde_json::Value::Object(args),
        )
        .unwrap();
        assert!(
            prepared.get("input").and_then(|v| v.as_str()).is_some(),
            "run method payload must be wrapped into 'input'"
        );
    }

    #[test]
    fn test_prepare_worker_call_workflow_run_rejects_non_object_non_string_args() {
        for args in [
            json!([1, 2]),
            json!(3),
            json!(true),
            serde_json::Value::Null,
        ] {
            let error = prepare_worker_call_arguments(RunnerType::Workflow, None, args.clone())
                .expect_err(&format!("{args} must be rejected"));
            assert!(
                matches!(
                    error.downcast_ref::<JobWorkerError>(),
                    Some(JobWorkerError::InvalidParameter(_))
                ),
                "{error:?}"
            );
        }
        // Only the workflow input of `run` has to be an object or a string.
        let args = json!([1, 2]);
        assert_eq!(
            prepare_worker_call_arguments(RunnerType::Command, None, args.clone()).unwrap(),
            args
        );
    }

    /// Regression test: Worker path must use transform_function_arguments_impl,
    /// not just wrap_workflow_args_if_needed.
    ///
    /// When LLM generates {"arguments": {"owner": "...", "repo": "...", "pull_number": 42}},
    /// transform_function_arguments_impl extracts the inner object from "arguments" key
    /// and wraps it into "input". Without this, wrap_workflow_args_if_needed would wrap
    /// the entire {"arguments": {...}} as-is, causing workflow input validation to fail
    /// because "owner" is not at the top level.
    #[test]
    fn test_workflow_arguments_key_must_be_unwrapped_by_transform() {
        let args = serde_json::Map::from_iter([(
            "arguments".to_string(),
            json!({"owner": "jobworkerp-rs", "repo": "jobworkerp-rs", "pull_number": 187}),
        )]);

        // transform_function_arguments_impl correctly unwraps "arguments" → "input"
        let transformed =
            transform_function_arguments_impl(RunnerType::Workflow, Some(args.clone())).unwrap();
        assert!(transformed.contains_key("input"));
        assert!(!transformed.contains_key("arguments"));
        let input_str = transformed["input"].as_str().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(input_str).unwrap();
        assert_eq!(parsed["owner"], "jobworkerp-rs");
        assert_eq!(parsed["pull_number"], 187);

        // wrap_workflow_args_if_needed does NOT unwrap "arguments" — it wraps everything
        let wrapped = wrap_workflow_args_if_needed(
            RunnerType::Workflow,
            None,
            serde_json::Value::Object(args),
        );
        let wrapped_input_str = wrapped["input"].as_str().unwrap();
        let wrapped_parsed: serde_json::Value = serde_json::from_str(wrapped_input_str).unwrap();
        // The "arguments" key is still present (this was the bug)
        assert!(
            wrapped_parsed.get("arguments").is_some(),
            "wrap_workflow_args_if_needed should NOT unwrap 'arguments' key — \
             that's why transform_function_arguments_impl must be called in worker path"
        );
    }
}
