use super::{
    expression::UseExpression,
    task::{NamedTimeouts, TaskExecutor},
};
use crate::modules::AppWrapperModule;
use crate::workflow::definition::{
    transform::{UseExpressionTransformer, UseJqAndTemplateTransformer},
    workflow::{self, Task, WorkflowSchema},
};
use crate::workflow::execute::checkpoint::CheckPointContext;
use crate::workflow::execute::checkpoint::repository::CheckPointRepositoryWithId;
use crate::workflow::execute::context::{
    self, TaskContext, WorkflowContext, WorkflowPosition, WorkflowStatus,
};
use crate::workflow::execute::task::ExecutionId;
use anyhow::Result;
use app::app::job::execute::JobExecutorWrapper;
use app::module::AppModule;
use async_stream::stream;
use command_utils::trace::Tracing;
use futures::{Stream, StreamExt};
use jobworkerp_base::APP_WORKER_NAME;
use opentelemetry::{
    Context,
    trace::{SpanRef, TraceContextExt},
};
use proto::jobworkerp::data::StorageType;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::{Mutex, RwLock};

#[derive(Debug, Clone)]
pub struct WorkflowExecutor {
    pub default_task_timeout: Option<std::time::Duration>,
    pub job_executors: Arc<JobExecutorWrapper>,
    pub workflow: Arc<WorkflowSchema>,
    pub workflow_context: Arc<RwLock<context::WorkflowContext>>,
    pub execution_id: Option<Arc<ExecutionId>>,
    pub metadata: Arc<HashMap<String, String>>,
    pub checkpoint_repository: Option<Arc<dyn CheckPointRepositoryWithId>>,
}
impl UseJqAndTemplateTransformer for WorkflowExecutor {}
impl UseExpressionTransformer for WorkflowExecutor {}
impl UseExpression for WorkflowExecutor {}
impl Tracing for WorkflowExecutor {}

const ROOT_TASK_NAME: &str = "ROOT";

impl WorkflowTracing for WorkflowExecutor {}

impl WorkflowExecutor {
    /// Position used for errors raised by the workflow itself rather than a task.
    fn root_position() -> WorkflowPosition {
        WorkflowPosition::new(vec![serde_json::json!(ROOT_TASK_NAME)])
    }

    // Initializes a new WorkflowExecutor instance; `checkpoint` is the state to resume from.
    #[allow(clippy::too_many_arguments)]
    pub async fn init(
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
        workflow: Arc<WorkflowSchema>,
        input: Arc<serde_json::Value>,
        execution_id: Option<ExecutionId>,
        context: Arc<serde_json::Value>,
        metadata: Arc<HashMap<String, String>>,
        checkpoint: Option<CheckPointContext>,
    ) -> Result<Self, Box<workflow::Error>> {
        let checkpoint_repository =
            Self::checkpoint_repository_for(&app_wrapper_module, &app_module, &workflow);
        let mut workflow_context = context::WorkflowContext::new(
            &workflow,
            input,
            context,
            checkpoint.as_ref().map(|cp| cp.position.clone()),
        );
        workflow_context.start_checkpoint = checkpoint.map(Arc::new);
        let workflow_context = Arc::new(RwLock::new(workflow_context));

        let job_executors = Arc::new(JobExecutorWrapper::new(app_module));
        // let checkpoint_epository = workflow.;
        Ok(Self {
            default_task_timeout: app_wrapper_module
                .config_module
                .workflow_config
                .task_default_timeout(),
            job_executors,
            workflow,
            workflow_context,
            execution_id: execution_id.map(Arc::new),
            metadata,
            checkpoint_repository,
        })
    }
    /// Where a run of `workflow` saves its checkpoints, or None when checkpointing is off.
    pub fn checkpoint_repository_for(
        app_wrapper_module: &AppWrapperModule,
        app_module: &AppModule,
        workflow: &WorkflowSchema,
    ) -> Option<Arc<dyn CheckPointRepositoryWithId>> {
        let workflow::CheckpointConfig { enabled, storage } = workflow.checkpointing.as_ref()?;
        if !*enabled {
            return None;
        }
        let repositories = &app_wrapper_module.repositories;
        match storage {
            Some(workflow::CheckpointConfigStorage::Redis)
                if app_module.config_module.storage_type() == StorageType::Scalable =>
            {
                repositories.redis_checkpoint_repository.clone()
            }
            _ => Some(repositories.memory_checkpoint_repository.clone()),
        }
    }

    /// Binds the run to the worker settings it runs under: Liquid templates read the
    /// keys of `settings_context` over same-named task input keys, and the run records
    /// `checkpoint_owner` in its checkpoints. Pass only values from the worker settings,
    /// never from the caller.
    pub async fn bind_worker_settings(
        &self,
        settings_context: Option<&serde_json::Value>,
        checkpoint_owner: Option<Arc<str>>,
    ) {
        let mut workflow_context = self.workflow_context.write().await;
        workflow_context.settings_context_keys = Arc::new(
            settings_context
                .and_then(|context| context.as_object())
                .map(|context| context.keys().cloned().collect())
                .unwrap_or_default(),
        );
        workflow_context.checkpoint_owner = checkpoint_owner;
    }

    /// Executes the workflow and returns WorkflowStreamEvent for external streaming.
    ///
    /// This function sets the workflow status to running, validates the input schema,
    /// transforms the input, executes the tasks, and provides a stream of workflow events
    /// including StreamingJobStarted events for LLM streaming subscription.
    ///
    /// # Arguments
    /// * `cx` - OpenTelemetry context for tracing
    /// * `emit_streaming_data` - If true, emit StreamingData events for real-time LLM output (ag-ui-front).
    ///   If false, skip StreamingData events for memory efficiency (backend execution).
    ///
    /// # Returns
    /// A `Stream<Item = Result<WorkflowStreamEvent>>` containing workflow events
    /// including job/task start and completion events.
    pub fn execute_workflow_with_events(
        &self,
        cx: Arc<opentelemetry::Context>,
        emit_streaming_data: bool,
    ) -> impl Stream<Item = Result<context::WorkflowStreamEvent, Box<workflow::Error>>> + 'static
    {
        let initial_wfc = self.workflow_context.clone();
        let workflow = self.workflow.clone();
        let job_executors = self.job_executors.clone();
        let cxc = cx.clone();
        let metadata = self.metadata.clone();
        let execution_id = self.execution_id.clone();
        let default_task_timeout = self.default_task_timeout;
        let checkpoint_repository = self.checkpoint_repository.clone();
        let emit_streaming_data_flag = emit_streaming_data;
        let named_timeouts: Arc<NamedTimeouts> = Arc::new(
            workflow
                .use_
                .as_ref()
                .map(|components| components.timeouts.clone())
                .unwrap_or_default(),
        );

        stream! {
            // Set workflow to running status
            {
                let mut lock = initial_wfc.write().await;
                lock.status = WorkflowStatus::Running;
            }
            let span =
                Self::start_child_otel_span(&cxc, APP_WORKER_NAME, "execute_workflow".to_string());
            let ccx = Context::current_with_span(span);
            let span = ccx.span();
            let ccx = Arc::new(ccx.clone());
            tracing::debug!(
                "Executing workflow: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );
            // Checkpointing needs an execution id and a repository; without them the
            // run starts from the beginning.
            let cp_task_context = if execution_id.is_some() && checkpoint_repository.is_some() {
                initial_wfc
                    .write()
                    .await
                    .restore_start_checkpoint()
                    .map(|(task, _)| task)
            } else {
                None
            };

            tracing::debug!(
                "Workflow context initialized: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );
            let input = {
                let lock = initial_wfc.read().await;
                // Record workflow metadata and input
                Self::record_workflow_metadata(&span, &workflow, &lock.id.to_string());
                Self::record_workflow_input(&span, &lock.input);
                lock.input.clone()
            };

            let workflow_input = workflow.input.as_ref();

            let input_with_defaults = if let Some(schema) =
                workflow_input.and_then(|input| input.schema.as_ref())
            {
                if let Some(schema_doc) = schema.json_schema() {
                    // First, validate the input
                    match jsonschema::validate(schema_doc, &input).map_err(|e| {
                        anyhow::anyhow!("Failed to validate workflow input schema: {:#?}", e)
                    }) {
                        Ok(_) => {}
                        Err(e) => {
                            tracing::error!(error = ?e, "Failed to validate workflow input schema");
                            let mut wf = initial_wfc.write().await;
                            wf.status = WorkflowStatus::Faulted;
                            let error_output =
                                Arc::new(serde_json::json!({"error": e.to_string()}));
                            Self::record_workflow_output(&span, &error_output, &wf.status);
                            wf.output = Some(error_output.clone());
                            drop(wf);
                            yield Err(workflow::errors::ErrorFactory::new().validation(
                                format!("Workflow input validation failed: {}", e),
                                Some(Self::root_position().as_error_instance()),
                                Some(e.to_string()),
                            ));
                            return;
                        }
                    }

                    // After validation, apply default values from schema
                    match Self::apply_schema_defaults((*input).clone(), schema_doc) {
                        Ok(merged) => {
                            tracing::debug!("Schema defaults applied successfully");
                            let input_with_defaults = Arc::new(merged);
                            // Update workflow_context.input with defaults applied
                            // This ensures defaults are reflected in checkpoint saves
                            initial_wfc.write().await.input = input_with_defaults.clone();
                            input_with_defaults
                        }
                        Err(e) => {
                            // Log warning and continue with original input
                            // Schema validation already passed, so input is valid
                            tracing::warn!(
                                "Failed to apply schema defaults, continuing with original input: {:#?}",
                                e
                            );
                            input.clone()
                        }
                    }
                } else {
                    input.clone()
                }
            } else {
                input.clone()
            };
            tracing::debug!(
                "Workflow input validated and defaults applied: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );

            let mut task_context = cp_task_context.unwrap_or(TaskContext::new(
                None,
                input_with_defaults.clone(),
                Arc::new(Mutex::new(Default::default())),
            ));

            let wfr = initial_wfc.read().await;
            let expression_result =
                WorkflowExecutor::expression(&wfr, Arc::new(task_context.clone())).await;
            drop(wfr);

            let expression = match expression_result {
                Ok(e) => e,
                Err(mut e) => {
                    tracing::error!(error = ?e, "Failed to create expression");
                    let mut wf = initial_wfc.write().await;
                    wf.status = WorkflowStatus::Faulted;
                    let error_output = Arc::new(serde_json::json!({"error": e.to_string()}));
                    Self::record_workflow_output(&span, &error_output, &wf.status);
                    wf.output = Some(error_output.clone());
                    drop(wf);
                    // Keep the original error type; only attribute it to the root.
                    e.position(&Self::root_position());
                    yield Err(e);
                    return;
                }
            };
            tracing::debug!(
                "Expression created for workflow: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );

            // Transform input (using input with defaults applied)
            let transformed_input = if let Some(from) =
                workflow_input.and_then(|input| input.from.as_ref())
            {
                match WorkflowExecutor::transform_input(input_with_defaults.clone(), from, &expression) {
                    Ok(v) => v,
                    Err(mut e) => {
                        tracing::error!(error = ?e, "Failed to transform input");
                        let mut wf = initial_wfc.write().await;
                        wf.status = WorkflowStatus::Faulted;
                        let error_output = Arc::new(serde_json::json!({"error": e.to_string()}));
                        Self::record_workflow_output(&span, &error_output, &wf.status);
                        wf.output = Some(error_output.clone());
                        drop(wf);
                        // Keep the original (expression) error type; only attribute it to the root.
                        e.position(&Self::root_position());
                        yield Err(e);
                        return;
                    }
                }
            } else {
                input_with_defaults.clone()
            };
            task_context.set_input(transformed_input);


            tracing::debug!(
                "Input transformed for workflow: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );
            // run workflow tasks as do_task
            let task_executor = TaskExecutor::new(
                initial_wfc.clone(),
                default_task_timeout,
                named_timeouts,
                job_executors,
                checkpoint_repository.clone(),
                ROOT_TASK_NAME,
                Arc::new(Task::DoTask(workflow.create_do_task(metadata.clone()))),
                metadata.clone(),
                emit_streaming_data_flag,
            );
            let mut task_stream = task_executor
                .execute(ccx, Arc::new(task_context), execution_id.clone())
                .await;

            tracing::debug!(
                "Task stream created for workflow: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );
            while let Some(tc_result) = task_stream.next().await {
                match tc_result {
                    Ok(event) => {
                        // Extract context from completed events for workflow context update
                        if let Some(tc) = event.context() {
                            // Update workflow context
                            let mut wf = initial_wfc.write().await;
                            wf.output = Some(tc.output.clone());
                            wf.position = tc.position.read().await.clone();
                            drop(wf);
                            tracing::debug!(
                                "Task executed: {}, id={}, position={}",
                                workflow.document.name.as_str(),
                                initial_wfc.read().await.id.to_string(),
                                tc.position.read().await
                            );
                        }
                        // Yield all events (including start events)
                        yield Ok(event);
                    }
                    Err(e) => {
                        tracing::debug!("Failed to execute task list: {:#?}", e);
                        let mut wf = initial_wfc.write().await;
                        wf.status = WorkflowStatus::Faulted;
                        let error_output = Arc::new(serde_json::json!({"error": e.to_string()}));
                        Self::record_workflow_output(&span, &error_output, &wf.status);
                        wf.output = Some(error_output);
                        drop(wf);
                        Self::record_error(&span, &e.to_string());
                        yield Err(e);
                        // Drain the rest of the task stream WITHOUT yielding
                        // anything further and WITHOUT touching the workflow
                        // context. This keeps the persisted faulted output
                        // intact (a late TaskCompleted from e.g. a parallel
                        // for-task's cleanup chain would otherwise overwrite
                        // it), while still polling the inner stream to
                        // completion so that JoinSet-based cleanup such as
                        // for.rs's final_stream chain — which awaits all
                        // spawned iterations via join_next — actually runs.
                        // Returning early here would detach those spawns.
                        while task_stream.next().await.is_some() {}
                        return;
                    }
                }
            }

            // Process final task context for output transformation
            let lock = initial_wfc.read().await;
            if lock.status == WorkflowStatus::Running {
                drop(lock);

                // Transform output if specified
                if let Some(output) = workflow.output.as_ref()
                    && let Some(as_) = output.as_.as_ref() {
                        let wfr = initial_wfc.read().await;
                        // Build TaskContext with correct $input and $output for workflow output transform
                        let last_output = wfr
                            .output
                            .clone()
                            .unwrap_or_else(|| Arc::new(serde_json::Value::Null));
                        let context_vars = wfr.context_variables.clone();
                        let mut task_context = TaskContext::new(
                            None,
                            wfr.input.clone(), // $input = workflow input
                            context_vars,      // include exported variables
                        );
                        task_context.output = last_output; // $output = last task's output

                        let expression_result =
                            WorkflowExecutor::expression(&wfr, Arc::new(task_context)).await;
                        drop(wfr);

                        if let Ok(expression) = expression_result {
                            let mut lock = initial_wfc.write().await;
                            if let Some(output_value) = lock.output.clone() {
                                match WorkflowExecutor::transform_output(
                                    output_value,
                                    as_,
                                    &expression,
                                ) {
                                    Ok(transformed_output) => {
                                        lock.output = Some(transformed_output);
                                    }
                                    Err(e) => {
                                        tracing::debug!("Failed to transform output: {:#?}", e);
                                        lock.status = WorkflowStatus::Faulted;
                                        let error_output =
                                            Arc::new(serde_json::json!({"error": e.to_string()}));
                                        Self::record_workflow_output(
                                            &span,
                                            &error_output,
                                            &lock.status,
                                        );
                                        lock.output = Some(error_output);
                                    }
                                }
                            }
                        }
                    }
                tracing::debug!(
                    "Final output transformed for workflow: {}, id={}",
                    workflow.document.name.as_str(),
                    initial_wfc.read().await.id.to_string()
                );

                let mut lock = initial_wfc.write().await;
                // Mark workflow as completed if it's still running
                if lock.status == WorkflowStatus::Running {
                    lock.status = WorkflowStatus::Completed;
                }

                // Record final output
                if let Some(output) = lock.output.as_ref() {
                    Self::record_workflow_output(&span, output, &lock.status);
                }
                drop(lock);
            } else if lock.status == WorkflowStatus::Waiting {
                // HITL: Workflow suspended for user input
                tracing::info!(
                    "Workflow suspended for user input: id={}, doc={:?}",
                    lock.id,
                    lock.document.name
                );

                // Record output at suspension point
                if let Some(output) = lock.output.as_ref() {
                    Self::record_workflow_output(&span, output, &lock.status);
                }
                drop(lock);

                // Exit without further processing (no RUN_FINISHED)
                tracing::debug!("Workflow execution paused, exiting early");
                return;
            } else {
                drop(lock);
            }

            tracing::debug!(
                "Workflow execution completed: {}, id={}",
                workflow.document.name.as_str(),
                initial_wfc.read().await.id.to_string()
            );

            // Log workflow status
            let lock = initial_wfc.read().await;
            match lock.status {
                WorkflowStatus::Completed | WorkflowStatus::Running => {
                    tracing::info!(
                        "Workflow completed: id={}, doc={:#?}",
                        &lock.id,
                        &lock.document
                    );
                }
                WorkflowStatus::Faulted => {
                    tracing::error!(
                        "Workflow faulted: id={}, doc={:#?}",
                        lock.id,
                        lock.document
                    );
                }
                WorkflowStatus::Cancelled => {
                    tracing::warn!(
                        "Workflow canceled: id={}, doc={:#?}",
                        lock.id,
                        lock.document
                    );
                }
                WorkflowStatus::Pending | WorkflowStatus::Waiting => {
                    tracing::warn!(
                        "Workflow ended in pending/waiting state: id={}, doc={:#?}",
                        lock.id,
                        lock.document
                    );

                }
            }
        }
    }

    /// Executes the workflow.
    ///
    /// This function sets the workflow status to running, validates the input schema,
    /// transforms the input, executes the tasks, and provides a stream of workflow contexts
    /// updated after each task execution.
    ///
    /// # Returns
    /// A `Stream<Item = Result<Arc<RwLock<WorkflowContext>>>>` containing the updated workflow context
    /// after each task execution.
    pub fn execute_workflow(
        &self,
        cx: Arc<opentelemetry::Context>,
    ) -> impl Stream<Item = Result<Arc<WorkflowContext>, Box<workflow::Error>>> + 'static {
        let initial_wfc = self.workflow_context.clone();
        // Backend execution doesn't need StreamingData events
        let event_stream = self.execute_workflow_with_events(cx, false);

        stream! {
            let mut event_stream = std::pin::pin!(event_stream);
            // Track whether final context was already yielded to avoid duplicate yields
            let mut yielded_final = false;

            while let Some(result) = event_stream.next().await {
                match result {
                    Ok(event) => {
                        // ForItemFailed is a per-iteration failure inside a
                        // for-task. Surface it without mutating the persisted
                        // workflow output: clone the current snapshot and stamp
                        // the error_payload as this event's output, but never
                        // write that payload back into initial_wfc.
                        if let crate::workflow::execute::context::WorkflowStreamEvent::ForItemFailed { position, error_payload, .. } = &event {
                            let wf = initial_wfc.read().await;
                            let mut res = (*wf).clone();
                            drop(wf);
                            if !position.is_empty()
                                && let Ok(pos) = WorkflowPosition::parse(position) {
                                    res.position = pos;
                                }
                            res.output = Some(Arc::new(error_payload.clone()));
                            yield Ok(Arc::new(res));
                            continue;
                        }
                        // Only yield completed events as WorkflowContext
                        let has_context = event.context().is_some();
                        if has_context {
                            let wf = initial_wfc.read().await;
                            let status = wf.status.clone();
                            let mut res = (*wf).clone();
                            drop(wf);

                            // Apply event's position to the context
                            let event_position = event.position();
                            if !event_position.is_empty()
                                && let Ok(pos) = WorkflowPosition::parse(event_position) {
                                    res.position = pos;
                                }

                            // Mark as final if this is a terminal state
                            if matches!(
                                status,
                                WorkflowStatus::Completed
                                    | WorkflowStatus::Waiting
                                    | WorkflowStatus::Faulted
                                    | WorkflowStatus::Cancelled
                            ) {
                                yielded_final = true;
                            }
                            yield Ok(Arc::new(res));
                        }
                        // Start events are ignored for backward compatibility
                    }
                    Err(e) => {
                        // Error occurred - WorkflowContext already has Faulted status and error in output
                        // (set by execute_workflow_with_events before yielding Err)
                        // First yield the faulted context to preserve workflow information (id, position, etc.)
                        let wf = initial_wfc.read().await;
                        let mut res = (*wf).clone();
                        drop(wf);

                        // Apply error's instance (position info) to the context
                        if let Some(ref instance) = e.instance
                            && let Ok(pos) = WorkflowPosition::parse(instance) {
                                res.position = pos;
                            }

                        yield Ok(Arc::new(res));
                        // Then propagate the error so callers can detect it via is_err()
                        yield Err(e);
                        return;
                    }
                }
            }
            // Yield final context after stream ends only if not already yielded
            if !yielded_final {
                let wf = initial_wfc.read().await;
                if matches!(
                    wf.status,
                    WorkflowStatus::Completed
                        | WorkflowStatus::Waiting
                        | WorkflowStatus::Faulted
                        | WorkflowStatus::Cancelled
                ) {
                    let res = Arc::new((*wf).clone());
                    drop(wf);
                    yield Ok(res);
                }
            }
        }
    }

    /// Cancels the workflow if it is running, pending, or waiting.
    ///
    /// This function sets the workflow status to `Cancelled` and logs the cancellation.
    pub async fn cancel(&self) {
        // Flipping the status to Cancelled stops new child jobs; closing the
        // root scope below covers enqueues already past that check.
        let (workflow_id, root_scope) = {
            let mut lock = self.workflow_context.write().await;
            if lock.status == WorkflowStatus::Running
                || lock.status == WorkflowStatus::Pending
                || lock.status == WorkflowStatus::Waiting
            {
                lock.status = WorkflowStatus::Cancelled;
            }
            (lock.id, lock.child_job_scope.clone())
        };
        tracing::info!(
            "Cancel workflow: {}, id={}",
            self.workflow.document.name.to_string(),
            workflow_id,
        );

        // Actively cancel every in-flight child job, including ones whose
        // awaiting future was already dropped, so heavy child runners stop
        // promptly. `delete_job` routes to `cancel_job` -> broadcast, which for
        // a nested WORKFLOW child triggers that child's own cancellation and
        // recurses down the tree.
        super::task::cancel_child_jobs(&self.job_executors, &root_scope, "workflow cancel").await;
    }

    /// Apply default values from JSON Schema to input.
    ///
    /// This function recursively merges default values defined in the schema
    /// into the input JSON value. User-provided values take precedence over defaults.
    ///
    /// # Arguments
    /// * `input` - The input JSON value to merge defaults into
    /// * `schema` - The JSON Schema containing default value definitions
    ///
    /// # Returns
    /// A new JSON value with defaults applied, or an error if the operation fails
    fn apply_schema_defaults(
        input: serde_json::Value,
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, anyhow::Error> {
        // Only process object inputs
        let mut input_obj = match input {
            serde_json::Value::Object(obj) => obj,
            other => return Ok(other),
        };

        let properties = match schema.get("properties").and_then(|p| p.as_object()) {
            Some(props) => props,
            None => return Ok(serde_json::Value::Object(input_obj)),
        };

        // Process each property in the schema
        for (key, prop_schema) in properties.iter() {
            if let Some(input_val) = input_obj.get_mut(key) {
                // Value exists in input - check if it's a nested object
                if input_val.is_object() && prop_schema.get("properties").is_some() {
                    // Recursively apply defaults to nested object
                    *input_val = Self::apply_schema_defaults(input_val.clone(), prop_schema)?;
                }
            } else {
                // Value doesn't exist - apply default if available
                if let Some(default_val) = prop_schema.get("default") {
                    input_obj.insert(key.clone(), default_val.clone());
                }
            }
        }

        Ok(serde_json::Value::Object(input_obj))
    }
}

pub trait WorkflowTracing {
    /// Records workflow input to the current span using OpenTelemetry semantic conventions
    fn record_workflow_input(span: &SpanRef, input: &serde_json::Value) {
        // Record input as pretty-printed JSON - Jaeger will parse and display it nicely
        let input_str = serde_json::to_string_pretty(input).unwrap_or_else(|_| input.to_string());
        span.set_attribute(opentelemetry::KeyValue::new(
            "input.value",
            input_str.clone(),
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "input.size",
            input_str.len() as i64,
        ));

        // Record type information and actual values for filtering and debugging
        match input {
            serde_json::Value::Object(obj) => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "object"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "input.object.key_count",
                    obj.len() as i64,
                ));

                // Record object keys for better debugging
                let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
                if !keys.is_empty() {
                    span.set_attribute(opentelemetry::KeyValue::new(
                        "input.object.keys",
                        format!("{keys:?}"),
                    ));
                }
            }
            serde_json::Value::Array(arr) => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "array"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "input.array.length",
                    arr.len() as i64,
                ));
            }
            serde_json::Value::String(s) => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "string"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "input.string.value",
                    s.clone(),
                ));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "input.string.length",
                    s.len() as i64,
                ));
            }
            serde_json::Value::Number(n) => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "number"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "input.number.value",
                    n.to_string(),
                ));
            }
            serde_json::Value::Bool(b) => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "boolean"));
                span.set_attribute(opentelemetry::KeyValue::new("input.boolean.value", *b));
            }
            serde_json::Value::Null => {
                span.set_attribute(opentelemetry::KeyValue::new("input.type", "null"));
                span.set_attribute(opentelemetry::KeyValue::new("input.null.value", "null"));
            }
        }
    }

    /// Records workflow output to the current span using OpenTelemetry semantic conventions
    fn record_workflow_output(span: &SpanRef, output: &serde_json::Value, status: &WorkflowStatus) {
        // Record output as pretty-printed JSON - Jaeger will parse and display it nicely
        let output_str =
            serde_json::to_string_pretty(output).unwrap_or_else(|_| output.to_string());
        span.set_attribute(opentelemetry::KeyValue::new(
            "output.value",
            output_str.clone(),
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "output.size",
            output_str.len() as i64,
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "operation.status",
            format!("{status:?}"),
        ));

        // Set span status based on workflow status
        match status {
            WorkflowStatus::Completed => {
                span.set_attribute(opentelemetry::KeyValue::new("otel.status_code", "OK"));
            }
            WorkflowStatus::Faulted | WorkflowStatus::Cancelled => {
                span.set_attribute(opentelemetry::KeyValue::new("otel.status_code", "ERROR"));
                span.set_attribute(opentelemetry::KeyValue::new("error", true));
            }
            _ => {
                span.set_attribute(opentelemetry::KeyValue::new("otel.status_code", "UNSET"));
            }
        }

        // Record basic type information for filtering and metrics
        match output {
            serde_json::Value::Object(obj) => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "object"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "output.object.key_count",
                    obj.len() as i64,
                ));

                // Record object keys for better debugging
                let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
                if !keys.is_empty() {
                    span.set_attribute(opentelemetry::KeyValue::new(
                        "output.object.keys",
                        format!("{keys:?}"),
                    ));
                }

                // Handle error outputs with standard error attributes
                if obj.contains_key("error") {
                    span.set_attribute(opentelemetry::KeyValue::new("error", true));
                    span.set_attribute(opentelemetry::KeyValue::new("otel.status_code", "ERROR"));
                    if let Some(error_msg) = obj.get("error") {
                        span.set_attribute(opentelemetry::KeyValue::new(
                            "error.type",
                            "workflow_execution_error",
                        ));
                        span.set_attribute(opentelemetry::KeyValue::new(
                            "error.message",
                            error_msg.to_string(),
                        ));
                        span.set_attribute(opentelemetry::KeyValue::new(
                            "otel.status_description",
                            error_msg.to_string(),
                        ));
                    }
                }
            }
            serde_json::Value::Array(arr) => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "array"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "output.array.length",
                    arr.len() as i64,
                ));
            }
            serde_json::Value::String(s) => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "string"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "output.string.value",
                    s.clone(),
                ));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "output.string.length",
                    s.len() as i64,
                ));
            }
            serde_json::Value::Number(n) => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "number"));
                span.set_attribute(opentelemetry::KeyValue::new(
                    "output.number.value",
                    n.to_string(),
                ));
            }
            serde_json::Value::Bool(b) => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "boolean"));
                span.set_attribute(opentelemetry::KeyValue::new("output.boolean.value", *b));
            }
            serde_json::Value::Null => {
                span.set_attribute(opentelemetry::KeyValue::new("output.type", "null"));
                span.set_attribute(opentelemetry::KeyValue::new("output.null.value", "null"));
            }
        }
    }

    /// Records workflow metadata to the current span
    fn record_workflow_metadata(span: &SpanRef, workflow: &WorkflowSchema, workflow_id: &str) {
        span.set_attribute(opentelemetry::KeyValue::new(
            "service.name",
            workflow.document.name.to_string(),
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "service.version",
            workflow.document.version.to_string(),
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "operation.id",
            workflow_id.to_string(),
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "operation.task_count",
            workflow.do_.0.len() as i64,
        ));

        span.set_attribute(opentelemetry::KeyValue::new(
            "service.operation",
            "workflow_execution",
        ));
        span.set_attribute(opentelemetry::KeyValue::new(
            "component",
            "workflow_executor",
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modules::test::create_test_app_wrapper_module;
    use crate::workflow::definition::{
        WorkflowLoader,
        workflow::{
            CheckpointConfig, CheckpointConfigStorage, Document, FlowDirective, FlowDirectiveEnum,
            Input, Output, OutputAs, SetTask, Task, TaskList, WorkflowName, WorkflowSchema,
            WorkflowVersion,
        },
    };
    use crate::workflow::execute::task::TaskExecutorTrait;

    use app::module::test::create_hybrid_test_app;
    use futures::{StreamExt, pin_mut};
    use std::collections::HashMap;
    use std::str::FromStr;
    use std::sync::Arc;

    async fn collect_workflow_contexts(
        workflow_stream: impl Stream<
            Item = std::result::Result<Arc<WorkflowContext>, Box<workflow::Error>>,
        >,
    ) -> Vec<Arc<WorkflowContext>> {
        workflow_stream
            .map(|result| result.expect("Workflow stream should succeed"))
            .collect()
            .await
    }

    fn create_test_workflow() -> WorkflowSchema {
        let task_map_list = {
            let mut map1 = HashMap::new();
            map1.insert(
                "task1".to_string(),
                Task::SetTask(SetTask {
                    set: serde_json::Map::new(),
                    export: None,
                    if_: None,
                    input: None,
                    metadata: serde_json::Map::new(),
                    output: None,
                    then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                    timeout: None,
                    checkpoint: false,
                }),
            );
            let mut map2 = HashMap::new();
            map2.insert(
                "task2".to_string(),
                Task::SetTask(SetTask {
                    set: serde_json::Map::new(),
                    export: None,
                    if_: None,
                    input: None,
                    metadata: serde_json::Map::new(),
                    output: None,
                    then: Some(FlowDirective::Variant0(FlowDirectiveEnum::End)),
                    timeout: None,
                    checkpoint: false,
                }),
            );
            vec![map1, map2]
        };
        let task_list = TaskList(task_map_list);

        WorkflowSchema {
            checkpointing: None,
            document: Document {
                name: WorkflowName::from_str("test-workflow").unwrap(),
                version: WorkflowVersion::from_str("1.0.0").unwrap(),
                metadata: serde_json::Map::new(),
                ..Default::default()
            },
            input: Some(Input {
                schema: None,
                from: None,
            }),
            output: Some(Output {
                as_: None,
                schema: None,
            }),
            do_: task_list,
            timeout: None,
            use_: None,
        }
    }

    #[test]
    fn test_apply_schema_defaults() {
        // Test case 1: Apply defaults to empty input
        let schema = serde_json::json!({
            "properties": {
                "max_iterations": {
                    "type": "integer",
                    "default": 5
                },
                "target_score": {
                    "type": "number",
                    "default": 0.85
                },
                "query": {
                    "type": "string"
                }
            }
        });

        let input = serde_json::json!({
            "query": "test query"
        });

        let result = WorkflowExecutor::apply_schema_defaults(input.clone(), &schema).unwrap();
        assert_eq!(result.get("query").unwrap(), "test query");
        assert_eq!(result.get("max_iterations").unwrap(), 5);
        assert_eq!(result.get("target_score").unwrap(), 0.85);

        // Test case 2: User-provided values should not be overwritten
        let input_with_values = serde_json::json!({
            "query": "test query",
            "max_iterations": 10
        });

        let result2 =
            WorkflowExecutor::apply_schema_defaults(input_with_values.clone(), &schema).unwrap();
        assert_eq!(result2.get("query").unwrap(), "test query");
        assert_eq!(result2.get("max_iterations").unwrap(), 10); // User value preserved
        assert_eq!(result2.get("target_score").unwrap(), 0.85); // Default applied

        // Test case 3: Nested objects
        let nested_schema = serde_json::json!({
            "properties": {
                "config": {
                    "type": "object",
                    "properties": {
                        "timeout": {
                            "type": "integer",
                            "default": 30
                        },
                        "retries": {
                            "type": "integer",
                            "default": 3
                        }
                    }
                },
                "name": {
                    "type": "string",
                    "default": "default-name"
                }
            }
        });

        let nested_input = serde_json::json!({
            "config": {
                "timeout": 60
            }
        });

        let result3 =
            WorkflowExecutor::apply_schema_defaults(nested_input.clone(), &nested_schema).unwrap();
        assert_eq!(result3.get("name").unwrap(), "default-name");
        let config = result3.get("config").unwrap().as_object().unwrap();
        assert_eq!(config.get("timeout").unwrap(), 60); // User value
        assert_eq!(config.get("retries").unwrap(), 3); // Default applied

        // Test case 4: Non-object input should pass through
        let non_object_input = serde_json::json!("string value");
        let result4 =
            WorkflowExecutor::apply_schema_defaults(non_object_input.clone(), &schema).unwrap();
        assert_eq!(result4, "string value");
    }

    #[test]
    fn test_execute_workflow() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));

            let workflow = create_test_workflow();
            let input = Arc::new(serde_json::json!({"test": "input"}));
            let context = Arc::new(serde_json::json!({}));

            let executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                Arc::new(workflow.clone()),
                input.clone(),
                None,
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_wfc = None;
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc = Some(wfc);
                    }
                    Err(_) => {
                        final_wfc = None;
                        break;
                    }
                }
            }

            assert!(final_wfc.is_some());
            let wfc = final_wfc.unwrap();
            assert_eq!(wfc.status, WorkflowStatus::Completed);
        })
    }

    /// Runs a workflow built from `input_spec` (the document's `input` block)
    /// around a trivial task and returns the first error it yields.
    async fn first_workflow_error(
        input_spec: serde_json::Value,
        input: serde_json::Value,
    ) -> Option<Box<workflow::Error>> {
        let workflow = serde_json::from_value::<WorkflowSchema>(serde_json::json!({
            "document": {
                "dsl": "1.0.0",
                "namespace": "test",
                "name": "input-error-test",
                "version": "1.0.0"
            },
            "input": input_spec,
            "do": [ { "noop": { "set": { "done": true } } } ]
        }))
        .expect("valid workflow");
        let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
        let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
        let executor = WorkflowExecutor::init(
            app_wrapper_module,
            app_module,
            Arc::new(workflow),
            Arc::new(input),
            None,
            Arc::new(serde_json::json!({})),
            Arc::new(HashMap::new()),
            None,
        )
        .await
        .unwrap();
        let workflow_stream =
            executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
        pin_mut!(workflow_stream);
        while let Some(event) = workflow_stream.next().await {
            if let Err(e) = event {
                return Some(e);
            }
        }
        None
    }

    fn root_instance() -> String {
        WorkflowExecutor::root_position().as_error_instance()
    }

    #[test]
    fn workflow_input_schema_violation_is_a_validation_error() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let err = first_workflow_error(
                serde_json::json!({ "schema": { "format": "json", "document": {
                    "type": "object", "required": ["name"]
                } } }),
                serde_json::json!({}),
            )
            .await
            .expect("input schema must reject {}");
            assert_eq!(
                err.type_.0,
                workflow::errors::StandardErrorType::Validation.uri(),
                "{err:?}"
            );
            assert_eq!(err.instance.as_deref(), Some(root_instance().as_str()));
        })
    }

    #[test]
    fn workflow_input_transform_failure_keeps_the_expression_type() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let err = first_workflow_error(
                serde_json::json!({ "from": "${ .a | invalid( }" }),
                serde_json::json!({}),
            )
            .await
            .expect("input transform must fail");
            assert_eq!(
                err.type_.0,
                workflow::errors::StandardErrorType::Expression.uri(),
                "{err:?}"
            );
            assert_eq!(err.instance.as_deref(), Some(root_instance().as_str()));
        })
    }

    #[test]
    fn test_cancel_workflow() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow = create_test_workflow();
            let input = Arc::new(serde_json::json!({"test": "input"}));
            let context = Arc::new(serde_json::json!({}));

            let executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                Arc::new(workflow.clone()),
                input.clone(),
                None,
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            executor.workflow_context.write().await.status = WorkflowStatus::Running;

            executor.cancel().await;

            let status = executor.workflow_context.read().await.status.clone();
            assert_eq!(status, WorkflowStatus::Cancelled);
        })
    }

    #[test]
    fn test_cancel_deletes_running_child_jobs() {
        use infra::infra::job::status::JobProcessingStatusRepository;
        use proto::jobworkerp::data::{JobId, JobProcessingStatus};

        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            // rdb_chan (memory chan + SQLite) so the test runs without Redis,
            // matching the Memory environment the cancellation issue targets.
            let app_module = Arc::new(
                app::module::test::create_rdb_chan_test_app(false, false)
                    .await
                    .unwrap(),
            );
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow = create_test_workflow();
            let input = Arc::new(serde_json::json!({"test": "input"}));
            let context = Arc::new(serde_json::json!({}));

            let executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                None,
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            // Simulate a running child job: mark it Running in the status
            // repository and register it as in-flight on the workflow context.
            // Use the SAME shared memory status repository that RdbChanJobAppImpl
            // reads through — `AppModule::job_processing_status_repository()`
            // constructs a fresh empty MemoryJobProcessingStatusRepository on
            // each call (module.rs), so it would not observe the job app's writes.
            let child = JobId { value: 4242 };
            let status_repo = app_module
                .repositories
                .rdb_module
                .as_ref()
                .unwrap()
                .memory_job_processing_status_repository
                .clone();
            status_repo
                .upsert_status(&child, &JobProcessingStatus::Running)
                .await
                .unwrap();
            let child_guard = executor
                .workflow_context
                .read()
                .await
                .child_job_scope
                .guard(child);
            executor.workflow_context.write().await.status = WorkflowStatus::Running;

            // Sanity: the child is registered and Running before cancel().
            assert_eq!(
                executor
                    .workflow_context
                    .read()
                    .await
                    .child_job_scope
                    .snapshot(),
                vec![child],
                "child must be registered before cancel"
            );
            assert_eq!(
                status_repo.find_status(&child).await.unwrap(),
                Some(JobProcessingStatus::Running),
                "child must be Running before cancel"
            );

            executor.cancel().await;
            child_guard.mark_completed();

            // Workflow status flips and the child job was actively cancelled.
            // A running child retains CANCELLING until its result processor decides
            // whether an actual terminal result or cancellation is published.
            assert_eq!(
                executor.workflow_context.read().await.status,
                WorkflowStatus::Cancelled
            );
            let child_status = status_repo.find_status(&child).await.unwrap();
            assert_eq!(
                child_status,
                Some(JobProcessingStatus::Cancelling),
                "registered child must retain CANCELLING after workflow fan-out"
            );
        })
    }

    #[test]
    fn test_cancel_deletes_abandoned_child_jobs() {
        use infra::infra::job::status::JobProcessingStatusRepository;
        use proto::jobworkerp::data::{JobId, JobProcessingStatus};

        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            // rdb_chan (memory chan + SQLite) so the test runs without Redis,
            // matching the Memory environment the cancellation issue targets.
            let app_module = Arc::new(
                app::module::test::create_rdb_chan_test_app(false, false)
                    .await
                    .unwrap(),
            );
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow = create_test_workflow();
            let input = Arc::new(serde_json::json!({"test": "input"}));
            let context = Arc::new(serde_json::json!({}));

            let executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                None,
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            // Simulate a running child job: mark it Running in the status
            // repository and register it as in-flight on the workflow context.
            // Use the SAME shared memory status repository that RdbChanJobAppImpl
            // reads through — `AppModule::job_processing_status_repository()`
            // constructs a fresh empty MemoryJobProcessingStatusRepository on
            // each call (module.rs), so it would not observe the job app's writes.
            let child = JobId { value: 4242 };
            let status_repo = app_module
                .repositories
                .rdb_module
                .as_ref()
                .unwrap()
                .memory_job_processing_status_repository
                .clone();
            status_repo
                .upsert_status(&child, &JobProcessingStatus::Running)
                .await
                .unwrap();
            let child_guard = executor
                .workflow_context
                .read()
                .await
                .child_job_scope
                .guard(child);
            executor.workflow_context.write().await.status = WorkflowStatus::Running;

            // Sanity: the child is registered and Running before cancel().
            assert_eq!(
                executor
                    .workflow_context
                    .read()
                    .await
                    .child_job_scope
                    .snapshot(),
                vec![child],
                "child must be registered before cancel"
            );
            assert_eq!(
                status_repo.find_status(&child).await.unwrap(),
                Some(JobProcessingStatus::Running),
                "child must be Running before cancel"
            );

            // The awaiting future was dropped (e.g. task timeout or a
            // disconnected stream) without deciding to cancel the child.
            drop(child_guard);
            executor.cancel().await;

            // Workflow status flips and the child job was actively cancelled.
            // A running child retains CANCELLING until its result processor decides
            // whether an actual terminal result or cancellation is published.
            assert_eq!(
                executor.workflow_context.read().await.status,
                WorkflowStatus::Cancelled
            );
            let child_status = status_repo.find_status(&child).await.unwrap();
            assert_eq!(
                child_status,
                Some(JobProcessingStatus::Cancelling),
                "registered child must retain CANCELLING after workflow fan-out"
            );
        })
    }

    #[test]
    fn test_workflow_with_checkpoint_memory() {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow = create_test_checkpoint_workflow();
            let input = Arc::new(serde_json::json!({"seed": 12345}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id = ExecutionId::new("test-checkpoint-execution".to_string()).unwrap();
            // First execution with checkpoint enabled
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_wfc = None;
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        final_wfc = None;
                        break;
                    }
                }
            }

            assert!(final_wfc.is_some());
            tracing::debug!("First execution completed");

            let first_execution_wfc = final_wfc.unwrap();
            assert_eq!(first_execution_wfc.status, WorkflowStatus::Completed);
            let first_output = first_execution_wfc.output.as_ref().unwrap().clone();

            // Simulate checkpoint restoration by creating a checkpoint context
            let checkpoint_repo = executor.checkpoint_repository.as_ref().unwrap();
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/0/GenerateRandomValue"
            );
            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .unwrap();

            assert!(saved_checkpoint.is_some(), "Checkpoint should be saved");

            // Second execution with checkpoint restore
            let checkpoint_context = saved_checkpoint.unwrap();
            let executor2 = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                Some(checkpoint_context.clone()),
            )
            .await
            .unwrap();

            let workflow_stream2 =
                executor2.execute_workflow(Arc::new(opentelemetry::Context::current()));

            pin_mut!(workflow_stream2);

            let mut final_wfc2 = None;
            while let Some(wfc) = workflow_stream2.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc2 = Some(wfc);
                    }
                    Err(_e) => {
                        final_wfc2 = None;
                        break;
                    }
                }
            }

            assert!(final_wfc2.is_some());
            let second_execution_wfc = final_wfc2.unwrap();
            assert_eq!(second_execution_wfc.status, WorkflowStatus::Completed);
            let second_output = second_execution_wfc.output.as_ref().unwrap().clone();
            drop(second_execution_wfc);
            tracing::debug!("====== Second execution output: {:#?}", second_output);

            assert_eq!(
                first_output, second_output,
                "Outputs should be identical when restored from checkpoint"
            );
        })
    }

    #[test]
    fn test_workflow_checkpoint_with_random_output() {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow = create_test_random_checkpoint_workflow();
            let input = Arc::new(serde_json::json!({"base_seed": 42}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id =
                ExecutionId::new("test-random-checkpoint-execution".to_string()).unwrap();

            // First execution - should generate random values and save checkpoints
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut first_execution_results = Vec::new();
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        if let Some(output) = &wfc.output {
                            first_execution_results.push(output.clone());
                        }
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(!first_execution_results.is_empty());
            let first_final_output = first_execution_results.last().unwrap();

            let checkpoint_repo = executor.checkpoint_repository.as_ref().unwrap();
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/1/ProcessValue"
            );
            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .unwrap();

            if let Some(checkpoint_context) = saved_checkpoint {
                // Second execution with checkpoint restore from middle
                let executor2 = WorkflowExecutor::init(
                    app_wrapper_module.clone(),
                    app_module.clone(),
                    Arc::new(workflow.clone()),
                    input.clone(),
                    ExecutionId::new("test-random-checkpoint-execution-2".to_string()),
                    context.clone(),
                    Arc::new(HashMap::new()),
                    Some(checkpoint_context),
                )
                .await
                .unwrap();

                let workflow_stream2 =
                    executor2.execute_workflow(Arc::new(opentelemetry::Context::current()));
                pin_mut!(workflow_stream2);

                let mut second_execution_results = Vec::new();
                while let Some(wfc) = workflow_stream2.next().await {
                    match wfc {
                        Ok(wfc) => {
                            if let Some(output) = &wfc.output {
                                second_execution_results.push(output.clone());
                            }
                        }
                        Err(e) => {
                            tracing::error!("Workflow error: {:#?}", e);
                            break;
                        }
                    }
                }

                assert!(!second_execution_results.is_empty());
                let second_final_output = second_execution_results.last().unwrap();

                if let (Some(first_random), Some(second_random)) = (
                    first_final_output.get("random_value"),
                    second_final_output.get("random_value"),
                ) {
                    // Due to checkpoint restoration, the random values should be consistent
                    // when restored from the same checkpoint position
                    tracing::info!(
                        "First random: {}, Second random: {}",
                        first_random,
                        second_random
                    );
                }
            }
        })
    }

    fn create_test_checkpoint_workflow() -> WorkflowSchema {
        let task_map_list = vec![
            {
                let mut map = HashMap::new();
                map.insert(
                    "GenerateRandomValue".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            set_map.insert(
                                "random_value".to_string(),
                                serde_json::json!("${(.seed * 1664525 + 1013904223) % 4294967296}"),
                            );
                            set_map.insert("step".to_string(), serde_json::json!(1));
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: None,
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
            {
                let mut map = HashMap::new();
                map.insert(
                    "ProcessValue".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            set_map.insert(
                                "processed_value".to_string(),
                                serde_json::json!("${.random_value * 2}"),
                            );
                            set_map.insert("step".to_string(), serde_json::json!(2));
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: Some(Output {
                            as_: Some(OutputAs::Variant0("${$processed_value}".to_string())),
                            ..Default::default()
                        }),
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
        ];
        let task_list = TaskList(task_map_list);

        WorkflowSchema {
            document: Document {
                name: WorkflowName::try_from("checkpoint-test-workflow".to_string()).unwrap(),
                version: WorkflowVersion::try_from("1.0.0".to_string()).unwrap(),
                metadata: serde_json::Map::new(),
                ..Default::default()
            },
            input: Some(Input {
                schema: None,
                from: None,
            }),
            output: Some(Output {
                as_: None,
                schema: None,
            }),
            checkpointing: Some(CheckpointConfig {
                enabled: true,
                storage: Some(CheckpointConfigStorage::Memory),
            }),
            do_: task_list,
            timeout: None,
            use_: None,
        }
    }

    fn create_test_random_checkpoint_workflow() -> WorkflowSchema {
        let task_map_list = vec![
            {
                let mut map = HashMap::new();
                map.insert(
                    "InitializeRandom".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            set_map.insert("seed".to_string(), serde_json::json!("${.base_seed}"));
                            set_map.insert("step".to_string(), serde_json::json!("init"));
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: None,
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
            {
                let mut map = HashMap::new();
                map.insert(
                    "GenerateFirstRandom".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            // Linear congruential generator for predictable "random" values
                            set_map.insert(
                                "random_value".to_string(),
                                serde_json::json!("${(.seed * 1664525 + 1013904223) % 2147483647}"),
                            );
                            set_map.insert("step".to_string(), serde_json::json!("first_random"));
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: None,
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
            {
                let mut map = HashMap::new();
                map.insert(
                    "GenerateSecondRandom".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            set_map.insert(
                                "next_seed".to_string(),
                                serde_json::json!("${.random_value}"),
                            );
                            set_map.insert(
                                "second_random".to_string(),
                                serde_json::json!(
                                    "${(.random_value * 1103515245 + 12345) % 2147483647}"
                                ),
                            );
                            set_map.insert("step".to_string(), serde_json::json!("second_random"));
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: None,
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::Continue)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
            {
                let mut map = HashMap::new();
                map.insert(
                    "FinalizeResult".to_string(),
                    Task::SetTask(SetTask {
                        set: {
                            let mut set_map = serde_json::Map::new();
                            set_map.insert(
                                "final_result".to_string(),
                                serde_json::json!({
                                    "first_random": "${.random_value}",
                                    "second_random": "${.second_random}",
                                    "combined": "${.random_value + .second_random}",
                                    "step": "final"
                                }),
                            );
                            set_map
                        },
                        if_: None,
                        input: None,
                        output: None,
                        metadata: serde_json::Map::new(),
                        then: Some(FlowDirective::Variant0(FlowDirectiveEnum::End)),
                        timeout: None,
                        export: None,
                        checkpoint: true,
                    }),
                );
                map
            },
        ];
        let task_list = TaskList(task_map_list);

        WorkflowSchema {
            document: Document {
                dsl: "1.0.0".to_string().try_into().unwrap(),
                namespace: "test".try_into().unwrap(),
                name: WorkflowName::try_from("random-checkpoint-test-workflow".to_string())
                    .unwrap(),
                title: Some("Random Checkpoint Test Workflow".to_string()),
                summary: None,
                version: WorkflowVersion::try_from("1.0.0".to_string()).unwrap(),
                tags: serde_json::Map::new(),
                metadata: serde_json::Map::new(),
            },
            input: Some(Input {
                schema: None,
                from: None,
            }),
            output: Some(Output {
                as_: Some(workflow::OutputAs::Variant0("${.final_result}".to_string())),
                schema: None,
            }),
            checkpointing: Some(CheckpointConfig {
                enabled: true,
                storage: Some(CheckpointConfigStorage::Memory),
            }),
            do_: task_list,
            timeout: None,
            use_: None,
        }
    }
    async fn load_test_workflow_from_yaml(yaml_path: &str) -> WorkflowSchema {
        let loader = WorkflowLoader::new_local_only();
        loader
            .load_workflow(Some(yaml_path), None, false)
            .await
            .unwrap()
    }

    fn issue_355_context(kb: usize) -> serde_json::Value {
        let item = serde_json::json!({
            "id": 123456,
            "title": "review candidate title",
            "body": "x".repeat(60),
            "tags": ["a", "b", "c"]
        });
        let n = (kb * 1024 / serde_json::to_string(&item).unwrap().len()).max(1);
        serde_json::json!({ "candidates": vec![item; n] })
    }

    // Issue #355 reproduction: per-evaluation cost must not grow with the
    // size of context variables the expressions never reference.
    #[test]
    #[ignore]
    fn issue_355_expression_perf() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow_path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test-files/issue_355_expression_perf.yaml"
            );
            let workflow = Arc::new(load_test_workflow_from_yaml(workflow_path).await);
            for kb in [1usize, 200] {
                let executor = WorkflowExecutor::init(
                    app_wrapper_module.clone(),
                    app_module.clone(),
                    workflow.clone(),
                    Arc::new(serde_json::json!({})),
                    None,
                    Arc::new(issue_355_context(kb)),
                    Arc::new(HashMap::new()),
                    None,
                )
                .await
                .unwrap();
                let started = std::time::Instant::now();
                let stream = executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
                pin_mut!(stream);
                let mut last = None;
                while let Some(wfc) = stream.next().await {
                    last = Some(wfc.unwrap());
                }
                let elapsed = started.elapsed();
                let wfc = last.expect("workflow must yield a context");
                assert_eq!(wfc.status, WorkflowStatus::Completed);
                assert_eq!(
                    wfc.context_variables
                        .lock()
                        .await
                        .get("last")
                        .map(|v| (**v).clone()),
                    Some(serde_json::json!(999))
                );
                eprintln!("issue_355: context {kb} KB -> {elapsed:?}");
            }
        })
    }

    #[test]
    fn test_workflow_checkpoint_with_for_task() {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow_path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test-files/for_task_checkpoint.yaml"
            );
            let workflow = load_test_workflow_from_yaml(workflow_path).await;
            let input = Arc::new(serde_json::json!({"items": [1, 2, 3, 4, 5]}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id =
                ExecutionId::new("test-for-task-checkpoint-execution".to_string()).unwrap();

            // First execution with checkpoint enabled
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_wfc = None;
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc.is_some());
            let first_execution_wfc = final_wfc.unwrap();
            assert_eq!(first_execution_wfc.status, WorkflowStatus::Completed);
            let first_output = first_execution_wfc.output.as_ref().unwrap().clone();

            let checkpoint_repo = executor.checkpoint_repository.as_ref().unwrap();
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/0/ProcessItems/for/do/0/ProcessItem" // Checkpoint from 3rd iteration
            );
            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .unwrap();

            assert!(
                saved_checkpoint.is_some(),
                "Checkpoint should be saved inside for loop"
            );

            // Second execution with checkpoint restore from inside for loop
            let executor2 = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                ExecutionId::new("test-for-task-checkpoint-execution-2".to_string()),
                context.clone(),
                Arc::new(HashMap::new()),
                saved_checkpoint,
            )
            .await
            .unwrap();

            let workflow_stream2 =
                executor2.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream2);

            let mut final_wfc2 = None;
            while let Some(wfc) = workflow_stream2.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc2 = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc2.is_some());
            let second_execution_wfc = final_wfc2.unwrap();
            assert_eq!(second_execution_wfc.status, WorkflowStatus::Completed);
            let second_output = second_execution_wfc.output.as_ref().unwrap().clone();

            assert_eq!(
                first_output, second_output,
                "Outputs should be identical when restored from checkpoint inside for loop"
            );
        })
    }

    #[test]
    fn test_workflow_checkpoint_with_try_task() {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow_path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test-files/try_task_checkpoint.yaml"
            );
            let workflow = load_test_workflow_from_yaml(workflow_path).await;
            let input = Arc::new(serde_json::json!({"should_fail": false}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id =
                ExecutionId::new("test-try-task-checkpoint-execution".to_string()).unwrap();

            // First execution with checkpoint enabled
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_wfc = None;
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc.is_some());
            let first_execution_wfc = final_wfc.unwrap();
            assert_eq!(first_execution_wfc.status, WorkflowStatus::Completed);
            let first_output = first_execution_wfc.output.as_ref().unwrap().clone();
            drop(first_execution_wfc);

            let checkpoint_repo = executor.checkpoint_repository.as_ref().unwrap();
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/0/SafeProcess/try/do/1/InnerProcess" // Checkpoint from inside try block
            );
            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .unwrap();

            assert!(
                saved_checkpoint.is_some(),
                "Checkpoint should be saved inside try block"
            );

            // Second execution with checkpoint restore from inside try block
            let executor2 = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                ExecutionId::new("test-try-task-checkpoint-execution-2".to_string()),
                context.clone(),
                Arc::new(HashMap::new()),
                saved_checkpoint,
            )
            .await
            .unwrap();

            let workflow_stream2 =
                executor2.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream2);

            let mut final_wfc2 = None;
            while let Some(wfc) = workflow_stream2.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc2 = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc2.is_some());
            let second_execution_wfc = final_wfc2.unwrap();
            assert_eq!(second_execution_wfc.status, WorkflowStatus::Completed);
            let second_output = second_execution_wfc.output.as_ref().unwrap().clone();

            assert_eq!(
                first_output, second_output,
                "Outputs should be identical when restored from checkpoint inside try block"
            );
        })
    }

    #[test]
    fn test_workflow_checkpoint_with_deep_nested_structure() {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow_path = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test-files/deep_nested_checkpoint.yaml"
            );
            let workflow = load_test_workflow_from_yaml(workflow_path).await;
            let input = Arc::new(serde_json::json!({"base_value": 100}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id =
                ExecutionId::new("test-deep-nested-checkpoint-execution".to_string()).unwrap();

            // First execution with checkpoint enabled
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                Some(execution_id.clone()),
                context.clone(),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_wfc = None;
            while let Some(wfc) = workflow_stream.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc.is_some());
            let first_execution_wfc = final_wfc.unwrap();
            assert_eq!(first_execution_wfc.status, WorkflowStatus::Completed);
            let first_output = first_execution_wfc.output.as_ref().unwrap().clone();

            let checkpoint_repo = executor.checkpoint_repository.as_ref().unwrap();
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/0/OuterProcess/do/1/NestedProcess/do/1/NestedProcess/try/do/0/DeepProcess/do/2/DeepestProcess" // Very deep checkpoint
            );
            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .unwrap();

            assert!(
                saved_checkpoint.is_some(),
                "Checkpoint should be saved in deep nested structure"
            );

            // Second execution with checkpoint restore from deep nested structure
            let executor2 = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                Arc::new(workflow.clone()),
                input.clone(),
                ExecutionId::new("test-deep-nested-checkpoint-execution-2".to_string()),
                context.clone(),
                Arc::new(HashMap::new()),
                saved_checkpoint,
            )
            .await
            .unwrap();

            let workflow_stream2 =
                executor2.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream2);

            let mut final_wfc2 = None;
            while let Some(wfc) = workflow_stream2.next().await {
                match wfc {
                    Ok(wfc) => {
                        final_wfc2 = Some(wfc);
                    }
                    Err(e) => {
                        tracing::error!("Workflow error: {:#?}", e);
                        break;
                    }
                }
            }

            assert!(final_wfc2.is_some());
            let second_execution_wfc = final_wfc2.unwrap();
            assert_eq!(second_execution_wfc.status, WorkflowStatus::Completed);
            let second_output = second_execution_wfc.output.as_ref().unwrap().clone();

            assert_eq!(
                first_output, second_output,
                "Outputs should be identical when restored from deep nested checkpoint"
            );
        })
    }

    /// Test that workflow with 'then: wait' directive transitions to Waiting status
    #[test]
    fn test_workflow_wait_directive() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "wait-test",
                    "version": "1.0.0"
                },
                "input": {
                    "schema": {
                        "document": {
                            "type": "object",
                            "properties": {
                                "data": { "type": "string" }
                            }
                        }
                    }
                },
                "do": [
                    {
                        "process_data": {
                            "set": {
                                "processed": true,
                                "need_review": true
                            },
                            "then": "wait"
                        }
                    },
                    {
                        "after_wait": {
                            "set": {
                                "completed": true
                            }
                        }
                    }
                ]
            });

            let workflow =
                serde_json::from_value::<WorkflowSchema>(workflow_json).expect("Valid workflow");

            let app_module = Arc::new(create_hybrid_test_app().await.expect("Test app"));

            let input = Arc::new(serde_json::json!({"data": "test"}));
            let context = Arc::new(serde_json::json!({}));

            let workflow_context = Arc::new(RwLock::new(WorkflowContext::new(
                &workflow,
                input.clone(),
                context,
                None,
            )));

            let executor = WorkflowExecutor {
                default_task_timeout: Some(std::time::Duration::from_secs(30)),
                job_executors: Arc::new(app::app::job::execute::JobExecutorWrapper::new(
                    app_module,
                )),
                workflow: Arc::new(workflow.clone()),
                workflow_context: workflow_context.clone(),
                execution_id: None,
                metadata: Arc::new(HashMap::new()),
                checkpoint_repository: None,
            };

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_status = None;
            let mut final_output = None;

            while let Some(result) = workflow_stream.next().await {
                match result {
                    Ok(wfc) => {
                        final_status = Some(wfc.status.clone());
                        final_output = wfc.output.clone();
                    }
                    Err(e) => {
                        panic!("Unexpected error: {:?}", e);
                    }
                }
            }

            // Verify workflow transitioned to Waiting status
            assert_eq!(
                final_status,
                Some(WorkflowStatus::Waiting),
                "Workflow should be in Waiting status after 'then: wait'"
            );

            // Verify output contains processed data
            let output = final_output.expect("Should have output");
            assert_eq!(output.get("processed"), Some(&serde_json::json!(true)));
            assert_eq!(output.get("need_review"), Some(&serde_json::json!(true)));

            // Verify after_wait task was NOT executed
            assert!(
                output.get("completed").is_none(),
                "after_wait task should not have executed"
            );
        });
    }

    #[test]
    fn test_workflow_without_root_input_keeps_runtime_input_for_task_execution() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "no-root-input-test",
                    "version": "1.0.0"
                },
                "do": [
                    {
                        "copy_input": {
                            "set": {
                                "data": "${.data}"
                            }
                        }
                    }
                ]
            });

            let workflow =
                serde_json::from_value::<WorkflowSchema>(workflow_json).expect("Valid workflow");
            assert!(workflow.input.is_none());

            let input = Arc::new(serde_json::json!({"data": "runtime"}));
            let context = Arc::new(serde_json::json!({}));

            let workflow_context = Arc::new(RwLock::new(WorkflowContext::new(
                &workflow,
                input.clone(),
                context,
                None,
            )));

            let task = workflow
                .do_
                .0
                .first()
                .and_then(|task| task.get("copy_input"))
                .expect("copy_input task must exist")
                .clone();
            let Task::SetTask(set_task) = task else {
                panic!("copy_input must be a set task");
            };
            let executor = crate::workflow::execute::task::set::SetTaskExecutor::new(
                workflow_context.clone(),
                set_task,
            );
            let task_context = TaskContext::new(
                None,
                input.clone(),
                Arc::new(Mutex::new(Default::default())),
            );

            let task_context = executor
                .execute(
                    Arc::new(opentelemetry::Context::current()),
                    "copy_input",
                    task_context,
                )
                .await
                .expect("set task must execute with runtime input");

            assert_eq!(
                *workflow_context.read().await.input,
                serde_json::json!({"data": "runtime"})
            );
            assert_eq!(
                task_context.output.get("data"),
                Some(&serde_json::json!("runtime"))
            );
        });
    }

    /// Test that Then::Wait can be parsed from string
    #[test]
    fn test_then_wait_parsing() {
        use crate::workflow::execute::context::Then;
        use std::str::FromStr;

        let wait = Then::from_str("wait").expect("Should parse 'wait'");
        assert_eq!(wait, Then::Wait);

        let display = format!("{}", Then::Wait);
        assert_eq!(display, "wait");
    }

    /// Test wait directive with checkpoint - verifies the checkpoint is saved at the waiting task
    #[test]
    fn test_workflow_wait_checkpoint_position() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "wait-checkpoint-test",
                    "version": "1.0.0"
                },
                "input": {
                    "schema": {
                        "document": {
                            "type": "object",
                            "properties": {
                                "data": { "type": "string" }
                            }
                        }
                    }
                },
                "checkpointing": {
                    "enabled": true,
                    "storage": "memory"
                },
                "do": [
                    {
                        "first_task": {
                            "set": {
                                "step": "first"
                            }
                        }
                    },
                    {
                        "wait_task": {
                            "set": {
                                "step": "waiting"
                            },
                            "then": "wait"
                        }
                    },
                    {
                        "resume_task": {
                            "set": {
                                "step": "resumed"
                            }
                        }
                    },
                    {
                        "final_task": {
                            "set": {
                                "step": "final"
                            }
                        }
                    }
                ]
            });

            let workflow = Arc::new(
                serde_json::from_value::<WorkflowSchema>(workflow_json).expect("Valid workflow"),
            );

            let app_module = Arc::new(create_hybrid_test_app().await.expect("Test app"));
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));

            let input = Arc::new(serde_json::json!({"data": "test"}));
            let context = Arc::new(serde_json::json!({}));

            let execution_id =
                ExecutionId::new("test-wait-checkpoint-position".to_string()).unwrap();

            let executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                workflow.clone(),
                input,
                Some(execution_id.clone()),
                context,
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            pin_mut!(workflow_stream);

            let mut final_status = None;

            while let Some(result) = workflow_stream.next().await {
                match result {
                    Ok(wfc) => {
                        final_status = Some(wfc.status.clone());
                    }
                    Err(e) => {
                        panic!("Unexpected error: {:?}", e);
                    }
                }
            }

            // Verify workflow is in Waiting status
            assert_eq!(
                final_status,
                Some(WorkflowStatus::Waiting),
                "Workflow should be in Waiting status"
            );

            // Verify checkpoint was saved at correct position
            let checkpoint_repo = executor
                .checkpoint_repository
                .as_ref()
                .expect("Checkpoint repo");

            // The checkpoint is saved at the waiting task (index 1).
            // Key format: workflow_name:execution_id:position
            let checkpoint_key = format!(
                "{}:{}:{}",
                workflow.document.name.as_str(),
                execution_id.value,
                "/ROOT/do/1/wait_task"
            );

            let saved_checkpoint = checkpoint_repo
                .checkpoint_repository()
                .get_checkpoint(&checkpoint_key)
                .await
                .expect("Checkpoint query should succeed");

            assert!(
                saved_checkpoint.is_some(),
                "Checkpoint should be saved at the waiting task position: {}",
                checkpoint_key
            );

            assert_eq!(
                executor
                    .workflow_context
                    .read()
                    .await
                    .resume_position
                    .as_ref()
                    .map(|position| position.as_json_pointer()),
                Some("/ROOT/do/1/wait_task".to_string()),
                "Waiting workflow context should expose the saved resume position"
            );

            let checkpoint = saved_checkpoint.unwrap();
            let pos_str = checkpoint.position.as_json_pointer();

            // Verify position structure
            assert_eq!(pos_str, "/ROOT/do/1/wait_task");

            // Verify checkpoint contains workflow state from wait_task
            assert_eq!(
                checkpoint.workflow.input.get("data"),
                Some(&serde_json::json!("test")),
                "Checkpoint should preserve original input"
            );
        });
    }

    /// Runs `workflow` once (from `checkpoint` when given) and returns its last
    /// context with the executor, whose store holds the checkpoints the run saved.
    async fn run_workflow_once(
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
        workflow: Arc<WorkflowSchema>,
        execution_id: &ExecutionId,
        checkpoint: Option<CheckPointContext>,
    ) -> (Arc<WorkflowContext>, WorkflowExecutor) {
        let executor = WorkflowExecutor::init(
            app_wrapper_module,
            app_module,
            workflow,
            Arc::new(serde_json::json!({})),
            Some(execution_id.clone()),
            Arc::new(serde_json::json!({})),
            Arc::new(HashMap::new()),
            checkpoint,
        )
        .await
        .unwrap();
        let contexts = collect_workflow_contexts(
            executor.execute_workflow(Arc::new(opentelemetry::Context::current())),
        )
        .await;
        let last = contexts.last().expect("workflow emits a context").clone();
        (last, executor)
    }

    async fn saved_checkpoint(
        executor: &WorkflowExecutor,
        execution_id: &ExecutionId,
        position: &str,
    ) -> Option<CheckPointContext> {
        executor
            .checkpoint_repository
            .as_ref()
            .expect("checkpointing is enabled")
            .get_checkpoint_with_id(
                execution_id,
                executor.workflow.document.name.as_str(),
                position,
            )
            .await
            .unwrap()
    }

    /// The position where the run waits, if it waits.
    async fn resume_position_of(executor: &WorkflowExecutor) -> Option<String> {
        executor
            .workflow_context
            .read()
            .await
            .resume_position
            .as_ref()
            .map(|position| position.as_json_pointer())
    }

    /// Run a workflow until it pauses and return its resume position with the
    /// checkpoint saved under that position.
    async fn run_until_wait(
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
        workflow: Arc<WorkflowSchema>,
        execution_id: &ExecutionId,
        checkpoint: Option<CheckPointContext>,
    ) -> (String, Option<CheckPointContext>) {
        let (last, executor) = run_workflow_once(
            app_wrapper_module,
            app_module,
            workflow,
            execution_id,
            checkpoint,
        )
        .await;
        assert_eq!(last.status, WorkflowStatus::Waiting);
        let position = resume_position_of(&executor)
            .await
            .expect("waiting workflow exposes its resume position");
        let checkpoint = saved_checkpoint(&executor, execution_id, &position).await;
        (position, checkpoint)
    }

    /// A workflow resumed from a checkpoint that waits again must save its next
    /// checkpoint under the full task path, so the second wait is resumable too.
    #[test]
    fn test_workflow_second_wait_after_resume_saves_full_checkpoint_position() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow: WorkflowSchema = serde_json::from_value(serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "two-wait-resume-test",
                    "version": "1.0.0"
                },
                "input": {"schema": {"document": {"type": "object"}}},
                "checkpointing": {"enabled": true, "storage": "memory"},
                "do": [
                    {"first_wait": {"set": {"step": "first"}, "then": "wait"}},
                    {"second_wait": {"set": {"step": "second"}, "then": "wait"}},
                    {"publish": {"set": {"step": "published"}}}
                ]
            }))
            .expect("Valid workflow");
            let workflow = Arc::new(workflow);
            let app_module = Arc::new(create_hybrid_test_app().await.expect("Test app"));
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let execution_id =
                ExecutionId::new("test-second-wait-after-resume".to_string()).unwrap();

            let (first_position, first_checkpoint) = run_until_wait(
                app_wrapper_module.clone(),
                app_module.clone(),
                workflow.clone(),
                &execution_id,
                None,
            )
            .await;
            assert_eq!(first_position, "/ROOT/do/0/first_wait");

            let (second_position, second_checkpoint) = run_until_wait(
                app_wrapper_module,
                app_module,
                workflow,
                &execution_id,
                Some(first_checkpoint.expect("first checkpoint is saved")),
            )
            .await;
            assert_eq!(second_position, "/ROOT/do/1/second_wait");
            assert!(
                second_checkpoint.is_some(),
                "the second wait must save a checkpoint under its full position"
            );
        });
    }

    /// The app modules of a test: the runs of one test share them and so share the
    /// checkpoint store.
    struct TestModules {
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
    }

    impl TestModules {
        async fn new() -> Self {
            let app_module = Arc::new(create_hybrid_test_app().await.expect("Test app"));
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            Self {
                app_wrapper_module,
                app_module,
            }
        }

        /// Runs `workflow` once (from `checkpoint` when given) and returns its last
        /// context with the checkpoint saved where it waits, if it waits.
        async fn run_once(
            &self,
            workflow: Arc<WorkflowSchema>,
            execution_id: &str,
            checkpoint: Option<CheckPointContext>,
        ) -> (Arc<WorkflowContext>, Option<CheckPointContext>) {
            let execution_id = ExecutionId::new(execution_id.to_string()).unwrap();
            let (last, executor) = run_workflow_once(
                self.app_wrapper_module.clone(),
                self.app_module.clone(),
                workflow,
                &execution_id,
                checkpoint,
            )
            .await;
            let checkpoint = match resume_position_of(&executor).await {
                Some(position) => saved_checkpoint(&executor, &execution_id, &position).await,
                None => None,
            };
            (last, checkpoint)
        }
    }

    fn wait_workflow(name: &str, tasks: serde_json::Value) -> Arc<WorkflowSchema> {
        Arc::new(
            serde_json::from_value(serde_json::json!({
                "document": {"dsl": "1.0.0", "namespace": "test", "name": name, "version": "1.0.0"},
                "input": {"schema": {"document": {"type": "object"}}},
                "checkpointing": {"enabled": true, "storage": "memory"},
                "do": tasks
            }))
            .expect("Valid workflow"),
        )
    }

    fn output_of(context: &WorkflowContext) -> serde_json::Value {
        context
            .output
            .as_deref()
            .cloned()
            .expect("workflow returns output")
    }

    /// `ask` shapes and exports its output before it waits; `answer` reads what
    /// it receives and the exported count.
    fn ask_answer_workflow(name: &str, ask_checkpoint: bool) -> Arc<WorkflowSchema> {
        wait_workflow(
            name,
            serde_json::json!([
                {"init": {"set": {"count": 0}}},
                {"ask": {
                    "set": {"asked": true},
                    "output": {"as": "${ {asked: .asked, shaped: true} }"},
                    "export": {"as": "${ {count: ($count + 1)} }"},
                    "checkpoint": ask_checkpoint,
                    "then": "wait"
                }},
                {"answer": {"set": {"seen": "${ . }", "count_seen": "${ $count }"}}}
            ]),
        )
    }

    #[test]
    fn resume_completes_the_waiting_task_and_continues_with_its_output() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let modules = TestModules::new().await;
            let workflow = ask_answer_workflow("resume-as-completed", false);
            let (waiting, checkpoint) = modules
                .run_once(workflow.clone(), "resume-as-completed", None)
                .await;
            assert_eq!(waiting.status, WorkflowStatus::Waiting);
            assert_eq!(
                waiting.reported_position().as_json_pointer(),
                "/ROOT/do/1/ask",
                "the resume position is the task that waited"
            );
            let checkpoint = checkpoint.expect("the wait saves a checkpoint at its position");
            assert!(checkpoint.completed && checkpoint.wait);

            // Without a resume value the next task receives the saved output, and the
            // output transformation and export are not applied again.
            let (done, _) = modules
                .run_once(
                    workflow.clone(),
                    "resume-as-completed",
                    Some(checkpoint.clone()),
                )
                .await;
            assert_eq!(done.status, WorkflowStatus::Completed);
            assert_eq!(
                output_of(&done),
                serde_json::json!({"seen": {"asked": true, "shaped": true}, "count_seen": 1})
            );

            let (done, _) = modules
                .run_once(
                    workflow,
                    "resume-as-completed",
                    Some(checkpoint.with_resume_output(serde_json::json!({"ok": true}))),
                )
                .await;
            assert_eq!(done.status, WorkflowStatus::Completed);
            assert_eq!(
                output_of(&done),
                serde_json::json!({"seen": {"ok": true}, "count_seen": 1})
            );
        });
    }

    /// A task that also saves its own checkpoint keeps the wait checkpoint, which is
    /// saved after it under the same position.
    #[test]
    fn wait_checkpoint_replaces_the_task_checkpoint_at_the_same_position() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let modules = TestModules::new().await;
            let workflow = ask_answer_workflow("wait-with-checkpoint", true);
            let (waiting, checkpoint) = modules
                .run_once(workflow.clone(), "wait-with-checkpoint", None)
                .await;
            assert_eq!(waiting.status, WorkflowStatus::Waiting);
            let checkpoint = checkpoint.expect("a checkpoint is saved at the wait");
            assert!(checkpoint.completed && checkpoint.wait);
            let (done, _) = modules
                .run_once(
                    workflow,
                    "wait-with-checkpoint",
                    Some(checkpoint.with_resume_output(serde_json::json!("v"))),
                )
                .await;
            assert_eq!(
                output_of(&done),
                serde_json::json!({"seen": "v", "count_seen": 1})
            );
        });
    }

    /// Waits saved before the waiting task's own position was used point at the next
    /// task and still resume by running it from the saved state.
    #[test]
    fn wait_checkpoint_of_the_old_format_still_runs_the_task_at_its_position() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let modules = TestModules::new().await;
            let workflow = ask_answer_workflow("legacy-wait-checkpoint", false);
            let (_, checkpoint) = modules
                .run_once(workflow.clone(), "legacy-wait-checkpoint", None)
                .await;
            let mut legacy = checkpoint.expect("a checkpoint is saved at the wait");
            legacy.completed = false;
            legacy.position = WorkflowPosition::parse("/ROOT/do/2/answer").unwrap();

            let (done, _) = modules
                .run_once(workflow, "legacy-wait-checkpoint", Some(legacy))
                .await;
            assert_eq!(done.status, WorkflowStatus::Completed);
            // As before: `answer` runs with the input of the task that waited.
            assert_eq!(
                output_of(&done),
                serde_json::json!({"seen": {"count": 0}, "count_seen": 1})
            );
        });
    }

    /// A task's own checkpoint still resumes by running that task again.
    #[test]
    fn task_checkpoint_still_runs_its_task_again() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow = wait_workflow(
                "task-checkpoint-reruns",
                serde_json::json!([
                    {"init": {"set": {"runs": 0}}},
                    {"prep": {"set": {"runs": "${ $runs + 1 }"}, "checkpoint": true}},
                    {"after": {"set": {"runs_seen": "${ $runs }"}}}
                ]),
            );
            let modules = TestModules::new().await;
            let execution_id = ExecutionId::new("task-checkpoint-reruns".to_string()).unwrap();
            let (_, executor) = run_workflow_once(
                modules.app_wrapper_module.clone(),
                modules.app_module.clone(),
                workflow.clone(),
                &execution_id,
                None,
            )
            .await;
            let checkpoint = saved_checkpoint(&executor, &execution_id, "/ROOT/do/1/prep")
                .await
                .expect("prep saves its checkpoint");
            assert!(!checkpoint.completed);

            let (done, _) = modules
                .run_once(workflow, "task-checkpoint-reruns", Some(checkpoint))
                .await;
            assert_eq!(done.status, WorkflowStatus::Completed);
            assert_eq!(output_of(&done), serde_json::json!({"runs_seen": 2}));
        });
    }

    /// A wait with no task after it in any enclosing list still waits, and the run
    /// then ends with the resume value.
    #[test]
    fn wait_at_the_end_of_the_workflow_waits_and_ends_with_the_resume_value() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let modules = TestModules::new().await;
            for (name, tasks, position) in [
                (
                    "root-last-wait",
                    serde_json::json!([
                        {"first": {"set": {"step": "first"}}},
                        {"ask": {"set": {"step": "ask"}, "then": "wait"}}
                    ]),
                    "/ROOT/do/1/ask",
                ),
                (
                    "nested-root-last-wait",
                    serde_json::json!([
                        {"outer": {"do": [
                            {"first": {"set": {"step": "first"}}},
                            {"ask": {"set": {"step": "ask"}, "then": "wait"}}
                        ]}}
                    ]),
                    "/ROOT/do/0/outer/do/1/ask",
                ),
            ] {
                let workflow = wait_workflow(name, tasks);
                let (waiting, checkpoint) = modules.run_once(workflow.clone(), name, None).await;
                assert_eq!(waiting.status, WorkflowStatus::Waiting, "{name}");
                assert_eq!(waiting.reported_position().as_json_pointer(), position);
                let checkpoint = checkpoint.expect("the wait saves a checkpoint");

                let (done, _) = modules
                    .run_once(
                        workflow,
                        name,
                        Some(checkpoint.with_resume_output(serde_json::json!({"ok": true}))),
                    )
                    .await;
                assert_eq!(done.status, WorkflowStatus::Completed, "{name}");
                assert_eq!(output_of(&done), serde_json::json!({"ok": true}), "{name}");
            }
        });
    }

    /// Test wait at nested position (inside DoTask) - verifies correct position calculation
    #[test]
    fn test_workflow_wait_nested_position() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "wait-nested-position-test",
                    "version": "1.0.0"
                },
                "input": {
                    "schema": {
                        "document": {
                            "type": "object"
                        }
                    }
                },
                "checkpointing": {
                    "enabled": true,
                    "storage": "memory"
                },
                "do": [
                    {
                        "outer_task": {
                            "do": [
                                {
                                    "inner_first": {
                                        "set": {
                                            "inner_step": "first"
                                        }
                                    }
                                },
                                {
                                    "inner_wait": {
                                        "set": {
                                            "inner_step": "waiting"
                                        },
                                        "then": "wait"
                                    }
                                },
                                {
                                    "inner_resume": {
                                        "set": {
                                            "inner_step": "resumed",
                                            "inner_seen": "${ .inner_step }"
                                        }
                                    }
                                }
                            ]
                        }
                    },
                    {
                        "after_outer": {
                            "set": {
                                "outer_step": "after"
                            }
                        }
                    }
                ]
            });

            let workflow = Arc::new(
                serde_json::from_value::<WorkflowSchema>(workflow_json).expect("Valid workflow"),
            );

            let app_module = Arc::new(create_hybrid_test_app().await.expect("Test app"));
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));

            let input = Arc::new(serde_json::json!({}));
            let context = Arc::new(serde_json::json!({}));

            let execution_id = ExecutionId::new("test-wait-nested-position".to_string()).unwrap();

            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                workflow.clone(),
                input,
                Some(execution_id.clone()),
                context,
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let workflow_contexts = collect_workflow_contexts(workflow_stream).await;
            let final_context = workflow_contexts
                .last()
                .expect("Workflow should emit a context");

            // Verify workflow is in Waiting status
            assert_eq!(
                final_context.status,
                WorkflowStatus::Waiting,
                "Workflow should be in Waiting status"
            );

            // Verify output shows inner_step is "waiting" (not "resumed")
            let output = final_context.output.as_ref().expect("Should have output");
            assert_eq!(
                output.get("inner_step"),
                Some(&serde_json::json!("waiting")),
                "Should be at waiting step, not resumed"
            );

            // Verify after_outer task was NOT executed
            assert!(
                output.get("outer_step").is_none(),
                "after_outer task should not have executed"
            );

            let expected_resume_position = "/ROOT/do/0/outer_task/do/1/inner_wait";
            let reported_position = {
                let workflow_context = executor.workflow_context.read().await;
                assert_eq!(
                    workflow_context
                        .resume_position
                        .as_ref()
                        .map(|position| position.as_json_pointer()),
                    Some(expected_resume_position.to_string()),
                    "Waiting workflow context should preserve the nested resume position"
                );
                workflow_context.reported_position().as_json_pointer()
            };
            assert_eq!(
                reported_position, expected_resume_position,
                "Reported position should point to the inner task that waited"
            );

            let resume_checkpoint = executor
                .checkpoint_repository
                .as_ref()
                .expect("Checkpoint repo")
                .get_checkpoint_with_id(
                    &execution_id,
                    workflow.document.name.as_str(),
                    &reported_position,
                )
                .await
                .expect("Checkpoint query should succeed")
                .expect("Reported resume position should have a checkpoint");
            assert_eq!(
                resume_checkpoint.position.as_json_pointer(),
                expected_resume_position,
                "Checkpoint should be saved at the complete nested resume position"
            );
            let resume_execution_id =
                ExecutionId::new("test-wait-nested-resume".to_string()).unwrap();
            let resumed_executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                workflow,
                Arc::new(serde_json::json!({})),
                Some(resume_execution_id),
                Arc::new(serde_json::json!({})),
                Arc::new(HashMap::new()),
                Some(resume_checkpoint),
            )
            .await
            .unwrap();
            let resumed_stream =
                resumed_executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let resumed_contexts = collect_workflow_contexts(resumed_stream).await;
            let resumed_context = resumed_contexts
                .last()
                .expect("Resumed workflow should emit a context");
            assert_eq!(
                resumed_context.status,
                WorkflowStatus::Completed,
                "Resumed workflow should complete"
            );
            let saw_inner_resume = resumed_contexts.iter().any(|context| {
                context.output.as_deref()
                    == Some(&serde_json::json!({"inner_step": "resumed", "inner_seen": "waiting"}))
            });
            assert!(
                saw_inner_resume,
                "inner_resume should run with the output of inner_wait"
            );
            let resumed_output = resumed_context
                .output
                .as_ref()
                .expect("Resumed workflow should return output");
            assert_eq!(
                resumed_output.get("outer_step"),
                Some(&serde_json::json!("after")),
                "Resume should continue with after_outer after the nested do"
            );
        });
    }

    /// A wait at the last task of a nested do saves its own position; on resume the
    /// nested list ends with its output, which the next outer task receives.
    #[test]
    fn test_workflow_wait_nested_last_task_position() {
        use crate::modules::test::create_test_app_wrapper_module;
        use crate::workflow::execute::context::WorkflowStatus;
        use crate::workflow::execute::task::ExecutionId;

        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));

            // Create workflow: outer_task(inner_first -> inner_wait_last) -> after_outer
            // A final nested wait reports its own position.
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "nested-last-wait-test",
                    "version": "1.0.0"
                },
                "input": {
                    "schema": {
                        "document": {
                            "type": "object"
                        }
                    }
                },
                "checkpointing": {
                    "enabled": true,
                    "storage": "memory"
                },
                "do": [
                    {
                        "outer_task": {
                            "do": [
                                {
                                    "inner_first": {
                                        "set": {
                                            "inner_step": "first"
                                        }
                                    }
                                },
                                {
                                    "inner_wait_last": {
                                        "set": {
                                            "inner_step": "wait_last"
                                        },
                                        "then": "wait"
                                    }
                                }
                            ]
                        }
                    },
                    {
                        "after_outer": {
                            "set": {
                                "after": true,
                                "seen": "${ . }"
                            }
                        }
                    }
                ]
            });

            let workflow = Arc::new(
                serde_json::from_value::<crate::workflow::definition::workflow::WorkflowSchema>(
                    workflow_json,
                )
                .unwrap(),
            );

            let input = Arc::new(serde_json::json!({}));
            let context = Arc::new(serde_json::json!({}));
            let execution_id = ExecutionId::new("test-nested-last-wait".to_string()).unwrap();

            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                workflow.clone(),
                input,
                Some(execution_id.clone()),
                context,
                Arc::new(std::collections::HashMap::new()),
                None,
            )
            .await
            .unwrap();

            let workflow_stream =
                executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let workflow_contexts = collect_workflow_contexts(workflow_stream).await;
            let final_context = workflow_contexts
                .last()
                .expect("Workflow should emit a context");

            // Workflow should be waiting
            assert_eq!(
                final_context.status,
                WorkflowStatus::Waiting,
                "Workflow should be in Waiting status"
            );

            let expected_resume_position = "/ROOT/do/0/outer_task/do/1/inner_wait_last";
            let reported_position = {
                let workflow_context = executor.workflow_context.read().await;
                assert_eq!(
                    workflow_context
                        .resume_position
                        .as_ref()
                        .map(|position| position.as_json_pointer()),
                    Some(expected_resume_position.to_string()),
                    "Nested terminal wait should report its own position"
                );
                workflow_context.reported_position().as_json_pointer()
            };
            assert_eq!(reported_position, expected_resume_position);

            let checkpoint_repo = executor
                .checkpoint_repository
                .as_ref()
                .expect("Checkpoint repository should exist");

            let resume_checkpoint = checkpoint_repo
                .get_checkpoint_with_id(
                    &execution_id,
                    workflow.document.name.as_str(),
                    &reported_position,
                )
                .await
                .expect("Checkpoint query should succeed")
                .expect("Checkpoint should be saved at the waiting task");
            assert_eq!(
                resume_checkpoint.position.as_json_pointer(),
                expected_resume_position
            );

            let resumed_executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                workflow,
                Arc::new(serde_json::json!({})),
                Some(ExecutionId::new("test-nested-last-wait-resume".to_string()).unwrap()),
                Arc::new(serde_json::json!({})),
                Arc::new(HashMap::new()),
                Some(resume_checkpoint),
            )
            .await
            .unwrap();
            let resumed_stream =
                resumed_executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let resumed_contexts = collect_workflow_contexts(resumed_stream).await;
            let resumed_context = resumed_contexts
                .last()
                .expect("Resumed workflow should emit a context");
            assert_eq!(resumed_context.status, WorkflowStatus::Completed);
            assert_eq!(
                resumed_context.output.as_deref(),
                Some(&serde_json::json!({"after": true, "seen": {"inner_step": "wait_last"}})),
                "after_outer should receive the output the nested list ended with"
            );
        });
    }

    /// A three-level terminal wait reports the deepest waiting task; on resume the
    /// enclosing lists continue after it.
    #[test]
    fn test_workflow_wait_three_level_nested_last_position() {
        use crate::modules::test::create_test_app_wrapper_module;
        use crate::workflow::execute::context::WorkflowStatus;
        use crate::workflow::execute::task::ExecutionId;

        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
            let workflow_json = serde_json::json!({
                "document": {
                    "dsl": "1.0.0",
                    "namespace": "test",
                    "name": "three-level-nested-wait-test",
                    "version": "1.0.0"
                },
                "input": {"schema": {"document": {"type": "object"}}},
                "checkpointing": {"enabled": true, "storage": "memory"},
                "do": [
                    {
                        "outer_task": {
                            "do": [
                                {
                                    "inner_task": {
                                        "do": [
                                            {"deep_first": {"set": {"deep_step": "first"}}},
                                            {
                                                "deep_wait_last": {
                                                    "set": {"deep_step": "waiting"},
                                                    "then": "wait"
                                                }
                                            }
                                        ]
                                    }
                                },
                                {"middle_resume": {"set": {"middle_step": "resumed"}}}
                            ]
                        }
                    },
                    {"after_outer": {"set": {"outer_step": "after"}}}
                ]
            });
            let workflow = Arc::new(
                serde_json::from_value::<WorkflowSchema>(workflow_json).expect("Valid workflow"),
            );
            let execution_id =
                ExecutionId::new("test-three-level-nested-wait".to_string()).unwrap();
            let executor = WorkflowExecutor::init(
                app_wrapper_module.clone(),
                app_module.clone(),
                workflow.clone(),
                Arc::new(serde_json::json!({})),
                Some(execution_id.clone()),
                Arc::new(serde_json::json!({})),
                Arc::new(HashMap::new()),
                None,
            )
            .await
            .unwrap();
            let stream = executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let workflow_contexts = collect_workflow_contexts(stream).await;
            let final_context = workflow_contexts
                .last()
                .expect("Workflow should emit a context");
            assert_eq!(final_context.status, WorkflowStatus::Waiting);

            let expected_resume_position =
                "/ROOT/do/0/outer_task/do/0/inner_task/do/1/deep_wait_last";
            let reported_position = {
                let workflow_context = executor.workflow_context.read().await;
                assert_eq!(
                    workflow_context
                        .resume_position
                        .as_ref()
                        .map(|position| position.as_json_pointer()),
                    Some(expected_resume_position.to_string()),
                    "The deepest waiting task is the resume position"
                );
                workflow_context.reported_position().as_json_pointer()
            };
            assert_eq!(reported_position, expected_resume_position);
            let checkpoint = executor
                .checkpoint_repository
                .as_ref()
                .expect("Checkpoint repository should exist")
                .get_checkpoint_with_id(
                    &execution_id,
                    workflow.document.name.as_str(),
                    &reported_position,
                )
                .await
                .expect("Checkpoint query should succeed")
                .expect("Checkpoint should be saved at the waiting task");

            let resumed_executor = WorkflowExecutor::init(
                app_wrapper_module,
                app_module,
                workflow,
                Arc::new(serde_json::json!({})),
                Some(ExecutionId::new("test-three-level-nested-wait-resume".to_string()).unwrap()),
                Arc::new(serde_json::json!({})),
                Arc::new(HashMap::new()),
                Some(checkpoint),
            )
            .await
            .unwrap();
            let resumed_stream =
                resumed_executor.execute_workflow(Arc::new(opentelemetry::Context::current()));
            let resumed_contexts = collect_workflow_contexts(resumed_stream).await;
            let resumed_context = resumed_contexts
                .last()
                .expect("Resumed workflow should emit a context");
            assert_eq!(resumed_context.status, WorkflowStatus::Completed);
            let saw_middle_resume = resumed_contexts.iter().any(|context| {
                context
                    .output
                    .as_ref()
                    .and_then(|output| output.get("middle_step"))
                    == Some(&serde_json::json!("resumed"))
            });
            assert!(
                saw_middle_resume,
                "Resume stream should show middle_resume output"
            );
            let resumed_output = resumed_context
                .output
                .as_ref()
                .expect("Resumed workflow should return output");
            assert_eq!(
                resumed_output.get("outer_step"),
                Some(&serde_json::json!("after")),
                "Resume should execute after_outer"
            );
        });
    }

    /// Test for apply_schema_defaults - reproduces the issue where input values
    /// are incorrectly overwritten by schema defaults
    #[test]
    fn test_apply_schema_defaults_preserves_input_values() {
        // Schema matching listing-page-checker.yaml
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "grpcHost": {
                    "type": "string",
                    "description": "RSS crawlerのgRPCホスト"
                },
                "grpcPort": {
                    "type": "integer",
                    "description": "RSS crawlerのgRPCポート",
                    "default": 9010
                },
                "limit": {
                    "type": "integer",
                    "description": "取得するリスティングページソースの最大数",
                    "default": 100
                },
                "offset": {
                    "type": "integer",
                    "description": "取得開始位置のオフセット",
                    "default": 0
                },
                "isAsc": {
                    "type": "boolean",
                    "description": "昇順ソートするかどうか",
                    "default": true
                }
            },
            "required": []
        });

        // Input from ui-event-handler (these should NOT be overwritten)
        let input = serde_json::json!({
            "grpcHost": "rss-crawler-admin-grpc-service.news-aggregator.svc.cluster.local",
            "grpcPort": 9000,
            "limit": 200,
            "offset": 0,
            "isAsc": false,
            "maxPages": 1,
            "webdriver_url": "http://selenium-hub.selenium.svc.cluster.local:4444"
        });

        let result = WorkflowExecutor::apply_schema_defaults(input, &schema).unwrap();

        println!("Result: {}", serde_json::to_string_pretty(&result).unwrap());

        // These values should be preserved from input, NOT replaced by defaults
        assert_eq!(
            result["grpcPort"],
            serde_json::json!(9000),
            "grpcPort should be 9000, not schema default 9010"
        );
        assert_eq!(
            result["limit"],
            serde_json::json!(200),
            "limit should be 200, not schema default 100"
        );
        assert_eq!(
            result["isAsc"],
            serde_json::json!(false),
            "isAsc should be false, not schema default true"
        );
        assert_eq!(result["offset"], serde_json::json!(0), "offset should be 0");

        // These values should be preserved as-is (not in schema)
        assert_eq!(
            result["grpcHost"],
            serde_json::json!("rss-crawler-admin-grpc-service.news-aggregator.svc.cluster.local")
        );
        assert_eq!(result["maxPages"], serde_json::json!(1));
        assert_eq!(
            result["webdriver_url"],
            serde_json::json!("http://selenium-hub.selenium.svc.cluster.local:4444")
        );
    }

    /// Test for apply_schema_defaults with missing values - defaults should be applied
    #[test]
    fn test_apply_schema_defaults_applies_missing_defaults() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "limit": {
                    "type": "integer",
                    "default": 100
                },
                "isAsc": {
                    "type": "boolean",
                    "default": true
                }
            }
        });

        // Input without limit and isAsc - defaults should be applied
        let input = serde_json::json!({
            "grpcHost": "localhost"
        });

        let result = WorkflowExecutor::apply_schema_defaults(input, &schema).unwrap();

        println!(
            "Result with defaults: {}",
            serde_json::to_string_pretty(&result).unwrap()
        );

        // Defaults should be applied for missing keys
        assert_eq!(
            result["limit"],
            serde_json::json!(100),
            "limit should be default 100"
        );
        assert_eq!(
            result["isAsc"],
            serde_json::json!(true),
            "isAsc should be default true"
        );

        // Existing value should be preserved
        assert_eq!(result["grpcHost"], serde_json::json!("localhost"));
    }
}
