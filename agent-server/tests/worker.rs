use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_server::{chat, tool_registry};
use async_trait::async_trait;
use futures::{StreamExt, channel::mpsc, stream};
use prost::Message;
use tonic::Status;

#[path = "../src/grpc.rs"]
#[allow(dead_code)]
mod grpc;
#[path = "../src/worker.rs"]
#[allow(dead_code)]
mod worker;

use agent_server::chat::{RegisteredTool, WorkerExecutor};
use grpc::proto::jobworkerp::{
    data::{
        JobId, JobResult, JobResultData, MethodProtoMap, MethodSchema, ResponseType, ResultOutput,
        ResultStatus, RunnerData, RunnerId, WorkerData, WorkerId,
    },
    service::{JobRequest, job_request},
};
use grpc::{JobworkerpRpc, ResultEnqueueResponse, ResultStream};
use worker::GrpcWorkerExecutor;

const INPUT_PROTO: &str = "syntax = \"proto3\"; message Args { string text = 1; }";

#[derive(Default)]
struct Calls {
    requests: Vec<JobRequest>,
    deleted: Vec<i64>,
}

struct FakeRpc {
    runner: RunnerData,
    job_id: i64,
    results: Option<Vec<JobResult>>,
    controlled_results: Option<ControlledResults>,
    calls: Arc<Mutex<Calls>>,
}

type ControlledReceiver = mpsc::UnboundedReceiver<Result<JobResult, Status>>;
type ControlledResults = Arc<Mutex<Option<(ControlledReceiver, tokio::sync::oneshot::Sender<()>)>>>;

impl FakeRpc {
    fn new(results: Option<Vec<JobResult>>) -> Self {
        let schemas = HashMap::from([(
            "run".to_owned(),
            MethodSchema {
                args_proto: INPUT_PROTO.to_owned(),
                result_proto: "syntax = \"proto3\"; message Reply { string answer = 1; }"
                    .to_owned(),
                ..Default::default()
            },
        )]);
        Self {
            runner: RunnerData {
                method_proto_map: Some(MethodProtoMap { schemas }),
                ..Default::default()
            },
            job_id: 42,
            results,
            controlled_results: None,
            calls: Arc::new(Mutex::new(Calls::default())),
        }
    }

    fn with_controlled_results(
        mut self,
    ) -> (
        Self,
        mpsc::UnboundedSender<Result<JobResult, Status>>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (sender, receiver) = mpsc::unbounded();
        let (observed_sender, observed_receiver) = tokio::sync::oneshot::channel();
        self.controlled_results = Some(Arc::new(Mutex::new(Some((receiver, observed_sender)))));
        (self, sender, observed_receiver)
    }
}

#[async_trait]
impl JobworkerpRpc for FakeRpc {
    async fn find_worker(&self, worker_id: i64) -> Result<Option<WorkerData>, Status> {
        assert_eq!(worker_id, 7);
        Ok(Some(WorkerData {
            runner_id: Some(RunnerId { value: 2 }),
            ..Default::default()
        }))
    }

    async fn find_runner(&self, runner_id: i64) -> Result<Option<RunnerData>, Status> {
        assert_eq!(runner_id, 2);
        Ok(Some(self.runner.clone()))
    }

    async fn enqueue_for_stream(
        &self,
        _request: JobRequest,
    ) -> Result<grpc::StreamEnqueueResponse, Status> {
        Err(Status::unimplemented("stream enqueue is not used"))
    }

    async fn enqueue_for_result(
        &self,
        request: JobRequest,
    ) -> Result<ResultEnqueueResponse, Status> {
        self.calls.lock().unwrap().requests.push(request);
        let controlled = self
            .controlled_results
            .as_ref()
            .and_then(|results| results.lock().unwrap().take());
        let result_stream: ResultStream = match controlled {
            Some((receiver, observed)) => Box::pin(stream::unfold(
                (receiver, Some(observed)),
                |(mut receiver, mut observed)| async move {
                    let result = receiver.next().await?;
                    if let Some(observed) = observed.take() {
                        let _ = observed.send(());
                    }
                    Some((result, (receiver, observed)))
                },
            )),
            None => match self.results.clone() {
                Some(results) => Box::pin(stream::iter(results.into_iter().map(Ok))),
                None => Box::pin(stream::pending()),
            },
        };
        Ok(ResultEnqueueResponse {
            job_id_header: Some(JobId { value: self.job_id }.encode_to_vec()),
            results: result_stream,
        })
    }

    async fn delete(&self, job_id: JobId) -> Result<(), Status> {
        self.calls.lock().unwrap().deleted.push(job_id.value);
        Ok(())
    }

    async fn find_function(
        &self,
        _function: grpc::proto::jobworkerp::function::data::FunctionUsing,
    ) -> Result<Option<grpc::proto::jobworkerp::function::data::FunctionSpecs>, Status> {
        Err(Status::unimplemented(
            "the worker executor does not resolve schemas",
        ))
    }
}

fn success_result(job_id: i64, answer: &str) -> JobResult {
    JobResult {
        data: Some(JobResultData {
            job_id: Some(JobId { value: job_id }),
            worker_id: Some(WorkerId { value: 7 }),
            using: Some("run".to_owned()),
            status: ResultStatus::Success as i32,
            output: Some(ResultOutput {
                items: encoded_reply(answer),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn encoded_reply(answer: &str) -> Vec<u8> {
    let descriptor = command_utils::protobuf::ProtobufDescriptor::new(
        "syntax = \"proto3\"; message Reply { string answer = 1; }",
    )
    .unwrap();
    command_utils::protobuf::ProtobufDescriptor::json_to_message(
        descriptor.get_messages().remove(0),
        &serde_json::json!({ "answer": answer }).to_string(),
        false,
    )
    .unwrap()
}

fn tool() -> RegisteredTool {
    RegisteredTool {
        name: "lookup".to_owned(),
        description: "Look up a value".to_owned(),
        worker_id: 7,
        method: "run".to_owned(),
        requires_approval: false,
        schema_revision: INPUT_PROTO.to_owned(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
            "additionalProperties": false
        }),
        timeout_secs: None,
        fixed_arguments: Default::default(),
    }
}

fn executor(rpc: &FakeRpc) -> GrpcWorkerExecutor {
    GrpcWorkerExecutor::with_rpc(Arc::new(FakeRpc {
        runner: rpc.runner.clone(),
        job_id: rpc.job_id,
        results: rpc.results.clone(),
        controlled_results: rpc.controlled_results.clone(),
        calls: rpc.calls.clone(),
    }))
}

#[tokio::test]
async fn start_returns_the_eager_job_id_without_waiting_for_the_result() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);

    let job = tokio::time::timeout(
        Duration::from_secs(1),
        executor.start(&tool(), serde_json::json!({ "text": "hello" })),
    )
    .await
    .expect("start must not wait for the result stream")
    .unwrap();

    assert_eq!(job.job_id, "42");
    let calls = rpc.calls.lock().unwrap();
    let request = calls.requests.first().expect("enqueue request");
    assert_eq!(request.using.as_deref(), Some("run"));
    assert_eq!(
        request.worker,
        Some(job_request::Worker::WorkerId(WorkerId { value: 7 }))
    );
    assert_eq!(
        request
            .overrides
            .as_ref()
            .and_then(|overrides| overrides.response_type),
        Some(ResponseType::Direct as i32)
    );
    // Without a tool timeout the job keeps jobworkerp's default.
    assert_eq!(request.timeout, None);
}

#[tokio::test]
async fn the_tool_timeout_is_sent_as_the_job_timeout_in_milliseconds() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);
    let timed = RegisteredTool {
        timeout_secs: Some(30),
        ..tool()
    };

    executor
        .start(&timed, serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    let calls = rpc.calls.lock().unwrap();
    let request = calls.requests.first().expect("enqueue request");
    assert_eq!(request.timeout, Some(30_000));
}

#[tokio::test]
async fn wait_decodes_one_success_result_and_rejects_a_second_wait() {
    let rpc = FakeRpc::new(Some(vec![success_result(42, "done")]));
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    assert_eq!(
        executor.wait(&job.job_id).await.unwrap(),
        serde_json::json!({ "answer": "done" })
    );
    assert!(executor.wait(&job.job_id).await.is_err());
}

const MCP_RESULT_PROTO: &str =
    include_str!("../../runner/protobuf/jobworkerp/runner/mcp_server_result.proto");

fn result_with(result_proto: &str, json: serde_json::Value) -> (FakeRpc, JobResult) {
    let descriptor = command_utils::protobuf::ProtobufDescriptor::new(result_proto).unwrap();
    let items = command_utils::protobuf::ProtobufDescriptor::json_to_message(
        descriptor.get_messages().remove(0),
        &json.to_string(),
        false,
    )
    .unwrap();
    let mut rpc = FakeRpc::new(None);
    for schema in rpc
        .runner
        .method_proto_map
        .as_mut()
        .unwrap()
        .schemas
        .values_mut()
    {
        schema.result_proto = result_proto.to_owned();
    }
    let mut result = success_result(42, "unused");
    result.data.as_mut().unwrap().output.as_mut().unwrap().items = items;
    (rpc, result)
}

async fn wait_output(result_proto: &str, json: serde_json::Value) -> chat::WorkerOutput {
    let (mut rpc, result) = result_with(result_proto, json);
    rpc.results = Some(vec![result]);
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();
    executor.wait_with_ownership(&job.job_id).await.unwrap()
}

#[tokio::test]
async fn mcp_tool_errors_are_flagged_and_keep_their_content() {
    let output = wait_output(
        MCP_RESULT_PROTO,
        serde_json::json!({"content": [{"text": {"text": "server not found"}}], "isError": true}),
    )
    .await;

    assert!(output.is_error);
    assert_eq!(
        output.content["content"][0]["text"]["text"],
        "server not found"
    );
}

#[tokio::test]
async fn successful_mcp_results_are_not_flagged() {
    let output = wait_output(
        MCP_RESULT_PROTO,
        serde_json::json!({"content": [{"text": {"text": "ok"}}], "isError": false}),
    )
    .await;

    assert!(!output.is_error);
}

#[tokio::test]
async fn an_is_error_field_of_another_result_type_is_ordinary_data() {
    let output = wait_output(
        "syntax = \"proto3\"; message Reply { bool is_error = 1; }",
        serde_json::json!({"isError": true}),
    )
    .await;

    assert!(!output.is_error);
    assert_eq!(output.content, serde_json::json!({"isError": true}));
}

#[tokio::test]
async fn a_detached_job_is_neither_awaited_nor_deleted() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    executor.detach(&job.job_id);

    assert!(executor.wait(&job.job_id).await.is_err());
    assert!(executor.cancel(&job.job_id).await.is_err());
    assert!(rpc.calls.lock().unwrap().deleted.is_empty());
}

#[tokio::test]
async fn failed_job_status_is_not_returned_as_successful_output() {
    let mut failed = success_result(42, "runner failed");
    let data = failed.data.as_mut().unwrap();
    data.status = ResultStatus::FatalError as i32;
    data.output.as_mut().unwrap().items = b"runner failed".to_vec();
    let rpc = FakeRpc::new(Some(vec![failed]));
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    let error = executor.wait(&job.job_id).await.unwrap_err();
    assert!(error.to_string().contains("status"));
    assert!(error.to_string().contains("runner failed"));
    assert!(executor.cancel(&job.job_id).await.is_err());
    assert!(rpc.calls.lock().unwrap().deleted.is_empty());
}

#[tokio::test]
async fn cancellation_deletes_only_a_job_owned_by_this_executor() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    assert!(executor.cancel("999").await.is_err());
    assert!(rpc.calls.lock().unwrap().deleted.is_empty());

    executor.cancel(&job.job_id).await.unwrap();
    assert_eq!(rpc.calls.lock().unwrap().deleted, vec![42]);
}

#[test]
fn arguments_that_name_one_field_twice_are_refused() {
    let schema = MethodSchema {
        args_proto: "syntax = \"proto3\"; message Args { int64 timeout_sec = 1; string text = 2; }"
            .to_owned(),
        ..Default::default()
    };
    for arguments in [
        serde_json::json!({"timeout_sec": 60, "timeoutSec": 9999}),
        serde_json::json!({"timeoutSec": 9999, "timeout_sec": null}),
    ] {
        let error = grpc::encode_arguments(&schema, &arguments).unwrap_err();
        assert!(format!("{error:#}").contains("same field"), "{error:#}");
    }
    assert!(
        grpc::encode_arguments(
            &schema,
            &serde_json::json!({"timeout_sec": 60, "text": "a"})
        )
        .is_ok()
    );
}

#[tokio::test]
async fn a_tool_timeout_out_of_range_is_rejected_before_enqueue() {
    // Zero would mean no timeout on jobworkerp, and a huge value would overflow milliseconds.
    for timeout_secs in [0, 86_401, u64::MAX] {
        let rpc = FakeRpc::new(None);
        let executor = executor(&rpc);
        let timed = RegisteredTool {
            timeout_secs: Some(timeout_secs),
            ..tool()
        };

        let error = executor
            .start(&timed, serde_json::json!({ "text": "hello" }))
            .await
            .unwrap_err();

        assert!(
            matches!(&error, chat::WorkerError::Runtime(_)),
            "{timeout_secs}: {error:?}"
        );
        assert!(rpc.calls.lock().unwrap().requests.is_empty());
    }
}

#[tokio::test]
async fn invalid_proto_arguments_are_rejected_before_enqueue() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);

    let error = executor
        .start(
            &tool(),
            serde_json::json!({ "text": "hello", "unexpected": true }),
        )
        .await
        .unwrap_err();

    assert!(matches!(&error, chat::WorkerError::Runtime(_)));
    assert!(error.to_string().contains("unexpected"));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn changed_method_schema_revision_is_rejected_before_enqueue() {
    let mut rpc = FakeRpc::new(None);
    rpc.runner
        .method_proto_map
        .as_mut()
        .unwrap()
        .schemas
        .get_mut("run")
        .unwrap()
        .args_proto = "syntax = \"proto3\"; message Args { string text = 2; }".to_owned();
    let executor = executor(&rpc);

    let error = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(matches!(&error, chat::WorkerError::StaleSchema));
    assert!(error.to_string().contains("schema revision"));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn oversized_changed_args_schema_is_stale_before_size_validation_or_enqueue() {
    let mut rpc = FakeRpc::new(None);
    rpc.runner
        .method_proto_map
        .as_mut()
        .unwrap()
        .schemas
        .get_mut("run")
        .unwrap()
        .args_proto = "x".repeat(512 * 1024 + 1);
    let executor = executor(&rpc);

    let error = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(matches!(error, chat::WorkerError::StaleSchema));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn changed_args_schema_and_client_stream_flag_is_stale_before_enqueue() {
    let mut rpc = FakeRpc::new(None);
    let schema = rpc
        .runner
        .method_proto_map
        .as_mut()
        .unwrap()
        .schemas
        .get_mut("run")
        .unwrap();
    schema.args_proto = "syntax = \"proto3\"; message Args { string text = 2; }".to_owned();
    schema.require_client_stream = true;
    let executor = executor(&rpc);

    let error = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(matches!(error, chat::WorkerError::StaleSchema));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn missing_method_schema_revision_is_rejected_before_enqueue() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);
    let mut missing_revision = tool();
    missing_revision.schema_revision.clear();

    let error = executor
        .start(&missing_revision, serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("schema revision"));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn unregistered_method_is_rejected_before_enqueue() {
    let rpc = FakeRpc::new(None);
    let executor = executor(&rpc);
    let mut unregistered = tool();
    unregistered.method = "execute".to_owned();

    let error = executor
        .start(&unregistered, serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("not registered"));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn oversized_result_schema_is_rejected_before_enqueue() {
    let mut rpc = FakeRpc::new(None);
    rpc.runner
        .method_proto_map
        .as_mut()
        .unwrap()
        .schemas
        .get_mut("run")
        .unwrap()
        .result_proto = "x".repeat(512 * 1024 + 1);
    let executor = executor(&rpc);

    let error = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap_err();

    assert!(error.to_string().contains("schema size limit"));
    assert!(rpc.calls.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn result_stream_must_match_its_job_and_worker_metadata() {
    let rpc = FakeRpc::new(Some(vec![success_result(41, "wrong job")]));
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    assert!(executor.wait(&job.job_id).await.is_err());
}

#[tokio::test]
async fn dropping_a_waiter_keeps_the_job_stream_for_a_later_wait() {
    let (rpc, sender, result_observed) = FakeRpc::new(None).with_controlled_results();
    let rpc_calls = rpc.calls.clone();
    let executor = Arc::new(executor(&rpc));
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    let waiter = {
        let executor = executor.clone();
        let job_id = job.job_id.clone();
        tokio::spawn(async move { executor.wait(&job_id).await })
    };
    sender
        .unbounded_send(Ok(success_result(42, "resumed")))
        .unwrap();
    result_observed.await.unwrap();
    waiter.abort();
    let _ = waiter.await;
    sender.close_channel();

    assert_eq!(
        executor.wait(&job.job_id).await.unwrap(),
        serde_json::json!({ "answer": "resumed" })
    );
    assert!(rpc_calls.lock().unwrap().deleted.is_empty());
}

#[tokio::test]
async fn result_stream_payload_is_bounded() {
    let mut oversized = success_result(42, "unused");
    oversized
        .data
        .as_mut()
        .unwrap()
        .output
        .as_mut()
        .unwrap()
        .items = vec![0; 8 * 1024 * 1024 + 1];
    let rpc = FakeRpc::new(Some(vec![oversized]));
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    let error = executor.wait(&job.job_id).await.unwrap_err();
    assert!(error.to_string().contains("limit"));
}

#[tokio::test]
async fn stream_with_no_final_result_fails_closed() {
    let rpc = FakeRpc::new(Some(Vec::new()));
    let executor = executor(&rpc);
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();

    assert!(executor.wait(&job.job_id).await.is_err());
    executor.cancel(&job.job_id).await.unwrap();
    assert_eq!(rpc.calls.lock().unwrap().deleted, vec![42]);
}

#[tokio::test]
async fn result_stream_transport_error_keeps_job_owned_for_delete_retry() {
    let (rpc, sender, result_observed) = FakeRpc::new(None).with_controlled_results();
    let calls = rpc.calls.clone();
    let executor = Arc::new(executor(&rpc));
    let job = executor
        .start(&tool(), serde_json::json!({ "text": "hello" }))
        .await
        .unwrap();
    let waiter = {
        let executor = executor.clone();
        let job_id = job.job_id.clone();
        tokio::spawn(async move { executor.wait(&job_id).await })
    };

    sender
        .unbounded_send(Err(Status::unavailable("result stream transport failed")))
        .unwrap();
    result_observed.await.unwrap();
    let error = waiter.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("transport failed"));

    executor.cancel(&job.job_id).await.unwrap();
    assert_eq!(calls.lock().unwrap().deleted, vec![42]);
}
