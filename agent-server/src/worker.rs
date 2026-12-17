//! Production WorkerExecutor backed by JobService.EnqueueForResult.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use futures::StreamExt;
use prost::Message;
use prost_reflect::MessageDescriptor;

use crate::chat::{
    RegisteredTool, WorkerError, WorkerExecutor, WorkerJob, WorkerOutput, WorkerWaitError,
};
use crate::grpc::{
    JobworkerpRpc, MAX_METHOD_SCHEMA_BYTES, ResultStream, checked_result_data,
    compile_result_descriptor, decode_job_id_header, decode_result, encode_arguments,
    ensure_result_stream_ended, proto, resolve_method, successful_output,
};
use crate::tool_registry::valid_tool_timeout;
use proto::jobworkerp::data::{JobExecutionOverrides, JobId, ResponseType};

/// The MCP_SERVER runner's result. A tool error (`isError`) is result data, not a failed job.
const MCP_SERVER_RESULT_MESSAGE: &str = "jobworkerp.runner.McpServerResult";

/// Executes only targets projected from the current ToolRegistry record.
///
/// The result streams are process-local: the EnqueueForResult stream must remain attached to the
/// instance which received it. HTTP/SSE connection lifetime is deliberately unrelated to this
/// owner, so disconnecting a client does not cancel or discard its jobs.
pub struct GrpcWorkerExecutor {
    rpc: Arc<dyn JobworkerpRpc>,
    jobs: Mutex<HashMap<i64, Arc<OwnedJob>>>,
}

struct OwnedJob {
    worker_id: i64,
    method: String,
    result_descriptor: MessageDescriptor,
    results: tokio::sync::Mutex<ResultStream>,
    pending_result: Mutex<Option<Arc<proto::jobworkerp::data::JobResult>>>,
    wait_lock: tokio::sync::Mutex<()>,
    cancel_lock: tokio::sync::Mutex<()>,
    consumed: AtomicBool,
    cancelled: AtomicBool,
}

impl GrpcWorkerExecutor {
    pub fn with_rpc(rpc: Arc<dyn JobworkerpRpc>) -> Self {
        Self {
            rpc,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub async fn connect(endpoint: impl Into<String>) -> Result<Self> {
        Ok(Self::with_rpc(
            crate::grpc::connect_jobworkerp_rpc(endpoint).await?,
        ))
    }

    async fn start_inner(
        &self,
        tool: &RegisteredTool,
        arguments: serde_json::Value,
    ) -> std::result::Result<WorkerJob, WorkerError> {
        if tool.worker_id <= 0 {
            return Err(WorkerError::Runtime(
                "registered tool has an invalid Worker ID".to_owned(),
            ));
        }
        if tool.method.trim().is_empty() {
            return Err(WorkerError::Runtime(
                "registered tool has an empty method".to_owned(),
            ));
        }
        if tool.schema_revision.trim().is_empty() {
            return Err(WorkerError::StaleSchema);
        }
        // Zero means no timeout on jobworkerp, and the range keeps the milliseconds from
        // overflowing.
        if !valid_tool_timeout(tool.timeout_secs) {
            return Err(WorkerError::Runtime(
                "registered tool has an out-of-range job timeout".to_owned(),
            ));
        }

        let worker = self
            .rpc
            .find_worker(tool.worker_id)
            .await
            .context("find registered Worker")?
            .ok_or_else(|| anyhow!("registered Worker {} was not found", tool.worker_id))?;
        let runner_id = worker
            .runner_id
            .as_ref()
            .map(|id| id.value)
            .filter(|id| *id > 0)
            .ok_or_else(|| {
                anyhow!(
                    "registered Worker {} has no valid runner ID",
                    tool.worker_id
                )
            })?;
        let runner = self
            .rpc
            .find_runner(runner_id)
            .await
            .context("find registered Worker's runner")?
            .ok_or_else(|| anyhow!("runner {runner_id} was not found"))?;

        let (method, method_schema) = resolve_method(&runner, Some(&tool.method))
            .context("resolve exact registered Worker method")?;
        if method_schema.args_proto != tool.schema_revision {
            return Err(WorkerError::StaleSchema);
        }
        if method_schema.require_client_stream {
            return Err(WorkerError::Runtime(format!(
                "registered method '{method}' requires client streaming"
            )));
        }
        if method_schema.args_proto.len() > MAX_METHOD_SCHEMA_BYTES
            || method_schema.result_proto.len() > MAX_METHOD_SCHEMA_BYTES
        {
            return Err(WorkerError::Runtime(
                "Worker method schema size limit exceeded".to_owned(),
            ));
        }

        let args = encode_arguments(&method_schema, &arguments)
            .context("validate and encode Worker arguments")?;
        let result_descriptor = compile_result_descriptor(&method_schema)
            .context("compile Worker result schema")?
            .ok_or_else(|| anyhow!("Worker result schema is missing"))?;

        let request = proto::jobworkerp::service::JobRequest {
            worker: Some(proto::jobworkerp::service::job_request::Worker::WorkerId(
                proto::jobworkerp::data::WorkerId {
                    value: tool.worker_id,
                },
            )),
            args,
            // jobworkerp takes milliseconds.
            timeout: tool.timeout_secs.map(|secs| secs * 1000),
            using: Some(method.clone()),
            overrides: Some(JobExecutionOverrides {
                response_type: Some(ResponseType::Direct as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        let response = self
            .rpc
            .enqueue_for_result(request)
            .await
            .context("enqueue Worker for direct result")?;
        let job_id = JobId {
            value: decode_job_id_header(response.job_id_header, "EnqueueForResult")?,
        };

        let owned = Arc::new(OwnedJob {
            worker_id: tool.worker_id,
            method,
            result_descriptor,
            results: tokio::sync::Mutex::new(response.results),
            pending_result: Mutex::new(None),
            wait_lock: tokio::sync::Mutex::new(()),
            cancel_lock: tokio::sync::Mutex::new(()),
            consumed: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        });
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if jobs.contains_key(&job_id.value) {
            return Err(WorkerError::Runtime(
                "EnqueueForResult reused a job ID already owned by this adapter".to_owned(),
            ));
        }
        jobs.insert(job_id.value, owned);

        Ok(WorkerJob {
            job_id: job_id.value.to_string(),
        })
    }

    fn owned_job(&self, job_id: i64) -> Option<Arc<OwnedJob>> {
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&job_id)
            .cloned()
    }

    fn remove_if_same(&self, job_id: i64, expected: &Arc<OwnedJob>) {
        let mut jobs = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if jobs
            .get(&job_id)
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            jobs.remove(&job_id);
        }
    }
}

#[async_trait]
impl WorkerExecutor for GrpcWorkerExecutor {
    async fn start(
        &self,
        tool: &RegisteredTool,
        arguments: serde_json::Value,
    ) -> std::result::Result<WorkerJob, WorkerError> {
        self.start_inner(tool, arguments).await
    }

    async fn wait(&self, job_id: &str) -> std::result::Result<serde_json::Value, WorkerError> {
        self.wait_with_ownership(job_id)
            .await
            .map(|output| output.content)
            .map_err(|error| match error {
                WorkerWaitError::Terminal(error) | WorkerWaitError::Uncertain(error) => error,
            })
    }

    async fn wait_with_ownership(
        &self,
        job_id: &str,
    ) -> std::result::Result<WorkerOutput, WorkerWaitError> {
        let job_id = parse_job_id(job_id).map_err(WorkerWaitError::Uncertain)?;
        let owned = self.owned_job(job_id).ok_or_else(|| {
            WorkerWaitError::Uncertain(WorkerError(
                "job ID is not owned by this adapter".to_owned(),
            ))
        })?;
        let _wait_guard = owned.wait_lock.lock().await;
        if owned.consumed.load(Ordering::Acquire) {
            return Err(WorkerWaitError::Terminal(WorkerError(
                "job result was already consumed".to_owned(),
            )));
        }

        let mut stream = owned.results.lock().await;
        let result = receive_result(job_id, &owned, &mut stream).await;
        match result {
            Ok(content) => {
                owned.consumed.store(true, Ordering::Release);
                drop(stream);
                drop(_wait_guard);
                self.remove_if_same(job_id, &owned);
                Ok(content)
            }
            Err(error) if error.definitive => {
                owned.consumed.store(true, Ordering::Release);
                drop(stream);
                drop(_wait_guard);
                self.remove_if_same(job_id, &owned);
                Err(WorkerWaitError::Terminal(WorkerError(format!(
                    "{:#}",
                    error.error
                ))))
            }
            Err(error) => Err(WorkerWaitError::Uncertain(WorkerError(format!(
                "{:#}",
                error.error
            )))),
        }
    }

    async fn cancel(&self, job_id: &str) -> std::result::Result<(), WorkerError> {
        let job_id = parse_job_id(job_id)?;
        let owned = self
            .owned_job(job_id)
            .ok_or_else(|| WorkerError("job ID is not owned by this adapter".to_owned()))?;
        let _cancel_guard = owned.cancel_lock.lock().await;
        if owned.cancelled.load(Ordering::Acquire) {
            return Err(WorkerError("job was already cancelled".to_owned()));
        }
        if owned.consumed.load(Ordering::Acquire) {
            return Err(WorkerError("job result was already consumed".to_owned()));
        }

        self.rpc
            .delete(JobId { value: job_id })
            .await
            .context("cancel owned Worker job")
            .map_err(|error| WorkerError(format!("{error:#}")))?;
        owned.cancelled.store(true, Ordering::Release);
        self.remove_if_same(job_id, &owned);
        Ok(())
    }

    /// Dropping the EnqueueForResult stream only ends the result subscription; jobworkerp keeps
    /// running the job.
    fn detach(&self, job_id: &str) {
        if let Ok(job_id) = parse_job_id(job_id) {
            self.jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&job_id);
        }
    }
}

fn parse_job_id(job_id: &str) -> std::result::Result<i64, WorkerError> {
    let parsed = job_id
        .parse::<i64>()
        .map_err(|_| WorkerError("job ID is malformed".to_owned()))?;
    if parsed <= 0 || parsed.to_string() != job_id {
        return Err(WorkerError("job ID is malformed".to_owned()));
    }
    Ok(parsed)
}

async fn receive_result(
    job_id: i64,
    owned: &OwnedJob,
    stream: &mut ResultStream,
) -> std::result::Result<WorkerOutput, ReceiveResultError> {
    let cached = owned
        .pending_result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let result = match cached {
        Some(result) => result,
        None => {
            let result = stream
                .next()
                .await
                .ok_or_else(|| anyhow!("job {job_id} result stream ended without a JobResult"))?
                .context("receive terminal Worker JobResult")?;
            let result = Arc::new(result);
            *owned
                .pending_result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result.clone());
            result
        }
    };
    ensure_result_stream_ended(job_id, stream.next().await)?;
    let data = checked_result_data(job_id, owned.worker_id, &owned.method, &result)?;

    decode_terminal_result(job_id, owned, data, result.encoded_len())
        .map_err(ReceiveResultError::definitive)
}

fn decode_terminal_result(
    job_id: i64,
    owned: &OwnedJob,
    data: &proto::jobworkerp::data::JobResultData,
    encoded_len: usize,
) -> Result<WorkerOutput> {
    let output = successful_output(job_id, data, encoded_len)?;
    let content = decode_result(Some(&owned.result_descriptor), output)
        .context("decode terminal Worker result")?
        .ok_or_else(|| anyhow!("job {job_id} result schema produced no JSON value"))?;
    let is_error = owned.result_descriptor.full_name() == MCP_SERVER_RESULT_MESSAGE
        && content.get("isError") == Some(&serde_json::Value::Bool(true));
    Ok(WorkerOutput { content, is_error })
}

struct ReceiveResultError {
    error: anyhow::Error,
    definitive: bool,
}

impl ReceiveResultError {
    fn uncertain(error: anyhow::Error) -> Self {
        Self {
            error,
            definitive: false,
        }
    }

    fn definitive(error: anyhow::Error) -> Self {
        Self {
            error,
            definitive: true,
        }
    }
}

impl From<anyhow::Error> for ReceiveResultError {
    fn from(error: anyhow::Error) -> Self {
        Self::uncertain(error)
    }
}
