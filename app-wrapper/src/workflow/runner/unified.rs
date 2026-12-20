//! Unified Workflow Runner implementation for app-wrapper
//!
//! This module provides a unified Workflow runner that supports 'run' and 'create' methods
//! via the `using` parameter.
//!
//! # Settings
//! Uses `WorkflowRunnerSettings` with optional `workflow_source`:
//! - If workflow_source is specified in settings, 'run' method runs it. Args that also set
//!   workflow_source are rejected unless settings enable `allow_workflow_source_override`.
//! - If workflow_source is not in settings, 'run' method args must include workflow_source
//! - 'create' method always uses workflow_source from args (ignores settings). A worker whose
//!   settings fix the workflow rejects it.

use crate::modules::AppWrapperModule;
use crate::workflow::create_workflow::CreateWorkflowRunnerImpl;
use crate::workflow::definition::workflow::WorkflowSchema;
use crate::workflow::execute::checkpoint::{
    CheckPointContext, load_resumable_checkpoint, worker_checkpoint_owner,
};
use crate::workflow::execute::context::WorkflowPosition;
use crate::workflow::execute::failure::workflow_failure;
use crate::workflow::execute::task::ExecutionId;
use crate::workflow::execute::workflow::WorkflowExecutor;
use anyhow::{Result, anyhow};
use app::module::AppModule;
use async_trait::async_trait;
use command_utils::trace::Tracing;
use command_utils::trace::attr::langfuse_keys;
use futures::stream::BoxStream;
use futures::{StreamExt, pin_mut};
use jobworkerp_base::APP_NAME;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::jobworkerp::runner::workflow_result::WorkflowStatus;
use jobworkerp_runner::jobworkerp::runner::workflow_run_args::WorkflowSource as ArgsWorkflowSource;
use jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource as SettingsWorkflowSource;
use jobworkerp_runner::jobworkerp::runner::{
    WorkflowResult, WorkflowRunArgs, WorkflowRunnerSettings,
};
use jobworkerp_runner::runner::cancellation::CancelMonitoring;
use jobworkerp_runner::runner::cancellation_helper::{
    CancelMonitoringHelper, UseCancelMonitoringHelper,
};
use jobworkerp_runner::runner::workflow_unified::{
    METHOD_CREATE, METHOD_RUN, WorkflowUnifiedRunnerSpecImpl,
};
use jobworkerp_runner::runner::{RunnerSpec, RunnerTrait};
use opentelemetry::trace::TraceContextExt;
use prost::Message;
use proto::jobworkerp::data::{
    JobData, JobId, JobResult, ResultOutputItem, RunnerType, StreamError, StreamErrorCode,
};
use proto::stream_error::{ClassifiedJobError, classified_error, error_end_item_from};
use std::collections::HashMap;
use std::sync::Arc;

/// Unified Workflow Runner implementation that supports 'run' and 'create' methods
pub struct WorkflowUnifiedRunnerImpl {
    app_wrapper_module: Arc<AppWrapperModule>,
    app_module: Arc<AppModule>,
    /// Workflow from settings (optional). When set, 'run' executes it and args may replace it
    /// only if `allow_workflow_source_override` is true.
    settings_workflow: Option<Arc<WorkflowSchema>>,
    allow_workflow_source_override: bool,
    /// Workflow context from settings (optional, pre-parsed in load()). Merged with args.workflow_context (settings keys take precedence).
    settings_workflow_context: Option<Arc<serde_json::Value>>,
    /// Set when the settings fix the workflow (see [`worker_checkpoint_owner`]).
    checkpoint_owner: Option<Arc<str>>,
    /// Create runner for 'create' method
    create_runner: CreateWorkflowRunnerImpl,
    spec: WorkflowUnifiedRunnerSpecImpl,
    cancel_helper: Option<CancelMonitoringHelper>,
    /// Executor of the non-streaming run in progress. Kept outside the run
    /// future because the worker drops that future on job timeout before
    /// calling `request_cancellation()`, which must still reach its children.
    /// (Streaming runs cover the opposite order with `CancelChildrenIfAbandoned`.)
    active_run: std::sync::Mutex<Option<Arc<WorkflowExecutor>>>,
}

/// Merge settings and args workflow contexts. Settings keys take precedence on conflict.
fn merge_workflow_contexts(
    settings_context: &Option<Arc<serde_json::Value>>,
    args_context: &Option<String>,
) -> Result<Arc<serde_json::Value>> {
    let args_map = match args_context.as_deref() {
        Some(s) => {
            let v: serde_json::Value = serde_json::from_str(s)
                .map_err(|e| anyhow!("Invalid workflow_context JSON in args: {}", e))?;
            match v {
                serde_json::Value::Object(m) => Some(m),
                _ => return Err(anyhow!("workflow_context in args must be a JSON object")),
            }
        }
        None => None,
    };

    match (settings_context, args_map) {
        (Some(settings_ctx), Some(mut args_map)) => {
            if let serde_json::Value::Object(settings_map) = settings_ctx.as_ref() {
                args_map.extend(settings_map.clone());
            }
            Ok(Arc::new(serde_json::Value::Object(args_map)))
        }
        (Some(ctx), None) => Ok(Arc::clone(ctx)),
        (None, Some(args_map)) => Ok(Arc::new(serde_json::Value::Object(args_map))),
        (None, None) => Ok(Arc::new(serde_json::Value::Object(Default::default()))),
    }
}

/// The error for what a worker with a fixed workflow refuses. It names only what was
/// refused, never the caller's value.
fn fixed_workflow_rejects(what: &str) -> anyhow::Error {
    JobWorkerError::InvalidParameter(format!(
        "{what} is not allowed: this worker's settings fix the workflow \
         (set allow_workflow_source_override in the worker settings to allow it)"
    ))
    .into()
}

fn invalid_checkpoint(message: impl std::fmt::Display) -> anyhow::Error {
    JobWorkerError::InvalidParameter(format!("from_checkpoint: {message}")).into()
}

/// Args strings that carry a value (input, resume_output): JSON if they parse,
/// otherwise the string itself.
fn json_or_string(value: &str) -> serde_json::Value {
    serde_json::from_str(value).unwrap_or_else(|_| serde_json::Value::String(value.to_string()))
}

fn is_empty_json_object(json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .is_ok_and(|v| v.as_object().is_some_and(|m| m.is_empty()))
}

/// Which workflow definition a 'run' job executes.
#[derive(Debug, PartialEq, Eq)]
enum WorkflowSourceChoice<S, A> {
    Settings(S),
    Args(A),
    Rejected,
    Missing,
}

/// A workflow fixed in settings may be replaced by the args only when the settings
/// allow it, so that callers who can enqueue jobs cannot run arbitrary workflows with
/// the worker's context (including `_secrets`).
fn select_workflow_source<S, A>(
    settings: Option<S>,
    args: Option<A>,
    allow_override: bool,
) -> WorkflowSourceChoice<S, A> {
    match (settings, args) {
        (Some(_), Some(args)) if allow_override => WorkflowSourceChoice::Args(args),
        (Some(_), Some(_)) => WorkflowSourceChoice::Rejected,
        (Some(settings), None) => WorkflowSourceChoice::Settings(settings),
        (None, Some(args)) => WorkflowSourceChoice::Args(args),
        (None, None) => WorkflowSourceChoice::Missing,
    }
}

impl WorkflowUnifiedRunnerImpl {
    pub fn new(
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
    ) -> Result<Self> {
        Ok(Self {
            app_wrapper_module,
            app_module: app_module.clone(),
            settings_workflow: None,
            allow_workflow_source_override: false,
            settings_workflow_context: None,
            checkpoint_owner: None,
            create_runner: CreateWorkflowRunnerImpl::new(app_module)?,
            spec: WorkflowUnifiedRunnerSpecImpl::new(),
            cancel_helper: None,
            active_run: Default::default(),
        })
    }

    pub fn new_with_cancel_monitoring(
        app_wrapper_module: Arc<AppWrapperModule>,
        app_module: Arc<AppModule>,
        cancel_helper: CancelMonitoringHelper,
    ) -> Result<Self> {
        Ok(Self {
            app_wrapper_module,
            app_module: app_module.clone(),
            settings_workflow: None,
            allow_workflow_source_override: false,
            settings_workflow_context: None,
            checkpoint_owner: None,
            create_runner: CreateWorkflowRunnerImpl::new_with_cancel_monitoring(
                app_module,
                cancel_helper.clone(),
            ),
            spec: WorkflowUnifiedRunnerSpecImpl::new(),
            cancel_helper: Some(cancel_helper),
            active_run: Default::default(),
        })
    }

    fn lock_active_run(&self) -> std::sync::MutexGuard<'_, Option<Arc<WorkflowExecutor>>> {
        self.active_run.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a non-streaming run is in progress or was abandoned mid-run.
    #[doc(hidden)]
    pub fn has_active_run(&self) -> bool {
        self.lock_active_run().is_some()
    }

    /// Convert SettingsWorkflowSource to ArgsWorkflowSource for unified handling
    fn convert_settings_source(source: &SettingsWorkflowSource) -> ArgsWorkflowSource {
        match source {
            SettingsWorkflowSource::WorkflowUrl(url) => {
                ArgsWorkflowSource::WorkflowUrl(url.clone())
            }
            SettingsWorkflowSource::WorkflowData(data) => {
                ArgsWorkflowSource::WorkflowData(data.clone())
            }
        }
    }

    /// The cancellation token this runner watches, if a cancel monitor is wired.
    /// Both `execute_run` and `execute_run_stream` use this to observe aborts.
    async fn optional_cancel_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        match &self.cancel_helper {
            Some(helper) => Some(helper.get_cancellation_token().await),
            None => None,
        }
    }

    /// Resolve once the token is cancelled, or never if there is no token. Lets
    /// the execution loops `select!` on cancellation uniformly whether or not a
    /// monitor is present.
    async fn await_cancel(token: &Option<tokio_util::sync::CancellationToken>) {
        match token {
            Some(t) => t.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    }

    /// How long the cancel-drain loop waits for in-flight tasks to unwind
    /// after `executor.cancel()` before giving up and synthesising a
    /// `Cancelled` result. The drain is best-effort: it lets tasks whose
    /// child jobs are already `Running` (and therefore got a broadcast
    /// cancel) finish observing the cancellation, but it must NOT depend
    /// on tasks that are blocked on `subscribe_result` for child jobs
    /// still in `Pending` — `cancel_job` only flips Pending → Cancelling
    /// and the result is not published until the dispatcher eventually
    /// pops the job. That can take up to the per-job direct-response
    /// timeout, which in workflow setups is routinely 30 minutes+, so
    /// blanket-draining the stream would defeat user-visible cancel.
    ///
    /// 2 seconds covers the common case of letting an already-running
    /// child task observe its broadcast cancel and yield a Cancelled
    /// task context, while staying within "feels immediate" for a
    /// user-initiated cancel.
    const CANCEL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

    /// Take a snapshot of the workflow context for cases where the
    /// stream did not yield a final context before the cancel-drain
    /// deadline. We must synthesise a `Cancelled` `WorkflowResult` from
    /// whatever is on `workflow_context` so the caller's job result is
    /// not silently empty.
    async fn synthesize_cancelled_result_from_executor(
        executor: &WorkflowExecutor,
    ) -> Result<WorkflowResult> {
        let ctx = executor.workflow_context.read().await;
        Self::synthesize_cancelled_result_from_context(&ctx)
    }

    /// Pure-function variant kept separate from `_from_executor` so the
    /// `Arc<RwLock<WorkflowContext>>` lock acquisition can stay in one
    /// place. Used by the synth path above and exercised directly by
    /// unit tests that build a `WorkflowContext` without spinning up a
    /// full executor.
    fn synthesize_cancelled_result_from_context(
        ctx: &crate::workflow::execute::context::WorkflowContext,
    ) -> Result<WorkflowResult> {
        let output = ctx
            .output
            .as_ref()
            .map(|o| serde_json::to_string(o.as_ref()))
            .unwrap_or_else(|| Ok(String::new()))?;
        Ok(WorkflowResult {
            id: ctx.id.to_string(),
            output,
            position: ctx.position.as_json_pointer(),
            status: WorkflowStatus::Cancelled as i32,
            error_message: Some(
                "Workflow was cancelled; in-flight tasks did not finish within the drain window"
                    .to_string(),
            ),
        })
    }

    /// Build the result reported for a workflow context. A waiting workflow reports
    /// its resume position so callers can look up the saved checkpoint.
    fn workflow_result_from_context(
        ctx: &crate::workflow::execute::context::WorkflowContext,
        output: String,
    ) -> WorkflowResult {
        WorkflowResult {
            id: ctx.id.to_string(),
            output,
            position: ctx.reported_position().as_json_pointer(),
            status: WorkflowStatus::from_str_name(ctx.status.to_string().as_str())
                .unwrap_or(WorkflowStatus::Faulted) as i32,
            error_message: if ctx.status == WorkflowStatus::Completed.into() {
                None
            } else {
                ctx.output.as_ref().map(|o| o.to_string())
            },
        }
    }

    /// Resolve the workflow to run (see `select_workflow_source`).
    /// Uses WorkflowLoader for proper URL/file loading
    async fn resolve_workflow(
        &self,
        args_source: Option<&ArgsWorkflowSource>,
    ) -> Result<Arc<WorkflowSchema>> {
        // Decide before loading so that a rejected URL is never fetched.
        match select_workflow_source(
            self.settings_workflow.as_ref(),
            args_source,
            self.allow_workflow_source_override,
        ) {
            WorkflowSourceChoice::Args(source) => {
                let workflow = self
                    .app_module
                    .workflow_loader
                    .load_workflow_source(source)
                    .await?;
                Ok(Arc::new(workflow))
            }
            WorkflowSourceChoice::Settings(workflow) => Ok(workflow.clone()),
            WorkflowSourceChoice::Rejected => {
                Err(fixed_workflow_rejects("workflow_source in args"))
            }
            WorkflowSourceChoice::Missing => Err(JobWorkerError::InvalidParameter(
                "No workflow_source specified in settings or args".to_string(),
            )
            .into()),
        }
    }

    /// Whether the settings fix the workflow, so callers may pass only its input.
    fn fixes_workflow(&self) -> bool {
        self.settings_workflow.is_some() && !self.allow_workflow_source_override
    }

    /// Resolve workflow context: merges settings and args contexts (settings keys take precedence).
    ///
    /// A worker whose settings fix the workflow refuses a context from the args: it
    /// would add variables the workflow reads, which callers who can enqueue jobs must
    /// not control. An unset or empty object context changes nothing and is accepted.
    fn resolve_workflow_context(
        &self,
        args_context: &Option<String>,
    ) -> Result<Arc<serde_json::Value>> {
        if !self.fixes_workflow() {
            return merge_workflow_contexts(&self.settings_workflow_context, args_context);
        }
        if args_context
            .as_deref()
            .is_some_and(|context| !is_empty_json_object(context))
        {
            return Err(fixed_workflow_rejects("workflow_context in args"));
        }
        merge_workflow_contexts(&self.settings_workflow_context, &None)
    }

    /// The checkpoint a 'run' resumes from, decided before the run starts so that a
    /// refused resume never starts the workflow (nor its stream).
    ///
    /// Checkpoint data from the args is used as is, except by a worker whose settings
    /// fix the workflow. Without data, the run resumes from the checkpoint saved at the
    /// position, which such a worker accepts only if its own settings saved it where
    /// the workflow waited.
    async fn resume_checkpoint(
        &self,
        workflow: &WorkflowSchema,
        args: &WorkflowRunArgs,
    ) -> Result<Option<CheckPointContext>> {
        let Some(from) = args.from_checkpoint.as_ref() else {
            return Ok(None);
        };
        let checkpoint = match &from.data {
            Some(_) if self.fixes_workflow() => {
                return Err(fixed_workflow_rejects("from_checkpoint.data in args"));
            }
            Some(data) => CheckPointContext::from_workflow_run(data, &from.position)?,
            None => {
                self.saved_checkpoint(workflow, &args.execution_id, &from.position)
                    .await?
            }
        };
        Ok(Some(match from.resume_output.as_deref() {
            Some(output) => checkpoint.with_resume_output(json_or_string(output)),
            None => checkpoint,
        }))
    }

    async fn saved_checkpoint(
        &self,
        workflow: &WorkflowSchema,
        execution_id: &Option<String>,
        position: &str,
    ) -> Result<CheckPointContext> {
        let execution_id = ExecutionId::new_opt(execution_id.clone())
            .ok_or_else(|| invalid_checkpoint("execution_id is required to resume without data"))?;
        let repository = WorkflowExecutor::checkpoint_repository_for(
            &self.app_wrapper_module,
            &self.app_module,
            workflow,
        )
        .ok_or_else(|| invalid_checkpoint("checkpointing is not enabled in the workflow"))?;
        let position = WorkflowPosition::parse(position)
            .map_err(|e| invalid_checkpoint(format!("invalid position: {e}")))?
            .as_json_pointer();
        load_resumable_checkpoint(
            repository.as_ref(),
            &execution_id,
            &workflow.document.name,
            &position,
            self.checkpoint_owner.as_deref(),
        )
        .await?
        .ok_or_else(|| {
            invalid_checkpoint(format!(
                "no checkpoint this worker can resume from at {position}"
            ))
        })
    }

    async fn init_executor(
        &self,
        workflow: Arc<WorkflowSchema>,
        input: serde_json::Value,
        execution_id: Option<ExecutionId>,
        context: Arc<serde_json::Value>,
        metadata: Arc<HashMap<String, String>>,
        checkpoint: Option<CheckPointContext>,
    ) -> Result<Arc<WorkflowExecutor>> {
        let executor = WorkflowExecutor::init(
            self.app_wrapper_module.clone(),
            self.app_module.clone(),
            workflow,
            Arc::new(input),
            execution_id,
            context,
            metadata,
            checkpoint,
        )
        .await?;
        executor
            .bind_worker_settings(
                self.settings_workflow_context.as_deref(),
                self.checkpoint_owner.clone(),
            )
            .await;
        Ok(Arc::new(executor))
    }

    /// Execute workflow run (implementation for 'run' method)
    async fn execute_run(
        &self,
        args: &WorkflowRunArgs,
        metadata: HashMap<String, String>,
    ) -> Result<Vec<u8>> {
        use opentelemetry::trace::Span;
        let mut span = Self::otel_span_from_metadata(&metadata, APP_NAME, "workflow.run");
        // Record input now, output just before drop, so Langfuse shows both columns.
        span.set_attribute(opentelemetry::KeyValue::new(
            langfuse_keys::OBSERVATION_INPUT,
            args.input.clone(),
        ));
        let cx = opentelemetry::Context::current_with_span(span);
        let execution_id = ExecutionId::new_opt(args.execution_id.clone());

        // Check for cancellation
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if token.is_cancelled() {
                return Err(anyhow!(
                    "canceled by user: {}, {:?}",
                    RunnerType::Workflow.as_str_name(),
                    args
                ));
            }
        }

        let workflow = self.resolve_workflow(args.workflow_source.as_ref()).await?;
        tracing::debug!("Workflow resolved: {:#?}", &workflow);

        let input_json = json_or_string(&args.input);
        let context_json = self.resolve_workflow_context(&args.workflow_context)?;
        let chpoint = self.resume_checkpoint(&workflow, args).await?;

        let executor = self
            .init_executor(
                workflow,
                input_json,
                execution_id,
                context_json,
                Arc::new(metadata),
                chpoint,
            )
            .await?;

        *self.lock_active_run() = Some(executor.clone());
        let result = self.drive_run(executor, cx).await;
        // Only reached when the run was not dropped mid-way; an abandoned run
        // stays registered for `request_cancellation()`.
        self.lock_active_run().take();
        result
    }

    async fn drive_run(
        &self,
        executor: Arc<WorkflowExecutor>,
        cx: opentelemetry::Context,
    ) -> Result<Vec<u8>> {
        // Watch the cancellation token alongside the workflow stream so an abort
        // takes effect at the next task boundary instead of waiting for the
        // whole workflow to finish. On cancel, `executor.cancel()` flips the
        // workflow status to Cancelled (which stops the task loop) and fans out
        // delete_job to every in-flight child job.
        let cancel_token = self.optional_cancel_token().await;

        let workflow_stream = executor.execute_workflow(Arc::new(cx.clone()));
        pin_mut!(workflow_stream);

        let mut final_context = None;
        let mut cancelled = false;
        loop {
            let next = tokio::select! {
                biased;
                _ = Self::await_cancel(&cancel_token) => {
                    executor.cancel().await;
                    cancelled = true;
                    // Bounded drain: give in-flight tasks a short window to
                    // unwind so already-running children that observe the
                    // broadcast cancel can publish a Cancelled task result.
                    // Tasks still blocked on a Pending child's
                    // subscribe_result do NOT block this loop — the per-job
                    // direct-response timeout (workflow defaults are
                    // routinely tens of minutes) would otherwise stall the
                    // user-visible cancel. See `synthesize_cancelled_result_from_executor`
                    // for the fallback path when the drain window elapses.
                    let drain_deadline = tokio::time::Instant::now() + Self::CANCEL_DRAIN_TIMEOUT;
                    while let Ok(Some(result)) = tokio::time::timeout_at(
                        drain_deadline,
                        workflow_stream.next(),
                    ).await {
                        if let Ok(context) = result {
                            final_context = Some(context);
                        }
                    }
                    break;
                }
                item = workflow_stream.next() => item,
            };
            match next {
                Some(Ok(context)) => {
                    final_context = Some(context);
                }
                Some(Err(e)) => {
                    let diagnostic = format!("Failed to execute workflow: {e:?}");
                    return Err(ClassifiedJobError::new(
                        workflow_failure(&e, &diagnostic),
                        diagnostic,
                    )
                    .into());
                }
                None => break,
            }
        }

        let r = if let Some(res) = final_context {
            tracing::info!("Workflow result: {}", res.output_string());
            Self::workflow_result_from_context(&res, serde_json::to_string(&res.output)?)
        } else if cancelled {
            // Drain window elapsed without any context being yielded.
            // Honour the cancellation by returning a synthetic Cancelled
            // result built off the executor's current workflow_context —
            // never let cancellation hang the outer job on a missing
            // result.
            tracing::warn!(
                "Workflow cancel drain window elapsed without a final context; \
                 synthesising Cancelled result from executor state"
            );
            Self::synthesize_cancelled_result_from_executor(&executor).await?
        } else {
            return Err(anyhow!("No workflow context was returned"));
        };
        // Stamp final output onto the root span before its Context is dropped.
        use opentelemetry::trace::TraceContextExt;
        cx.span().set_attribute(opentelemetry::KeyValue::new(
            langfuse_keys::OBSERVATION_OUTPUT,
            r.output.clone(),
        ));
        drop(cx);
        Ok(r.encode_to_vec())
    }

    /// Execute workflow run as stream (implementation for 'run' method streaming)
    async fn execute_run_stream(
        &self,
        args: &WorkflowRunArgs,
        metadata: HashMap<String, String>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        use opentelemetry::trace::Span;
        // Without an explicit root span here, `create_context` returns an empty Context
        // and downstream child spans end up with a zero trace_id — the trace then never
        // surfaces in Langfuse.
        let mut span = Self::otel_span_from_metadata(&metadata, APP_NAME, "workflow.run_stream");
        span.set_attribute(opentelemetry::KeyValue::new(
            langfuse_keys::OBSERVATION_INPUT,
            args.input.clone(),
        ));
        let cx = opentelemetry::Context::current_with_span(span);
        let metadata_arc = Arc::new(metadata.clone());
        let execution_id = ExecutionId::new_opt(args.execution_id.clone());

        // Check for cancellation
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if token.is_cancelled() {
                return Err(anyhow!(
                    "canceled by user: {}, {:?}",
                    RunnerType::Workflow.as_str_name(),
                    args
                ));
            }
        }

        let workflow = self.resolve_workflow(args.workflow_source.as_ref()).await?;

        let input_json = json_or_string(&args.input);
        let context_json = self.resolve_workflow_context(&args.workflow_context)?;
        let chpoint = self.resume_checkpoint(&workflow, args).await?;

        let executor = self
            .init_executor(
                workflow,
                input_json,
                execution_id,
                context_json,
                metadata_arc.clone(),
                chpoint,
            )
            .await?;

        // Wrap the source stream so cancellation is observed between items:
        // on cancel, fan out delete_job to in-flight child jobs and stop the
        // workflow (status -> Cancelled), then drain (bounded) and
        // terminate. Without this the returned BoxStream would only end when
        // the workflow finished naturally, defeating prompt cancellation;
        // without the bound the drain itself would block on tasks awaiting
        // Pending child results (see CANCEL_DRAIN_TIMEOUT for why).
        //
        // `cancel_drained_without_final` is set when the drain window
        // elapsed without the inner stream yielding any further `Ok`
        // context. The closing `.chain` below uses it to emit a synthetic
        // `Cancelled` `WorkflowResult` so subscribers never see an empty
        // stream after a cancel.
        let cancel_token = self.optional_cancel_token().await;
        let executor_for_stream = executor.clone();
        let inner_cx = Arc::new(cx.clone());
        let cancel_drained_without_final = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_drained_flag = cancel_drained_without_final.clone();
        let workflow_stream = async_stream::stream! {
            let mut abandon_guard = cancel_token.clone().map(|token| CancelChildrenIfAbandoned {
                token,
                executor: executor_for_stream.clone(),
                armed: true,
            });
            let inner = executor_for_stream.execute_workflow(inner_cx);
            futures::pin_mut!(inner);
            loop {
                let next = tokio::select! {
                    biased;
                    _ = Self::await_cancel(&cancel_token) => {
                        executor_for_stream.cancel().await;
                        if let Some(guard) = abandon_guard.as_mut() {
                            guard.armed = false;
                        }
                        let drain_deadline = tokio::time::Instant::now()
                            + Self::CANCEL_DRAIN_TIMEOUT;
                        let mut saw_ok_item = false;
                        while let Ok(Some(item)) = tokio::time::timeout_at(
                            drain_deadline,
                            inner.next(),
                        ).await {
                            if item.is_ok() {
                                saw_ok_item = true;
                            }
                            yield item;
                        }
                        if !saw_ok_item {
                            cancel_drained_flag
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        break;
                    }
                    item = inner.next() => item,
                };
                match next {
                    Some(item) => yield item,
                    None => break,
                }
            }
            if let Some(guard) = abandon_guard.as_mut() {
                guard.armed = false;
            }
        };
        // root_cx is moved into the trailing `once` future so the BoxedSpan stays
        // alive until the stream emits End — at that point the Context drops and the
        // span ends. last_output captures the most recent successful output so we can
        // stamp it onto the root span there. Faulted chunks are intentionally NOT
        // recorded so an error mid-stream doesn't blank out an earlier good value.
        let root_cx = cx;
        let last_output: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let last_output_for_then = last_output.clone();
        // Faulted/Cancelled contexts are result data; only an execution Err
        // (which makes run() fail) or a failed cancel synthesis fails the End.
        let stream_failure: Arc<std::sync::OnceLock<StreamError>> = Arc::default();
        let stream_failure_for_then = stream_failure.clone();
        let stream_failure_for_synth = stream_failure.clone();
        let executor_for_tail = executor.clone();
        let output_stream = workflow_stream
            .then(move |result| {
                let last_output = last_output_for_then.clone();
                let stream_failure = stream_failure_for_then.clone();
                async move {
                    let workflow_result = match result {
                        Ok(context) => Self::workflow_result_from_context(
                            &context,
                            serde_json::to_string(&context.output).unwrap_or_default(),
                        ),
                        Err(e) => {
                            tracing::error!("Error in workflow execution: {:?}", e);
                            let message = format!("Failed to execute workflow: {e}");
                            let _ = stream_failure.set(workflow_failure(&e, &message));
                            WorkflowResult {
                                id: "error".to_string(),
                                output: "".to_string(),
                                position: e.as_ref().instance.clone().unwrap_or_default(),
                                status: WorkflowStatus::Faulted as i32,
                                error_message: Some(message),
                            }
                        }
                    };
                    if workflow_result.status != WorkflowStatus::Faulted as i32
                        && let Ok(mut slot) = last_output.lock()
                    {
                        *slot = Some(workflow_result.output.clone());
                    }
                    ResultOutputItem {
                        item: Some(proto::jobworkerp::data::result_output_item::Item::Data(
                            workflow_result.encode_to_vec(),
                        )),
                    }
                }
            })
            // Drain elapsed without any `Ok` context: emit a synthetic
            // Cancelled result so subscribers see the cancel outcome
            // rather than an empty data stream followed by End. Skipped
            // when the workflow produced at least one context during
            // drain (the normal path).
            .chain(
                futures::stream::once(async move {
                    if cancel_drained_without_final.load(std::sync::atomic::Ordering::SeqCst) {
                        match Self::synthesize_cancelled_result_from_executor(&executor_for_tail)
                            .await
                        {
                            Ok(synth) => Some(ResultOutputItem {
                                item: Some(
                                    proto::jobworkerp::data::result_output_item::Item::Data(
                                        synth.encode_to_vec(),
                                    ),
                                ),
                            }),
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to synthesise Cancelled result on drain timeout: {:?}",
                                    e
                                );
                                let _ = stream_failure_for_synth.set(classified_error(
                                    StreamErrorCode::ExecutionFailed,
                                    format!(
                                        "Failed to synthesise the cancelled workflow result: {e}"
                                    ),
                                    RunnerType::Workflow.as_str_name(),
                                ));
                                None
                            }
                        }
                    } else {
                        None
                    }
                })
                .filter_map(|opt| async move { opt }),
            )
            .chain(futures::stream::once(async move {
                if let Some(output) = last_output.lock().ok().and_then(|s| s.clone()) {
                    use opentelemetry::trace::TraceContextExt;
                    root_cx.span().set_attribute(opentelemetry::KeyValue::new(
                        langfuse_keys::OBSERVATION_OUTPUT,
                        output,
                    ));
                }
                drop(root_cx);
                match stream_failure.get() {
                    Some(failure) => error_end_item_from(metadata, failure.clone()),
                    None => proto::stream_error::normal_end_item(metadata),
                }
            }))
            .boxed();

        Ok(output_stream)
    }
}

/// Cancels the workflow's child jobs when the run stream is dropped after its
/// job token was cancelled. The worker's stream idle timeout cancels the token
/// and then stops polling the stream, so the stream itself never observes the
/// cancel. A drop without a cancelled token (e.g. the consumer went away) is
/// not a cancellation decision and leaves the children running.
/// (Non-streaming runs cover the opposite order with `active_run`.)
struct CancelChildrenIfAbandoned {
    token: tokio_util::sync::CancellationToken,
    executor: Arc<WorkflowExecutor>,
    /// Cleared once the stream finished or handled the cancel itself.
    armed: bool,
}

impl Drop for CancelChildrenIfAbandoned {
    fn drop(&mut self) {
        if !self.armed || !self.token.is_cancelled() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let executor = self.executor.clone();
                handle.spawn(async move { executor.cancel().await });
            }
            Err(e) => tracing::warn!("Cannot cancel abandoned workflow child jobs: {e}"),
        }
    }
}

impl Tracing for WorkflowUnifiedRunnerImpl {}

impl UseCancelMonitoringHelper for WorkflowUnifiedRunnerImpl {
    fn cancel_monitoring_helper(&self) -> Option<&CancelMonitoringHelper> {
        self.cancel_helper.as_ref()
    }
}

impl RunnerSpec for WorkflowUnifiedRunnerImpl {
    fn name(&self) -> String {
        self.spec.name()
    }

    fn runner_settings_proto(&self) -> String {
        self.spec.runner_settings_proto()
    }

    fn method_proto_map(
        &self,
    ) -> std::collections::HashMap<String, proto::jobworkerp::data::MethodSchema> {
        self.spec.method_proto_map()
    }

    fn method_json_schema_map(&self) -> HashMap<String, proto::jobworkerp::data::MethodJsonSchema> {
        self.spec.method_json_schema_map()
    }

    fn settings_schema(&self) -> String {
        self.spec.settings_schema()
    }

    fn collect_stream(
        &self,
        stream: BoxStream<'static, ResultOutputItem>,
        using: Option<&str>,
    ) -> jobworkerp_runner::runner::CollectStreamFuture {
        self.spec.collect_stream(stream, using)
    }
}

#[async_trait]
impl RunnerTrait for WorkflowUnifiedRunnerImpl {
    async fn load(&mut self, settings: Vec<u8>) -> Result<()> {
        // Parse WorkflowRunnerSettings - workflow_source is optional
        if !settings.is_empty() {
            let parsed_settings =
                ProstMessageCodec::deserialize_message::<WorkflowRunnerSettings>(&settings)?;
            self.allow_workflow_source_override = parsed_settings.allow_workflow_source_override;
            self.checkpoint_owner = worker_checkpoint_owner(&settings, &parsed_settings);
            // If workflow_source is specified in settings, parse and store it
            if let Some(source) = parsed_settings.workflow_source {
                let args_source = Self::convert_settings_source(&source);
                let workflow = self
                    .app_module
                    .workflow_loader
                    .load_workflow_source(&args_source)
                    .await?;
                tracing::debug!("Workflow loaded from settings: {:#?}", &workflow);
                self.settings_workflow = Some(Arc::new(workflow));
            }
            // Parse, validate and store workflow_context from settings
            if let Some(ref ctx) = parsed_settings.workflow_context {
                let v: serde_json::Value = serde_json::from_str(ctx)
                    .map_err(|e| anyhow!("Invalid workflow_context JSON in settings: {}", e))?;
                if !v.is_object() {
                    return Err(anyhow!(
                        "workflow_context in settings must be a JSON object"
                    ));
                }
                self.settings_workflow_context = Some(Arc::new(v));
            }
        }
        // create_runner.load() is a no-op but call it for consistency
        self.create_runner.load(vec![]).await?;
        Ok(())
    }

    async fn run(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> (Result<Vec<u8>>, HashMap<String, String>) {
        match WorkflowUnifiedRunnerSpecImpl::resolve_method(using) {
            Ok(METHOD_RUN) => {
                let args = match ProstMessageCodec::deserialize_message::<WorkflowRunArgs>(arg) {
                    Ok(args) => args,
                    Err(e) => return (Err(e), metadata),
                };
                let result = self.execute_run(&args, metadata.clone()).await;
                (result, metadata)
            }
            Ok(METHOD_CREATE) if self.fixes_workflow() => {
                (Err(fixed_workflow_rejects("the create method")), metadata)
            }
            Ok(METHOD_CREATE) => self.create_runner.run(arg, metadata, None).await,
            Ok(_) => (
                Err(anyhow!("Internal error: unknown method after validation")),
                metadata,
            ),
            Err(e) => (Err(e), metadata),
        }
    }

    async fn run_stream(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        match WorkflowUnifiedRunnerSpecImpl::resolve_method(using) {
            Ok(METHOD_RUN) => {
                let args = ProstMessageCodec::deserialize_message::<WorkflowRunArgs>(arg)?;
                self.execute_run_stream(&args, metadata).await
            }
            Ok(METHOD_CREATE) if self.fixes_workflow() => {
                Err(fixed_workflow_rejects("the create method"))
            }
            Ok(METHOD_CREATE) => self.create_runner.run_stream(arg, metadata, None).await,
            Ok(_) => Err(anyhow!("Internal error: unknown method after validation")),
            Err(e) => Err(e),
        }
    }
}

#[async_trait]
impl CancelMonitoring for WorkflowUnifiedRunnerImpl {
    async fn setup_cancellation_monitoring(
        &mut self,
        job_id: JobId,
        job_data: &JobData,
    ) -> Result<Option<JobResult>> {
        if let Some(helper) = &mut self.cancel_helper {
            helper.setup_monitoring_impl(job_id, job_data).await
        } else {
            Ok(None)
        }
    }

    async fn cleanup_cancellation_monitoring(&mut self) -> Result<()> {
        if let Some(helper) = &mut self.cancel_helper {
            helper.cleanup_monitoring_impl().await
        } else {
            Ok(())
        }
    }

    async fn request_cancellation(&mut self) -> Result<()> {
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if !token.is_cancelled() {
                token.cancel();
            }
        }
        // A run abandoned by the worker (job timeout) can no longer observe the
        // token, so cancel its child jobs directly.
        let abandoned = self.lock_active_run().take();
        if let Some(executor) = abandoned {
            executor.cancel().await;
        }
        Ok(())
    }

    async fn reset_for_pooling(&mut self) -> Result<()> {
        self.lock_active_run().take();
        if let Some(helper) = &mut self.cancel_helper {
            helper.reset_for_pooling_impl().await
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jobworkerp_runner::runner::RunnerSpec;
    use serde_json::json;

    #[test]
    fn workflow_result_reports_resume_position_only_while_waiting() {
        use crate::workflow::execute::context::{
            WorkflowContext, WorkflowPosition, WorkflowStatus as Status,
        };
        use jobworkerp_runner::jobworkerp::runner::workflow_result::WorkflowStatus as Proto;

        let mut context = WorkflowContext::new_empty();
        context.position = WorkflowPosition::parse("/ROOT/do/1/wait_task").unwrap();
        context.resume_position = Some(WorkflowPosition::parse("/ROOT/do/2/resume_task").unwrap());

        context.status = Status::Waiting;
        let waiting =
            WorkflowUnifiedRunnerImpl::workflow_result_from_context(&context, "{}".into());
        assert_eq!(waiting.position, "/ROOT/do/2/resume_task");
        assert_eq!(waiting.status, Proto::Waiting as i32);

        context.status = Status::Completed;
        let completed =
            WorkflowUnifiedRunnerImpl::workflow_result_from_context(&context, "{}".into());
        assert_eq!(completed.position, "/ROOT/do/1/wait_task");
        assert_eq!(completed.error_message, None);
    }

    #[test]
    fn select_workflow_source_uses_settings_when_args_have_none() {
        for allow in [false, true] {
            assert_eq!(
                select_workflow_source(Some("settings"), None::<&str>, allow),
                WorkflowSourceChoice::Settings("settings")
            );
        }
    }

    #[test]
    fn select_workflow_source_rejects_args_replacing_settings_by_default() {
        assert_eq!(
            select_workflow_source(Some("settings"), Some("args"), false),
            WorkflowSourceChoice::Rejected
        );
    }

    #[test]
    fn select_workflow_source_lets_args_replace_settings_when_allowed() {
        assert_eq!(
            select_workflow_source(Some("settings"), Some("args"), true),
            WorkflowSourceChoice::Args("args")
        );
    }

    #[test]
    fn select_workflow_source_uses_args_when_settings_have_none() {
        for allow in [false, true] {
            assert_eq!(
                select_workflow_source(None::<&str>, Some("args"), allow),
                WorkflowSourceChoice::Args("args")
            );
        }
    }

    #[test]
    fn select_workflow_source_reports_missing_when_neither_has_one() {
        for allow in [false, true] {
            assert_eq!(
                select_workflow_source(None::<&str>, None::<&str>, allow),
                WorkflowSourceChoice::Missing
            );
        }
    }

    #[test]
    fn test_merge_both_contexts_with_overlapping_keys() {
        let settings = Some(Arc::new(json!({"source": "settings", "priority": "high"})));
        let args = Some(r#"{"source": "args", "extra": "from_args"}"#.to_string());

        let result = merge_workflow_contexts(&settings, &args).unwrap();
        let obj = result.as_object().unwrap();

        assert_eq!(obj.get("source").unwrap(), "settings");
        assert_eq!(obj.get("priority").unwrap(), "high");
        assert_eq!(obj.get("extra").unwrap(), "from_args");
        assert_eq!(obj.len(), 3);
    }

    #[test]
    fn test_merge_both_contexts_no_overlap() {
        let settings = Some(Arc::new(json!({"a": 1})));
        let args = Some(r#"{"b": 2}"#.to_string());

        let result = merge_workflow_contexts(&settings, &args).unwrap();
        let obj = result.as_object().unwrap();

        assert_eq!(obj.get("a").unwrap(), 1);
        assert_eq!(obj.get("b").unwrap(), 2);
        assert_eq!(obj.len(), 2);
    }

    #[test]
    fn test_merge_settings_only() {
        let settings = Some(Arc::new(json!({"key": "value"})));
        let result = merge_workflow_contexts(&settings, &None).unwrap();
        assert_eq!(result.as_ref(), &json!({"key": "value"}));
    }

    #[test]
    fn test_merge_args_only() {
        let args = Some(r#"{"key": "value"}"#.to_string());
        let result = merge_workflow_contexts(&None, &args).unwrap();
        assert_eq!(result.as_ref(), &json!({"key": "value"}));
    }

    #[test]
    fn test_merge_neither() {
        let result = merge_workflow_contexts(&None, &None).unwrap();
        assert_eq!(result.as_ref(), &json!({}));
    }

    #[test]
    fn test_merge_invalid_args_json() {
        let settings = Some(Arc::new(json!({"a": 1})));
        let args = Some("not json".to_string());
        assert!(merge_workflow_contexts(&settings, &args).is_err());
    }

    #[test]
    fn test_merge_non_object_args() {
        let args = Some("[1,2,3]".to_string());
        assert!(merge_workflow_contexts(&None, &args).is_err());
    }

    #[test]
    fn test_resolve_method() {
        assert!(WorkflowUnifiedRunnerSpecImpl::resolve_method(Some("run")).is_ok());
        assert!(WorkflowUnifiedRunnerSpecImpl::resolve_method(Some("create")).is_ok());
        // Default to "run" when None
        assert!(WorkflowUnifiedRunnerSpecImpl::resolve_method(None).is_ok());
        assert_eq!(
            WorkflowUnifiedRunnerSpecImpl::resolve_method(None).unwrap(),
            "run"
        );
        assert!(WorkflowUnifiedRunnerSpecImpl::resolve_method(Some("unknown")).is_err());
    }

    #[test]
    fn test_runner_spec_name() {
        let spec = WorkflowUnifiedRunnerSpecImpl::new();
        assert_eq!(spec.name(), "WORKFLOW");
    }

    #[test]
    fn test_method_proto_map_has_both_methods() {
        let spec = WorkflowUnifiedRunnerSpecImpl::new();
        let methods = spec.method_proto_map();

        assert!(methods.contains_key("run"));
        assert!(methods.contains_key("create"));
        assert_eq!(methods.len(), 2);

        // Verify schemas are not empty
        let run = methods.get("run").unwrap();
        assert!(!run.args_proto.is_empty());
        assert!(!run.result_proto.is_empty());

        let create = methods.get("create").unwrap();
        assert!(!create.args_proto.is_empty());
        assert!(!create.result_proto.is_empty());
    }

    #[test]
    fn test_method_json_schema_map_has_both_methods() {
        let spec = WorkflowUnifiedRunnerSpecImpl::new();
        let schemas = spec.method_json_schema_map();

        assert!(schemas.contains_key("run"));
        assert!(schemas.contains_key("create"));
        assert_eq!(schemas.len(), 2);

        // Verify schemas are valid JSON
        for (method_name, schema) in &schemas {
            let parsed: Result<serde_json::Value, _> = serde_json::from_str(&schema.args_schema);
            assert!(
                parsed.is_ok(),
                "Invalid JSON in args_schema for method '{}'",
                method_name
            );
        }
    }

    /// Drain-window fallback must produce a `Cancelled` `WorkflowResult`
    /// that carries the executor's current position and any partial
    /// output, so the caller never sees an empty / Faulted result after
    /// cancellation. Regression for the issue where a Pending child job
    /// kept `result_fut` parked until the per-job direct-response
    /// timeout (~tens of minutes for workflows).
    #[test]
    fn synthesize_cancelled_result_captures_partial_progress() {
        use crate::workflow::execute::context::WorkflowContext;
        let mut ctx = WorkflowContext::new_empty();
        ctx.output = Some(Arc::new(json!({"partial": true, "step": 3})));

        let r = WorkflowUnifiedRunnerImpl::synthesize_cancelled_result_from_context(&ctx)
            .expect("synth must succeed");

        assert_eq!(r.status, WorkflowStatus::Cancelled as i32);
        assert!(r.error_message.is_some());
        assert!(r.error_message.as_ref().unwrap().contains("cancel"));
        // Output is preserved (serialised JSON) so callers can inspect
        // how far the workflow progressed before the cancel.
        let parsed: serde_json::Value = serde_json::from_str(&r.output).unwrap();
        assert_eq!(parsed["partial"], json!(true));
        assert_eq!(parsed["step"], json!(3));
    }

    /// When the workflow had not produced any output yet, the synth path
    /// must still return a well-formed `Cancelled` result — output is
    /// empty rather than failing.
    #[test]
    fn synthesize_cancelled_result_handles_empty_output() {
        use crate::workflow::execute::context::WorkflowContext;
        let ctx = WorkflowContext::new_empty();

        let r = WorkflowUnifiedRunnerImpl::synthesize_cancelled_result_from_context(&ctx)
            .expect("synth must succeed");

        assert_eq!(r.status, WorkflowStatus::Cancelled as i32);
        assert_eq!(r.output, "");
        assert!(r.error_message.is_some());
    }
}
