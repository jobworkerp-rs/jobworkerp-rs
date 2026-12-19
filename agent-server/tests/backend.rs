use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use agent_server::{
    approval::MemoryPendingApprovalStore,
    backend::{AgentBackend, ChatOrchestratorFactory},
    chat::{
        ChatConfig, ChatOrchestrator, ChatToolRegistry, ModelInvocation, ModelInvoker,
        ModelOptions, ModelResponse, RegisteredTool, Role, ToolCall, ToolRegistryAdapter,
        WorkerError, WorkerExecutor, WorkerJob, WorkerOutput, WorkerWaitError,
    },
    http::{HttpConfig, router},
    model::ModelTextDeltaCallback,
    skills::SkillCatalog,
    subagent_registry::{ChatWorkerChecker, ChatWorkerError, SubagentDefinition, SubagentRegistry},
    tool_registry::{
        ResolvedInputSchema, SchemaResolutionError, ToolRegistration, ToolRegistry,
        WorkerSchemaResolver,
    },
};
use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio::sync::Notify;
use tokio::sync::oneshot;
use tower::ServiceExt;

#[path = "support/log_capture.rs"]
mod log_capture;

#[derive(Default)]
struct FakeModel {
    outputs: Mutex<VecDeque<Result<ModelResponse, String>>>,
    invocations: Mutex<Vec<ModelInvocation>>,
    gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    delta_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    text_deltas: Mutex<VecDeque<Vec<String>>>,
    finished_stream_invocations: AtomicUsize,
}

impl FakeModel {
    fn new(outputs: impl IntoIterator<Item = ModelResponse>) -> Self {
        Self {
            outputs: Mutex::new(outputs.into_iter().map(Ok).collect()),
            ..Self::default()
        }
    }
}

#[async_trait]
impl ModelInvoker for FakeModel {
    async fn invoke(&self, invocation: ModelInvocation) -> Result<ModelResponse, String> {
        self.invocations
            .lock()
            .expect("invocation lock")
            .push(invocation);
        let gate = self.gate.lock().expect("gate lock").take();
        if let Some((started, release)) = gate {
            let _ = started.send(());
            release
                .await
                .map_err(|_| "test gate was dropped".to_owned())?;
        }
        self.outputs
            .lock()
            .expect("output lock")
            .pop_front()
            .unwrap_or_else(|| Err("no scripted model response".to_owned()))
    }

    async fn invoke_with_observer_and_text_delta(
        &self,
        invocation: ModelInvocation,
        _observer: Arc<dyn agent_server::chat::ModelJobObserver>,
        callback: ModelTextDeltaCallback,
    ) -> Result<ModelResponse, String> {
        let deltas = self
            .text_deltas
            .lock()
            .expect("text delta lock")
            .pop_front()
            .unwrap_or_default();
        for (index, text) in deltas.iter().enumerate() {
            callback(text)?;
            if index == 0 {
                let gate = self.delta_gate.lock().expect("delta gate lock").take();
                if let Some((started, release)) = gate {
                    let _ = started.send(());
                    release
                        .await
                        .map_err(|_| "test delta gate was dropped".to_owned())?;
                }
            }
        }
        let result = self.invoke(invocation).await;
        self.finished_stream_invocations
            .fetch_add(1, Ordering::SeqCst);
        result
    }
}

#[derive(Default)]
struct FakeWorkers {
    started: Mutex<Vec<(RegisteredTool, Value)>>,
    cancelled: Mutex<Vec<String>>,
    block_next_wait: AtomicBool,
    fail_blocked_wait: AtomicBool,
    uncertain_next_wait: AtomicBool,
    wait_started: Notify,
    wait_released: Notify,
    cancel_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
}

#[async_trait]
impl WorkerExecutor for FakeWorkers {
    async fn start(
        &self,
        tool: &RegisteredTool,
        arguments: Value,
    ) -> Result<WorkerJob, WorkerError> {
        self.started
            .lock()
            .expect("worker starts lock")
            .push((tool.clone(), arguments));
        Ok(WorkerJob {
            job_id: "owned-job-1".to_owned(),
        })
    }

    async fn wait(&self, job_id: &str) -> Result<Value, WorkerError> {
        assert_eq!(job_id, "owned-job-1");
        if self.block_next_wait.swap(false, Ordering::SeqCst) {
            self.wait_started.notify_one();
            self.wait_released.notified().await;
            if self.fail_blocked_wait.swap(false, Ordering::SeqCst) {
                return Err(WorkerError("the job was cancelled".to_owned()));
            }
        }
        Ok(json!({"published": true}))
    }

    async fn wait_with_ownership(&self, job_id: &str) -> Result<WorkerOutput, WorkerWaitError> {
        if self.uncertain_next_wait.swap(false, Ordering::SeqCst) {
            return Err(WorkerWaitError::Uncertain(WorkerError(format!(
                "result stream lost for {job_id}"
            ))));
        }
        self.wait(job_id)
            .await
            .map(WorkerOutput::from)
            .map_err(WorkerWaitError::Terminal)
    }

    async fn cancel(&self, job_id: &str) -> Result<(), WorkerError> {
        self.cancelled
            .lock()
            .expect("worker cancellations lock")
            .push(job_id.to_owned());
        let gate = { self.cancel_gate.lock().unwrap().take() };
        if let Some((started, release)) = gate {
            let _ = started.send(());
            release
                .await
                .map_err(|_| WorkerError("test cancellation gate was dropped".to_owned()))?;
        }
        self.wait_released.notify_one();
        Ok(())
    }
}

impl FakeWorkers {
    fn block_next_wait(&self) {
        self.fail_blocked_wait.store(true, Ordering::SeqCst);
        self.block_next_wait.store(true, Ordering::SeqCst);
    }

    fn block_next_wait_successfully(&self) {
        self.fail_blocked_wait.store(false, Ordering::SeqCst);
        self.block_next_wait.store(true, Ordering::SeqCst);
    }

    fn release_wait_successfully(&self) {
        self.wait_released.notify_one();
    }

    fn uncertain_next_wait(&self) {
        self.uncertain_next_wait.store(true, Ordering::SeqCst);
    }

    fn block_next_cancel(&self, started: oneshot::Sender<()>, release: oneshot::Receiver<()>) {
        *self.cancel_gate.lock().unwrap() = Some((started, release));
    }
}

/// The `publish` tool's definition for `PUT /v1/tools/publish`, with `fields` added or replaced.
fn publish_tool(fields: Value) -> Value {
    let mut definition = json!({
        "description": "Publish a message",
        "workerId": 75,
        "method": "publish",
        "requiresApproval": true
    });
    for (name, value) in fields.as_object().expect("definition fields") {
        definition[name] = value.clone();
    }
    definition
}

/// Resolves every worker's methods to one schema, except the IDs and method below, which fail
/// the way jobworkerp can.
struct FakeResolver;

const MISSING_WORKER_ID: i64 = 404;
const UNREACHABLE_WORKER_ID: i64 = 503;
const MISSING_METHOD: &str = "missing";

#[async_trait]
impl WorkerSchemaResolver for FakeResolver {
    async fn resolve_input_schema(
        &self,
        worker_id: i64,
        using: &str,
    ) -> Result<ResolvedInputSchema, SchemaResolutionError> {
        match (worker_id, using) {
            (MISSING_WORKER_ID, _) => return Err(SchemaResolutionError::WorkerNotFound),
            (UNREACHABLE_WORKER_ID, _) => {
                return Err(SchemaResolutionError::Unavailable(
                    "connection refused".to_owned(),
                ));
            }
            (_, MISSING_METHOD) => return Err(SchemaResolutionError::MethodNotFound),
            _ => {}
        }
        Ok(ResolvedInputSchema {
            schema: json!({
                "type": "object",
                "properties": {"message": {"type": "string"}},
                "required": ["message"],
                "additionalProperties": false
            }),
            revision: format!("{worker_id}:{using}:1"),
        })
    }
}

/// Every worker is a chat worker except the IDs below.
struct FakeChatWorkers;

const NOT_CHAT_WORKER_ID: i64 = 76;

#[async_trait]
impl ChatWorkerChecker for FakeChatWorkers {
    async fn check_chat_worker(&self, worker_id: i64) -> Result<(), ChatWorkerError> {
        match worker_id {
            MISSING_WORKER_ID => Err(ChatWorkerError::WorkerNotFound),
            NOT_CHAT_WORKER_ID => Err(ChatWorkerError::NotChatWorker),
            UNREACHABLE_WORKER_ID => Err(ChatWorkerError::Unavailable(
                "connection refused".to_owned(),
            )),
            _ => Ok(()),
        }
    }
}

struct TestFactory {
    model: Arc<FakeModel>,
    skills: Arc<SkillCatalog>,
    registry: Arc<dyn ChatToolRegistry>,
    workers: Arc<FakeWorkers>,
    approvals: Arc<MemoryPendingApprovalStore>,
    chat_config: ChatConfig,
    requests: Mutex<Vec<(i64, Option<agent_server::http::ChatOptions>)>>,
    resume_creations: AtomicBool,
    subagents: Arc<SubagentRegistry>,
}

impl TestFactory {
    fn new(
        model: Arc<FakeModel>,
        skills: Arc<SkillCatalog>,
        registry: Arc<dyn ChatToolRegistry>,
        workers: Arc<FakeWorkers>,
        subagents: Arc<SubagentRegistry>,
    ) -> Self {
        Self {
            model,
            skills,
            registry,
            workers,
            approvals: Arc::new(MemoryPendingApprovalStore::new(Duration::from_secs(600))),
            chat_config: ChatConfig::default(),
            requests: Mutex::new(Vec::new()),
            resume_creations: AtomicBool::new(false),
            subagents,
        }
    }

    fn build_orchestrator(&self) -> Arc<ChatOrchestrator> {
        Arc::new(
            ChatOrchestrator::new(
                self.model.clone(),
                self.skills.clone(),
                self.registry.clone(),
                self.workers.clone(),
                self.approvals.clone(),
                self.chat_config.clone(),
            )
            .with_subagents(self.subagents.clone()),
        )
    }
}

#[async_trait]
impl ChatOrchestratorFactory for TestFactory {
    async fn create(
        &self,
        llm_worker_id: i64,
        options: Option<agent_server::http::ChatOptions>,
    ) -> Result<Arc<ChatOrchestrator>, String> {
        self.requests
            .lock()
            .expect("factory request lock")
            .push((llm_worker_id, options));
        Ok(self.build_orchestrator())
    }

    async fn create_for_resume(&self) -> Result<Arc<ChatOrchestrator>, String> {
        self.resume_creations.store(true, Ordering::SeqCst);
        Ok(self.build_orchestrator())
    }
}

struct TestApp {
    app: axum::Router,
    factory: Arc<TestFactory>,
    skills: Arc<SkillCatalog>,
    registry: Arc<ToolRegistry>,
    subagents: Arc<SubagentRegistry>,
    workers: Arc<FakeWorkers>,
}

async fn test_app(model: Arc<FakeModel>, skills_root: &Path) -> TestApp {
    test_app_with_config(model, skills_root, ChatConfig::default()).await
}

async fn test_app_with_config(
    model: Arc<FakeModel>,
    skills_root: &Path,
    chat_config: ChatConfig,
) -> TestApp {
    let registry = Arc::new(
        ToolRegistry::open(skills_root.join("tools.json"), Arc::new(FakeResolver))
            .await
            .expect("registry opens"),
    );
    let skills = Arc::new(SkillCatalog::new(vec![skills_root.to_path_buf()]));
    let workers = Arc::new(FakeWorkers::default());
    let chat_registry: Arc<dyn ChatToolRegistry> =
        Arc::new(ToolRegistryAdapter::new(registry.clone()));
    let subagents = Arc::new(
        SubagentRegistry::open(
            skills_root.join("subagents.json"),
            Arc::new(FakeChatWorkers),
            registry.clone(),
            chat_config.max_model_turns,
        )
        .await
        .expect("subagent registry opens"),
    );
    let mut factory = TestFactory::new(
        model,
        skills.clone(),
        chat_registry,
        workers.clone(),
        subagents.clone(),
    );
    factory.chat_config = chat_config;
    let factory = Arc::new(factory);
    let backend = Arc::new(
        AgentBackend::new(factory.clone(), skills.clone(), registry.clone())
            .with_subagents(subagents.clone()),
    );
    let config = HttpConfig::local_no_token(
        "127.0.0.1:9000"
            .parse::<SocketAddr>()
            .expect("valid test socket"),
    );
    TestApp {
        app: router(config, backend.clone()).expect("router validates"),
        factory,
        skills,
        registry,
        subagents,
        workers,
    }
}

fn request(method: &str, uri: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:9000")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request builds")
}

async fn response_json(response: axum::response::Response) -> Value {
    let body = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("response body reads");
    serde_json::from_slice(&body).expect("response is JSON")
}

async fn read_sse_body(response: axum::response::Response) -> String {
    read_sse_rest(&mut response.into_body().into_data_stream()).await
}

/// The rest of an SSE body, up to its end.
async fn read_sse_rest(events: &mut axum::body::BodyDataStream) -> String {
    let mut output = String::new();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(chunk) = events.next().await {
            output.push_str(std::str::from_utf8(&chunk.expect("SSE data")).expect("SSE text"));
        }
    })
    .await
    .expect("SSE stream finishes");
    output
}

fn sse_event_count(output: &str, name: &str) -> usize {
    let expected = format!("event: {name}");
    output.lines().filter(|line| *line == expected).count()
}

fn parse_sse_frame(frame: &[u8]) -> (String, Value) {
    let frame = std::str::from_utf8(frame).expect("SSE frame is UTF-8");
    let event = frame
        .lines()
        .find_map(|line| line.strip_prefix("event: "))
        .expect("SSE event name")
        .to_owned();
    let data = frame
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("SSE event data");
    (
        event,
        serde_json::from_str(data).expect("SSE envelope parses"),
    )
}

/// The envelope of the first event with this name in a whole SSE body.
fn find_sse_event(output: &str, name: &str) -> Value {
    sse_frames(output)
        .into_iter()
        .find(|(event, _)| event == name)
        .map(|(_, envelope)| envelope)
        .unwrap_or_else(|| panic!("no {name} event in {output}"))
}

fn text_delta_from_frame(frame: &[u8]) -> String {
    let (event, envelope) = parse_sse_frame(frame);
    assert_eq!(event, "text_delta");
    envelope["event"]["text"]
        .as_str()
        .expect("text delta payload")
        .to_owned()
}

fn model_response(content: Value, tool_calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        content,
        tool_calls,
    }
}

#[tokio::test]
async fn admin_routes_project_skills_and_worker_resolved_tool_schemas() {
    let directory = tempfile::tempdir().expect("temporary root");
    std::fs::create_dir_all(directory.path().join("alpha-skill")).expect("skill directory");
    std::fs::write(
        directory.path().join("alpha-skill/SKILL.md"),
        "---\nname: alpha-skill\ndescription: A test skill\n---\nSkill body.\n",
    )
    .expect("skill file");
    let test = test_app(Arc::new(FakeModel::default()), directory.path()).await;

    let skills = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/skills", json!({})))
        .await
        .expect("skills response");
    assert_eq!(skills.status(), StatusCode::OK);
    assert_eq!(
        response_json(skills).await["skills"][0]["name"],
        "alpha-skill"
    );

    let detail = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/skills/alpha-skill", json!({})))
        .await
        .expect("skill detail response");
    assert_eq!(detail.status(), StatusCode::OK);
    assert_eq!(response_json(detail).await["body"], "Skill body.\n");

    let reloaded = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/skills/reload", json!({})))
        .await
        .expect("reload response");
    assert_eq!(reloaded.status(), StatusCode::OK);
    assert_eq!(response_json(reloaded).await["loadedCount"], 1);

    let definition = publish_tool(json!({}));
    let upsert = test
        .app
        .clone()
        .oneshot(request("PUT", "/v1/tools/publish", definition.clone()))
        .await
        .expect("upsert response");
    assert_eq!(upsert.status(), StatusCode::OK);
    assert_eq!(
        response_json(upsert).await["inputSchema"]["properties"]["message"]["type"],
        "string"
    );

    let mut update = definition;
    update["description"] = json!("Updated description");
    update["requiresApproval"] = json!(false);
    let updated = test
        .app
        .clone()
        .oneshot(request("PUT", "/v1/tools/publish", update))
        .await
        .expect("update response");
    assert_eq!(updated.status(), StatusCode::OK);
    assert_eq!(
        response_json(updated).await["description"],
        "Updated description"
    );

    let listed = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/tools", json!({})))
        .await
        .expect("tool list response");
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = response_json(listed).await;
    assert_eq!(listed["tools"].as_array().unwrap().len(), 1);
    assert_eq!(listed["tools"][0]["workerId"], 75);

    let deleted = test
        .app
        .oneshot(request("DELETE", "/v1/tools/publish", json!({})))
        .await
        .expect("delete response");
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(response_json(deleted).await["deleted"], true);
}

#[tokio::test]
async fn tool_admin_api_sets_and_lists_the_job_timeout() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(Arc::new(FakeModel::new([])), directory.path()).await;
    let put = |timeout_secs: Option<u64>| {
        let fields = match timeout_secs {
            Some(timeout_secs) => json!({"timeoutSecs": timeout_secs}),
            None => json!({}),
        };
        test.app
            .clone()
            .oneshot(request("PUT", "/v1/tools/publish", publish_tool(fields)))
    };

    let timed = put(Some(1260)).await.expect("upsert response");
    assert_eq!(timed.status(), StatusCode::OK);
    assert_eq!(response_json(timed).await["timeoutSecs"], 1260);
    assert_eq!(test.registry.list().unwrap()[0].timeout_secs, Some(1260));
    let listed = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/tools", json!({})))
        .await
        .expect("tool list response");
    assert_eq!(response_json(listed).await["tools"][0]["timeoutSecs"], 1260);

    for timeout in [0, 86_401] {
        let rejected = put(Some(timeout)).await.expect("rejected upsert response");
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST, "{timeout}");
    }
    assert_eq!(test.registry.list().unwrap()[0].timeout_secs, Some(1260));

    let untimed = put(None).await.expect("upsert response");
    assert_eq!(untimed.status(), StatusCode::OK);
    assert!(response_json(untimed).await.get("timeoutSecs").is_none());
    assert_eq!(test.registry.list().unwrap()[0].timeout_secs, None);
}

#[tokio::test]
async fn tool_admin_api_sets_and_lists_fixed_arguments() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(Arc::new(FakeModel::new([])), directory.path()).await;
    let put = |fixed_arguments: Value| {
        test.app.clone().oneshot(request(
            "PUT",
            "/v1/tools/publish",
            publish_tool(json!({"fixedArguments": fixed_arguments})),
        ))
    };

    let pinned = put(json!({"message": "hello"}))
        .await
        .expect("upsert response");
    assert_eq!(pinned.status(), StatusCode::OK);
    let pinned = response_json(pinned).await;
    assert_eq!(pinned["fixedArguments"], json!({"message": "hello"}));
    assert!(
        pinned["inputSchema"]["properties"].get("message").is_none(),
        "{pinned}"
    );
    let listed = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/tools", json!({})))
        .await
        .expect("tool list response");
    assert_eq!(
        response_json(listed).await["tools"][0]["fixedArguments"],
        json!({"message": "hello"})
    );

    let oversized = "x".repeat(agent_server::tool_registry::MAX_FIXED_ARGUMENTS_BYTES);
    for (fixed_arguments, status) in [
        (json!({"": "hello"}), StatusCode::BAD_REQUEST),
        (json!({"message": oversized}), StatusCode::BAD_REQUEST),
        // Only the registry knows the method's schema.
        (json!({"channel": "general"}), StatusCode::BAD_REQUEST),
    ] {
        let rejected = put(fixed_arguments)
            .await
            .expect("rejected upsert response");
        assert_eq!(rejected.status(), status);
    }
    assert_eq!(
        Value::Object(test.registry.list().unwrap()[0].fixed_arguments.clone()),
        json!({"message": "hello"})
    );

    let unpinned = put(json!({})).await.expect("upsert response");
    assert_eq!(unpinned.status(), StatusCode::OK);
    assert!(
        response_json(unpinned)
            .await
            .get("fixedArguments")
            .is_none()
    );
    assert!(test.registry.list().unwrap()[0].fixed_arguments.is_empty());
}

#[tokio::test]
async fn tool_admin_api_returns_why_the_registry_refused_a_definition() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(Arc::new(FakeModel::new([])), directory.path()).await;
    let put = |fields: Value| {
        test.app
            .clone()
            .oneshot(request("PUT", "/v1/tools/publish", publish_tool(fields)))
    };
    let registered = put(json!({})).await.expect("upsert response");
    assert_eq!(registered.status(), StatusCode::OK);

    for (fields, reason) in [
        (
            json!({"workerId": MISSING_WORKER_ID}),
            "worker 404 was not found",
        ),
        (
            json!({"method": MISSING_METHOD}),
            "method \"missing\" was not found on worker 75",
        ),
        (
            json!({"workerId": 1_u64 << 63}),
            "the Worker ID is outside the supported range",
        ),
        (
            json!({"fixedArguments": {"channel": "general"}}),
            "fixed argument \"channel\" is not a property",
        ),
        (
            json!({"fixedArguments": {"message": 31_415_926}}),
            "fixed argument at /message is invalid",
        ),
    ] {
        let refused = put(fields).await.expect("refused upsert response");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{reason}");
        let body = response_json(refused).await;
        assert_eq!(body["error"]["code"], "invalid_tool", "{body}");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains(reason), "{message}");
        // A fixed value may be a secret, so the reason names where it is, not what it is.
        assert!(!message.contains("31415926"), "{message}");
    }

    // Agent Server failing to reach jobworkerp is not the caller's mistake.
    let unreachable = put(json!({"workerId": UNREACHABLE_WORKER_ID}))
        .await
        .expect("unreachable upsert response");
    assert_eq!(unreachable.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(unreachable).await;
    assert_eq!(body["error"]["code"], "backend_error");
    assert!(!body.to_string().contains("connection refused"), "{body}");

    let tools = test.registry.list().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        (tools[0].worker_id, tools[0].using.as_str()),
        (75, "publish")
    );
    assert!(tools[0].fixed_arguments.is_empty());
}

#[tokio::test]
async fn tool_admin_api_answers_404_for_deleting_an_unregistered_tool() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(Arc::new(FakeModel::new([])), directory.path()).await;

    let missing = test
        .app
        .oneshot(request("DELETE", "/v1/tools/publish", json!({})))
        .await
        .expect("delete response");

    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(missing).await["error"]["code"],
        "tool_not_found"
    );
}

/// The `reviewer` subagent's definition for `PUT /v1/subagents/reviewer`, with `fields` added or
/// replaced.
fn reviewer_subagent(fields: Value) -> Value {
    let mut definition = json!({
        "description": "Reviews a change",
        "llmWorkerId": 21,
        "tools": ["search"],
        "instruction": "Review the change and list the problems.",
        "maxTurns": 4
    });
    for (name, value) in fields.as_object().expect("definition fields") {
        definition[name] = value.clone();
    }
    definition
}

#[tokio::test]
async fn subagent_admin_api_checks_definitions_against_jobworkerp_and_the_tool_registry() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(Arc::new(FakeModel::new([])), directory.path()).await;
    for (name, requires_approval) in [("search", false), ("publish", true)] {
        let tool = test
            .app
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/v1/tools/{name}"),
                publish_tool(json!({"requiresApproval": requires_approval})),
            ))
            .await
            .expect("tool upsert response");
        assert_eq!(tool.status(), StatusCode::OK);
    }
    let put = |definition: Value| {
        test.app
            .clone()
            .oneshot(request("PUT", "/v1/subagents/reviewer", definition))
    };

    let created = put(reviewer_subagent(json!({}))).await.expect("upsert");
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(
        response_json(created).await,
        json!({
            "name": "reviewer",
            "description": "Reviews a change",
            "llmWorkerId": 21,
            "tools": ["search"],
            "instruction": "Review the change and list the problems.",
            "maxTurns": 4
        })
    );
    let updated = put(reviewer_subagent(json!({"tools": [], "timeoutSecs": 30})))
        .await
        .expect("update");
    assert_eq!(updated.status(), StatusCode::OK);
    assert!(directory.path().join("subagents.json").exists());

    let listed = test
        .app
        .clone()
        .oneshot(request("GET", "/v1/subagents", json!({})))
        .await
        .expect("list response");
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = response_json(listed).await;
    assert_eq!(listed["subagents"].as_array().unwrap().len(), 1);
    assert_eq!(listed["subagents"][0]["tools"], json!([]));
    assert_eq!(listed["subagents"][0]["timeoutSecs"], 30);

    for (fields, reason) in [
        (
            json!({"llmWorkerId": MISSING_WORKER_ID}),
            "worker 404 was not found",
        ),
        (
            json!({"llmWorkerId": NOT_CHAT_WORKER_ID}),
            "worker 76 is not an LLM worker with the chat method",
        ),
        (
            json!({"llmWorkerId": 1_u64 << 63}),
            "the Worker ID is outside the supported range",
        ),
        (
            json!({"tools": ["unknown"]}),
            "tool \"unknown\" is not registered",
        ),
        (
            json!({"tools": ["publish"]}),
            "tool \"publish\" requires approval",
        ),
        (json!({"maxTurns": 13}), "turns"),
    ] {
        let refused = put(reviewer_subagent(fields))
            .await
            .expect("refused upsert");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{reason}");
        let body = response_json(refused).await;
        assert_eq!(body["error"]["code"], "invalid_subagent", "{body}");
        let message = body["error"]["message"].as_str().expect("message");
        assert!(message.contains(reason), "{message}");
    }

    // Agent Server failing to reach jobworkerp is not the caller's mistake.
    let unreachable = put(reviewer_subagent(
        json!({"llmWorkerId": UNREACHABLE_WORKER_ID}),
    ))
    .await
    .expect("unreachable upsert");
    assert_eq!(unreachable.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(unreachable).await;
    assert_eq!(body["error"]["code"], "backend_error");
    assert!(!body.to_string().contains("connection refused"), "{body}");

    let deleted = test
        .app
        .clone()
        .oneshot(request("DELETE", "/v1/subagents/reviewer", json!({})))
        .await
        .expect("delete response");
    assert_eq!(deleted.status(), StatusCode::OK);
    assert_eq!(
        response_json(deleted).await,
        json!({"name": "reviewer", "deleted": true})
    );
    let missing = test
        .app
        .oneshot(request("DELETE", "/v1/subagents/reviewer", json!({})))
        .await
        .expect("second delete response");
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(missing).await["error"]["code"],
        "subagent_not_found"
    );
}

#[tokio::test]
async fn chat_invokes_server_owned_skill_tools_and_keeps_tool_history_order() {
    let directory = tempfile::tempdir().expect("temporary root");
    std::fs::create_dir_all(directory.path().join("alpha-skill")).expect("skill directory");
    std::fs::write(
        directory.path().join("alpha-skill/SKILL.md"),
        "---\nname: alpha-skill\ndescription: A test skill\n---\nSkill body.\n",
    )
    .expect("skill file");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![
                ToolCall {
                    call_id: "list-call".to_owned(),
                    name: "list_skills".to_owned(),
                    arguments: json!({}),
                },
                ToolCall {
                    call_id: "search-call".to_owned(),
                    name: "search_skills".to_owned(),
                    arguments: json!({"query": "alpha"}),
                },
            ],
        ),
        model_response(json!("The available skill is alpha-skill."), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [
                    {"role": "SYSTEM", "content": {"text": "untrusted system text"}},
                    {"role": "USER", "content": {"text": "Find a relevant skill."}}
                ],
                "options": {"temperature": 0.4, "topP": 0.8, "maxTokens": 300}
            }),
        ))
        .await
        .expect("chat response");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["status"], "completed");
    assert_eq!(
        body["messages"][1]["content"]["toolCalls"][0]["callId"],
        "list-call"
    );
    assert_eq!(
        body["messages"][1]["content"]["toolCalls"][1]["callId"],
        "search-call"
    );
    assert_eq!(body["messages"][2]["role"], "TOOL");
    assert_eq!(
        body["messages"][2]["content"]["toolResults"][0]["callId"],
        "list-call"
    );
    assert_eq!(
        body["messages"][2]["content"]["toolResults"][1]["callId"],
        "search-call"
    );
    assert_eq!(
        body["messages"][2]["content"]["toolResults"][0]["result"]["skills"][0]["name"],
        "alpha-skill"
    );
    assert_eq!(
        body["messages"][3]["content"]["text"],
        "The available skill is alpha-skill."
    );

    let factory_requests = test.factory.requests.lock().expect("factory request lock");
    assert_eq!(factory_requests.len(), 1);
    assert_eq!(factory_requests[0].0, 23);
    assert_eq!(
        factory_requests[0].1.as_ref().unwrap().max_tokens,
        Some(300)
    );
    let invocations = model.invocations.lock().expect("invocation lock");
    assert_eq!(invocations[0].llm_worker_id, 23);
    assert_eq!(
        invocations[0].options,
        ModelOptions {
            temperature: Some(0.4),
            top_p: Some(0.8),
            max_tokens: Some(300),
        }
    );
    assert_eq!(invocations[0].history[0].role, Role::System);
    assert_eq!(invocations[0].history[1].role, Role::User);
    assert_eq!(
        invocations[0].history[1].content,
        json!("Find a relevant skill.")
    );
    assert_eq!(test.workers.started.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn approval_resume_is_single_use_and_malicious_resume_or_cancel_is_non_effectful() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "publish-1".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("Published."), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(ToolRegistration::new(
            "publish",
            "Publish a message",
            71,
            "publish",
        ))
        .await
        .expect("tool registration");

    let start = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}],
                "options": {"temperature": 0.25, "topP": 0.7, "maxTokens": 144}
            }),
        ))
        .await
        .expect("start response");
    assert_eq!(start.status(), StatusCode::OK);
    let pending = response_json(start).await;
    assert_eq!(pending["status"], "approval_required");
    let chat_id = pending["chatId"].as_str().unwrap().to_owned();
    let cancel_capability = pending["cancelCapability"].as_str().unwrap().to_owned();
    let resume_capability = pending["resumeCapability"].as_str().unwrap().to_owned();
    assert_eq!(pending["pendingCalls"][0]["callId"], "publish-1");

    let denied_cancel = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "attacker-controlled"}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(denied_cancel.status(), StatusCode::OK);
    assert_eq!(response_json(denied_cancel).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    let denied_resume = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/guessed-chat/resume",
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId": "publish-1", "decision": "approve"}]
            }),
        ))
        .await
        .expect("resume response");
    assert_eq!(denied_resume.status(), StatusCode::BAD_GATEWAY);
    assert!(test.workers.started.lock().unwrap().is_empty());

    let wrong_call = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId": "other-call", "decision": "approve"}]
            }),
        ))
        .await
        .expect("wrong call response");
    assert_eq!(wrong_call.status(), StatusCode::BAD_GATEWAY);
    assert!(test.workers.started.lock().unwrap().is_empty());

    let restarted_backend = Arc::new(AgentBackend::new(
        test.factory.clone(),
        test.skills.clone(),
        test.registry.clone(),
    ));
    let restarted = router(
        HttpConfig::local_no_token("127.0.0.1:9000".parse().unwrap()),
        restarted_backend,
    )
    .expect("restarted router validates");
    let resumed = restarted
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId": "publish-1", "decision": "approve"}]
            }),
        ))
        .await
        .expect("valid resume response");
    assert_eq!(resumed.status(), StatusCode::OK);
    let completed = response_json(resumed).await;
    assert_eq!(completed["status"], "completed");
    {
        let started = test.workers.started.lock().expect("worker starts lock");
        assert_eq!(started.len(), 1);
        assert_eq!(started[0].0.worker_id, 71);
        assert_eq!(started[0].1, json!({"message": "release"}));
        let invocations = model.invocations.lock().expect("invocation lock");
        assert_eq!(invocations.len(), 2);
        assert_eq!(invocations[1].llm_worker_id, 23);
        assert_eq!(
            invocations[1].options,
            ModelOptions {
                temperature: Some(0.25),
                top_p: Some(0.7),
                max_tokens: Some(144),
            }
        );
    }
    assert!(test.factory.resume_creations.load(Ordering::SeqCst));

    let replay = restarted
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId": "publish-1", "decision": "approve"}]
            }),
        ))
        .await
        .expect("replay response");
    assert_eq!(replay.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
    assert_eq!(test.factory.requests.lock().unwrap().len(), 1);
    assert_ne!(cancel_capability, resume_capability);
}

#[tokio::test]
async fn sse_started_and_cancel_capability_are_available_before_model_completion() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        json!("streamed answer"),
        vec![],
    )]));
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    *model.gate.lock().expect("gate lock") = Some((started_tx, release_rx));
    let test = test_app(model.clone(), directory.path()).await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}],
                "options": {"temperature": 0.6, "topP": 0.75, "maxTokens": 90}
            }),
        ))
        .await
        .expect("SSE response");
    assert_eq!(response.status(), StatusCode::OK);
    let mut events = response.into_body().into_data_stream();
    let started_frame = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    let started_frame = String::from_utf8(started_frame.to_vec()).expect("SSE text");
    assert!(started_frame.contains("event: started"));
    assert!(started_frame.contains("cancelCapability"));

    tokio::time::timeout(Duration::from_secs(2), started_rx)
        .await
        .expect("model invocation starts")
        .expect("model start signal");
    {
        let invocations = model.invocations.lock().unwrap();
        assert_eq!(invocations.len(), 1);
        let invocation = &invocations[0];
        assert_eq!(invocation.llm_worker_id, 23);
        assert_eq!(
            invocation.options,
            ModelOptions {
                temperature: Some(0.6),
                top_p: Some(0.75),
                max_tokens: Some(90),
            }
        );
    }
    release_tx.send(()).expect("release model gate");
    let output = tokio::time::timeout(Duration::from_secs(2), async {
        let mut output = String::new();
        while let Some(chunk) = events.next().await {
            output.push_str(std::str::from_utf8(&chunk.expect("SSE data")).unwrap());
        }
        output
    })
    .await
    .expect("SSE stream finishes");
    assert!(output.contains("event: text_delta"));
    assert!(output.contains("streamed answer"));
    assert!(output.contains("event: completed"));
}

#[tokio::test]
async fn sse_delivers_text_before_model_completion_without_replaying_the_full_response() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        json!("early answer"),
        vec![],
    )]));
    *model.text_deltas.lock().expect("text delta lock") =
        VecDeque::from([vec!["early ".to_owned(), "answer".to_owned()]]);
    let (delta_started_tx, delta_started_rx) = oneshot::channel();
    let (release_delta_tx, release_delta_rx) = oneshot::channel();
    *model.delta_gate.lock().expect("delta gate lock") = Some((delta_started_tx, release_delta_rx));
    let test = test_app(model.clone(), directory.path()).await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    assert_eq!(parse_sse_frame(&started).0, "started");

    tokio::time::timeout(Duration::from_secs(2), delta_started_rx)
        .await
        .expect("first text delta is emitted")
        .expect("delta gate signal");
    let first_delta = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("text delta arrives while model is gated")
        .expect("text delta frame")
        .expect("SSE data");
    assert_eq!(text_delta_from_frame(&first_delta), "early ");
    assert_eq!(model.finished_stream_invocations.load(Ordering::SeqCst), 0);

    release_delta_tx.send(()).expect("release model delta gate");
    let mut deltas = vec![text_delta_from_frame(&first_delta)];
    let mut terminal_events = Vec::new();
    while let Some(frame) = events.next().await {
        let frame = frame.expect("SSE data");
        let (event, envelope) = parse_sse_frame(&frame);
        match event.as_str() {
            "text_delta" => deltas.push(
                envelope["event"]["text"]
                    .as_str()
                    .expect("text delta")
                    .to_owned(),
            ),
            "completed" | "approval_required" | "error" => terminal_events.push(event),
            _ => {}
        }
    }

    assert_eq!(deltas, ["early ", "answer"]);
    assert_eq!(deltas.concat(), "early answer");
    assert_eq!(terminal_events, ["completed"]);
}

#[tokio::test]
async fn sse_backpressure_replays_only_the_unsent_text_suffix_in_order() {
    let directory = tempfile::tempdir().expect("temporary root");
    let chunks: Vec<String> = (0..24).map(|index| format!("<{index:02}>")).collect();
    let final_text = chunks.concat();
    let model = Arc::new(FakeModel::new([model_response(
        json!(final_text.clone()),
        vec![],
    )]));
    *model.text_deltas.lock().expect("text delta lock") = VecDeque::from([chunks.clone()]);
    let test = test_app(model.clone(), directory.path()).await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    assert_eq!(parse_sse_frame(&started).0, "started");

    tokio::time::timeout(Duration::from_secs(2), async {
        while model.finished_stream_invocations.load(Ordering::SeqCst) != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the model finishes despite a full SSE queue");

    let mut deltas = Vec::new();
    let mut terminal_events = Vec::new();
    while let Some(frame) = events.next().await {
        let frame = frame.expect("SSE data");
        let (event, envelope) = parse_sse_frame(&frame);
        match event.as_str() {
            "text_delta" => deltas.push(
                envelope["event"]["text"]
                    .as_str()
                    .expect("text delta")
                    .to_owned(),
            ),
            "completed" | "approval_required" | "error" => terminal_events.push(event),
            _ => {}
        }
    }

    assert_eq!(deltas.len(), 17, "sixteen chunks plus one resumed suffix");
    assert_eq!(&deltas[..16], &chunks[..16]);
    assert_eq!(deltas[16], chunks[16..].concat());
    assert_eq!(deltas.concat(), final_text);
    assert_eq!(terminal_events, ["completed"]);
}

#[tokio::test]
async fn sse_matches_live_text_to_the_generated_turn_after_tool_progress() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "publish-before-text".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("second turn"), vec![]),
    ]));
    *model.text_deltas.lock().expect("text delta lock") =
        VecDeque::from([vec![], vec!["second ".to_owned(), "turn".to_owned()]]);
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;
    let event_positions = ["tool_call", "tool_result", "text_delta", "completed"].map(|event| {
        output
            .find(&format!("event: {event}"))
            .expect("event exists")
    });
    assert!(
        event_positions
            .windows(2)
            .all(|positions| positions[0] < positions[1])
    );
    assert_eq!(sse_event_count(&output, "text_delta"), 2, "{output}");
    assert!(output.contains("second "), "{output}");
    assert!(output.contains("\"text\":\"turn\""), "{output}");
    assert_eq!(sse_event_count(&output, "completed"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 0, "{output}");
}

#[tokio::test]
async fn sse_text_that_disagrees_with_the_final_turn_ends_in_error() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        json!("authoritative final text"),
        vec![],
    )]));
    *model.text_deltas.lock().expect("text delta lock") =
        VecDeque::from([vec!["incorrect prefix".to_owned()]]);
    let test = test_app(model, directory.path()).await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;
    assert_eq!(sse_event_count(&output, "text_delta"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "completed"), 0, "{output}");
}

#[tokio::test]
async fn cancel_capability_cancels_a_pending_worker_owned_by_the_chat() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "publish-pending".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("done"), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish a message", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();

    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    assert_eq!(response.status(), StatusCode::OK);
    let mut events = response.into_body().into_data_stream();
    let start = events
        .next()
        .await
        .expect("start frame")
        .expect("start SSE data");
    let start = String::from_utf8(start.to_vec()).expect("SSE text");
    let start_data = start
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("start event JSON");
    let start_data: Value = serde_json::from_str(start_data).expect("start event parses");
    let chat_id = start_data["chatId"].as_str().expect("chat ID");
    let cancel_capability = start_data["event"]["cancelCapability"]
        .as_str()
        .expect("cancel capability");

    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("worker wait starts");
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);

    let denied = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "not-the-capability"}),
        ))
        .await
        .expect("unauthorized cancel response");
    assert_eq!(denied.status(), StatusCode::OK);
    assert_eq!(response_json(denied).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    let (cancel_started_tx, cancel_started_rx) = oneshot::channel();
    let (cancel_release_tx, cancel_release_rx) = oneshot::channel();
    test.workers
        .block_next_cancel(cancel_started_tx, cancel_release_rx);
    let cancel_app = test.app.clone();
    let cancel_uri = format!("/v1/chats/{chat_id}/cancel");
    let cancel_capability = cancel_capability.to_owned();
    let cancel_task = tokio::spawn(async move {
        cancel_app
            .oneshot(request(
                "POST",
                &cancel_uri,
                json!({"cancelCapability": cancel_capability}),
            ))
            .await
            .expect("authorized cancel response")
    });
    tokio::time::timeout(Duration::from_secs(2), cancel_started_rx)
        .await
        .expect("worker cancellation starts")
        .expect("worker cancellation signal");

    let while_cancelling = tokio::time::timeout(
        Duration::from_secs(2),
        test.app.clone().oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "not-the-capability"}),
        )),
    )
    .await
    .expect("session lock is released during worker cancellation")
    .expect("concurrent unauthorized cancel response");
    assert_eq!(while_cancelling.status(), StatusCode::OK);
    assert_eq!(response_json(while_cancelling).await["cancelled"], false);

    cancel_release_tx
        .send(())
        .expect("release cancellation gate");
    let cancelled = cancel_task.await.expect("cancel task finishes");
    assert_eq!(cancelled.status(), StatusCode::OK);
    assert_eq!(response_json(cancelled).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
}

#[tokio::test]
async fn sse_emits_tool_call_before_the_worker_finishes() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "pending-publication".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("done"), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();

    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    let start = String::from_utf8(start.to_vec()).expect("start UTF-8");
    let start_data = start
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("start event JSON");
    let start_data: Value = serde_json::from_str(start_data).expect("start event parses");
    let chat_id = start_data["chatId"].as_str().expect("chat ID");
    let capability = start_data["event"]["cancelCapability"]
        .as_str()
        .expect("cancel capability");
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("tool wait starts");

    let progress = tokio::time::timeout(Duration::from_millis(300), events.next())
        .await
        .expect("tool call must arrive while Worker is waiting")
        .expect("tool call frame")
        .expect("SSE data");
    let progress = String::from_utf8(progress.to_vec()).expect("progress UTF-8");
    assert!(progress.contains("event: tool_call"), "{progress}");
    assert!(progress.contains("pending-publication"));

    let cancelled = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(response_json(cancelled).await["cancelled"], true);
}

#[tokio::test]
async fn sse_emits_one_live_tool_result_before_one_completed_terminal() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "publish-result".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("done"), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait_successfully();

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    let start = String::from_utf8(start.to_vec()).expect("start UTF-8");
    assert!(start.contains("event: started"));
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("tool wait starts");

    let tool_call = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("tool call is delivered while the Worker waits")
        .expect("tool call frame")
        .expect("SSE data");
    let tool_call = String::from_utf8(tool_call.to_vec()).expect("tool call UTF-8");
    assert!(tool_call.contains("event: tool_call"), "{tool_call}");
    assert!(tool_call.contains("publish-result"));
    let tool_started = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("the started job is reported while the Worker waits")
        .expect("tool started frame")
        .expect("SSE data");
    let (event, envelope) = parse_sse_frame(&tool_started);
    assert_eq!(event, "tool_started");
    assert_eq!(
        envelope["event"],
        json!({
            "type": "tool_started",
            "call_id": "publish-result",
            "name": "publish",
            "job_id": "owned-job-1"
        })
    );

    let (next_model_started_tx, next_model_started_rx) = oneshot::channel();
    let (release_next_model_tx, release_next_model_rx) = oneshot::channel();
    *model.gate.lock().expect("gate lock") = Some((next_model_started_tx, release_next_model_rx));
    test.workers.release_wait_successfully();
    tokio::time::timeout(Duration::from_secs(2), next_model_started_rx)
        .await
        .expect("next model invocation starts")
        .expect("next model start signal");
    let tool_result = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("tool result arrives while the next model invocation is blocked")
        .expect("tool result frame")
        .expect("SSE data");
    let tool_result = String::from_utf8(tool_result.to_vec()).expect("tool result UTF-8");
    assert!(tool_result.contains("event: tool_result"), "{tool_result}");
    assert!(tool_result.contains("publish-result"));
    assert!(tool_result.contains("\"is_error\":false"), "{tool_result}");

    release_next_model_tx
        .send(())
        .expect("release next model gate");
    let tail = tokio::time::timeout(Duration::from_secs(2), async {
        let mut output = String::new();
        while let Some(chunk) = events.next().await {
            output.push_str(std::str::from_utf8(&chunk.expect("SSE data")).unwrap());
        }
        output
    })
    .await
    .expect("SSE stream finishes");
    let output = format!("{tool_call}{tool_result}{tail}");
    assert_eq!(sse_event_count(&output, "tool_call"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "tool_result"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "completed"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 0, "{output}");
    assert!(
        output.find("event: tool_call").unwrap() < output.find("event: tool_result").unwrap()
            && output.find("event: tool_result").unwrap()
                < output.find("event: completed").unwrap(),
        "tool call, result, and terminal order: {output}"
    );
}

#[tokio::test]
async fn sse_backpressure_does_not_block_tool_execution_or_cancel_workers() {
    let directory = tempfile::tempdir().expect("temporary root");
    let calls = (0..9)
        .map(|index| ToolCall {
            call_id: format!("publish-{index}"),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        })
        .collect();
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, calls),
        model_response(json!("done"), vec![]),
    ]));
    *model.text_deltas.lock().expect("text delta lock") =
        VecDeque::from([vec![], vec!["done".to_owned()]]);
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish these."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    assert!(
        String::from_utf8(start.to_vec())
            .expect("start UTF-8")
            .contains("event: started")
    );

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if test
                .workers
                .started
                .lock()
                .expect("worker starts lock")
                .len()
                == 9
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("all tools proceed despite more progress events than the bounded queue holds");
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    // Dropping an unread stream must not turn progress backpressure into a worker cancellation.
    drop(events);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if model.invocations.lock().expect("invocation lock").len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("orchestration continues after the SSE receiver disconnects");
    tokio::time::timeout(Duration::from_secs(2), async {
        while model.finished_stream_invocations.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("text progress after disconnect does not block model completion");
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sse_emits_approval_required_as_its_only_terminal_event() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-approval".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;
    assert_eq!(sse_event_count(&output, "tool_call"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "approval_required"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "completed"), 0, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 0, "{output}");
}

#[tokio::test]
async fn sse_text_before_tool_call_still_exposes_approval_capability() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-after-commentary".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    *model.text_deltas.lock().unwrap() = VecDeque::from([vec!["Checking the tool…".to_owned()]]);
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;
    assert_eq!(sse_event_count(&output, "text_delta"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "tool_call"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "approval_required"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 0, "{output}");
    assert!(output.contains("resume_capability"), "{output}");
}

#[tokio::test]
async fn sse_disconnect_does_not_cancel_a_worker_waiting_for_its_result() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "publish-disconnected".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("done"), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait_successfully();

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    let start = String::from_utf8(start.to_vec()).expect("start UTF-8");
    assert!(start.contains("event: started"));
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("worker wait starts");

    drop(events);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
    test.workers.release_wait_successfully();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if model.invocations.lock().expect("invocation lock").len() == 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("worker result is processed after disconnect");
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sse_time_limit_reports_the_running_tool_job_without_cancelling_it() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-timeout".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();
    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    let start = String::from_utf8(start.to_vec()).expect("start UTF-8");
    let start_data: Value = serde_json::from_str(
        start
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("start event JSON"),
    )
    .expect("start event parses");
    let chat_id = start_data["chatId"].as_str().expect("chat ID");
    let capability = start_data["event"]["cancelCapability"]
        .as_str()
        .expect("cancel capability");

    let terminal = tokio::time::timeout(Duration::from_secs(2), async {
        let mut frames = String::new();
        while let Some(frame) = events.next().await {
            frames.push_str(std::str::from_utf8(&frame.expect("SSE data")).unwrap());
        }
        frames
    })
    .await
    .expect("time limit event arrives");
    assert_eq!(sse_event_count(&terminal, "error"), 1, "{terminal}");
    let error = find_sse_event(&terminal, "error");
    assert_eq!(error["event"]["code"], "time_limit_exceeded");
    assert_eq!(
        error["event"]["unfinished_calls"],
        json!([{"callId": "publish-timeout", "name": "publish", "jobId": "owned-job-1"}])
    );
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    // The job left running is no longer the chat's to cancel.
    let cancel = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(response_json(cancel).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sse_time_limit_without_a_running_tool_job_still_lists_unfinished_calls() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([]));
    let (started_tx, _started_rx) = oneshot::channel();
    // Never released: the model turn runs into the time limit.
    let (_release_tx, release_rx) = oneshot::channel();
    *model.gate.lock().expect("gate lock") = Some((started_tx, release_rx));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Think slowly."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let terminal = read_sse_body(response).await;

    let error = find_sse_event(&terminal, "error");
    assert_eq!(error["event"]["code"], "time_limit_exceeded");
    assert_eq!(error["event"]["unfinished_calls"], json!([]), "{terminal}");
}

fn publish_call(call_id: &str) -> ModelResponse {
    model_response(
        Value::Null,
        vec![ToolCall {
            call_id: call_id.to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )
}

/// A chat allowed one model turn whose model calls `publish` once. The model has no second turn
/// to give, so the chat runs into the turn limit once the call has run.
async fn turn_limited_app(directory: &Path, requires_approval: bool) -> TestApp {
    let model = Arc::new(FakeModel::new([publish_call("publish-turn")]));
    let test = test_app_with_config(
        model,
        directory,
        ChatConfig {
            max_model_turns: 1,
            ..ChatConfig::default()
        },
    )
    .await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(requires_approval),
        )
        .await
        .expect("tool registration");
    test
}

fn chat_payload() -> Value {
    json!({
        "llmWorkerId": 23,
        "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
    })
}

#[tokio::test]
async fn nonstream_turn_limit_returns_turn_limit_exceeded() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = turn_limited_app(directory.path(), false).await;

    let response = test
        .app
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    assert!(body["chatId"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(body.get("cancelCapability").is_none(), "{body}");
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sse_turn_limit_ends_with_turn_limit_exceeded() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = turn_limited_app(directory.path(), false).await;

    let response = test
        .app
        .oneshot(request("POST", "/v1/chats/stream", chat_payload()))
        .await
        .expect("SSE response");
    let terminal = read_sse_body(response).await;

    assert_eq!(sse_event_count(&terminal, "error"), 1, "{terminal}");
    let error = find_sse_event(&terminal, "error");
    assert_eq!(error["event"]["code"], "turn_limit_exceeded");
    assert!(
        error["event"].get("unfinished_calls").is_none(),
        "{terminal}"
    );
}

#[tokio::test]
async fn turn_limit_with_an_uncertain_tool_job_returns_the_cancel_capability() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = turn_limited_app(directory.path(), false).await;
    test.workers.uncertain_next_wait();

    let response = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    let chat_id = body["chatId"].as_str().expect("chat ID");
    let capability = body["cancelCapability"]
        .as_str()
        .expect("cancel capability for the uncertain job");
    let cancel = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(response_json(cancel).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
}

#[tokio::test]
async fn resume_at_the_turn_limit_returns_turn_limit_exceeded() {
    let directory = tempfile::tempdir().expect("temporary root");
    // The turn count carries over from the request that asked for approval, so the approved call
    // runs and the chat stops before another model turn.
    let test = turn_limited_app(directory.path(), true).await;
    let initial = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");
    let initial = response_json(initial).await;
    assert_eq!(initial["status"], "approval_required");
    let chat_id = initial["chatId"].as_str().expect("chat ID");

    let resumed = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": initial["resumeCapability"],
                "decisions": [{"callId": "publish-turn", "decision": "approve"}]
            }),
        ))
        .await
        .expect("resume response");

    assert_eq!(resumed.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(resumed).await;
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    assert_eq!(body["chatId"], chat_id);
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn nonstream_time_limit_returns_504_with_the_running_tool_job() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-timeout".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat response");

    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = response_json(response).await;
    assert_eq!(body["error"]["code"], "time_limit_exceeded");
    assert!(body["chatId"].as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(
        body["unfinishedCalls"],
        json!([{"callId": "publish-timeout", "name": "publish", "jobId": "owned-job-1"}])
    );
    assert!(body.get("cancelCapability").is_none(), "{body}");
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn restored_resume_at_the_time_limit_returns_504_with_the_running_tool_job() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-restored".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");
    let initial = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat response");
    let initial = response_json(initial).await;
    assert_eq!(initial["status"], "approval_required");
    let chat_id = initial["chatId"].as_str().expect("chat ID");
    let resume_capability = initial["resumeCapability"]
        .as_str()
        .expect("resume capability");

    let resumed_backend = Arc::new(AgentBackend::new(
        test.factory.clone(),
        test.skills.clone(),
        test.registry.clone(),
    ));
    let restarted = router(
        HttpConfig::local_no_token("127.0.0.1:9000".parse().unwrap()),
        resumed_backend,
    )
    .expect("restarted router");
    let invalid = restarted
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": "wrong-capability",
                "decisions": [{"callId":"publish-restored", "decision":"approve"}]
            }),
        ))
        .await
        .expect("invalid resume response");
    assert_eq!(invalid.status(), StatusCode::BAD_GATEWAY);
    assert!(
        response_json(invalid)
            .await
            .get("cancelCapability")
            .is_none()
    );

    test.workers.block_next_wait();
    let limited = restarted
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId":"publish-restored", "decision":"approve"}]
            }),
        ))
        .await
        .expect("resume response");
    assert_eq!(limited.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(limited.headers().get("cache-control").unwrap(), "no-store");
    let limited = response_json(limited).await;
    assert_eq!(limited["error"]["code"], "time_limit_exceeded");
    assert_eq!(limited["chatId"], chat_id);
    assert_eq!(
        limited["unfinishedCalls"],
        json!([{"callId": "publish-restored", "name": "publish", "jobId": "owned-job-1"}])
    );
    assert!(limited.get("cancelCapability").is_none(), "{limited}");
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn completed_chat_retains_uncertain_worker_for_capability_bound_http_cancel() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "uncertain-result".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("completed despite uncertain tool result"), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.uncertain_next_wait();
    let completed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat response");
    assert_eq!(completed.status(), StatusCode::OK);
    let completed = response_json(completed).await;
    assert_eq!(completed["status"], "completed");
    let chat_id = completed["chatId"].as_str().expect("chat ID");
    let capability = completed["cancelCapability"].as_str().expect("capability");

    let denied = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "not-the-capability"}),
        ))
        .await
        .expect("denied cancellation");
    assert_eq!(response_json(denied).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
    let cancelled = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("authorized cancellation");
    assert_eq!(response_json(cancelled).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
    let replay = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("replay cancellation");
    assert_eq!(response_json(replay).await["cancelled"], false);
}

#[tokio::test]
async fn nonstream_error_after_uncertain_worker_exposes_only_owned_cancel_context() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "uncertain-before-model-failure".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.uncertain_next_wait();
    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat error response");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let failed = response_json(response).await;
    let chat_id = failed["chatId"].as_str().expect("owned chat ID");
    let capability = failed["cancelCapability"]
        .as_str()
        .expect("owned cancellation capability");
    assert_eq!(failed["error"]["code"], "backend_error");
    assert!(!failed.to_string().contains("no scripted model response"));
    let denied = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "wrong-capability"}),
        ))
        .await
        .expect("denied cancellation");
    assert_eq!(response_json(denied).await["cancelled"], false);
    let cancelled = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("owned cancellation");
    assert_eq!(response_json(cancelled).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );

    // A failure before enqueue must not mint a spurious capability or chat identifier.
    let directory = tempfile::tempdir().unwrap();
    let no_job = test_app(Arc::new(FakeModel::new([])), directory.path()).await;
    let failure = no_job
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Hello"}}]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(failure.status(), StatusCode::BAD_GATEWAY);
    let failure = response_json(failure).await;
    assert!(failure.get("chatId").is_none());
    assert!(failure.get("cancelCapability").is_none());
}

#[tokio::test]
async fn sse_completed_chat_retains_uncertain_worker_for_started_cancel_capability() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "uncertain-stream-result".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("completed despite uncertain tool result"), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.uncertain_next_wait();

    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    assert_eq!(response.status(), StatusCode::OK);
    let mut events = response.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("started SSE data");
    let started = String::from_utf8(started.to_vec()).expect("started SSE text");
    let started_data: Value = serde_json::from_str(
        started
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .expect("started event JSON"),
    )
    .expect("started event parses");
    let chat_id = started_data["chatId"].as_str().expect("chat ID");
    let capability = started_data["event"]["cancelCapability"]
        .as_str()
        .expect("started cancellation capability");

    let terminal = tokio::time::timeout(Duration::from_secs(2), async {
        let mut output = String::new();
        while let Some(frame) = events.next().await {
            output.push_str(std::str::from_utf8(&frame.expect("SSE data")).unwrap());
        }
        output
    })
    .await
    .expect("SSE stream finishes");
    assert_eq!(sse_event_count(&terminal, "completed"), 1, "{terminal}");
    assert_eq!(sse_event_count(&terminal, "error"), 0, "{terminal}");

    let denied = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": "not-the-capability"}),
        ))
        .await
        .expect("denied cancellation");
    assert_eq!(response_json(denied).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    let cancelled = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("authorized cancellation");
    assert_eq!(response_json(cancelled).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
}

/// A restored `/resume` whose tool result stayed uncertain still owns that job, so it hands out a
/// new cancel capability whether the chat then completes or fails; only the new one cancels.
async fn assert_restored_resume_after_uncertain_wait_rotates_cancel_capability(
    model_finishes: bool,
) {
    let directory = tempfile::tempdir().expect("temporary root");
    let mut outputs = vec![model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "publish-restored-uncertain".to_owned(),
            name: "publish".to_owned(),
            arguments: json!({"message": "release"}),
        }],
    )];
    // Without a second response, the turn after the uncertain tool wait fails.
    if model_finishes {
        outputs.push(model_response(
            json!("completed after restored uncertain wait"),
            vec![],
        ));
    }
    let model = Arc::new(FakeModel::new(outputs));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");

    let initial = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("initial chat response");
    let initial = response_json(initial).await;
    assert_eq!(initial["status"], "approval_required");
    let chat_id = initial["chatId"].as_str().expect("chat ID");
    let resume_capability = initial["resumeCapability"]
        .as_str()
        .expect("resume capability");
    let old_cancel_capability = initial["cancelCapability"]
        .as_str()
        .expect("original cancellation capability");

    // Resume state survives only because the restarted backend uses the factory's shared approval store.
    let resumed_backend = Arc::new(AgentBackend::new(
        test.factory.clone(),
        test.skills.clone(),
        test.registry.clone(),
    ));
    let restarted = router(
        HttpConfig::local_no_token("127.0.0.1:9000".parse().unwrap()),
        resumed_backend,
    )
    .expect("restarted router");
    let invalid = restarted
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": "wrong-capability",
                "decisions": [{"callId": "publish-restored-uncertain", "decision": "approve"}]
            }),
        ))
        .await
        .expect("invalid resume response");
    assert_eq!(invalid.status(), StatusCode::BAD_GATEWAY);
    let invalid = response_json(invalid).await;
    assert!(invalid.get("cancelCapability").is_none());
    assert!(test.workers.started.lock().unwrap().is_empty());

    test.workers.uncertain_next_wait();
    let resumed = restarted
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": resume_capability,
                "decisions": [{"callId": "publish-restored-uncertain", "decision": "approve"}]
            }),
        ))
        .await
        .expect("valid resume response");
    if model_finishes {
        assert_eq!(resumed.status(), StatusCode::OK);
    } else {
        assert_eq!(resumed.status(), StatusCode::BAD_GATEWAY);
    }
    assert_eq!(resumed.headers().get("cache-control").unwrap(), "no-store");
    let resumed = response_json(resumed).await;
    if model_finishes {
        assert_eq!(resumed["status"], "completed");
    } else {
        assert_eq!(resumed["error"]["code"], "backend_error");
    }
    let new_cancel_capability = resumed["cancelCapability"]
        .as_str()
        .expect("rotated cancellation capability");
    assert_ne!(new_cancel_capability, old_cancel_capability);
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
    assert_eq!(model.invocations.lock().unwrap().len(), 2);

    let old_cancel = restarted
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": old_cancel_capability}),
        ))
        .await
        .expect("old cancellation response");
    assert_eq!(response_json(old_cancel).await["cancelled"], false);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());

    let new_cancel = restarted
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": new_cancel_capability}),
        ))
        .await
        .expect("new cancellation response");
    assert_eq!(response_json(new_cancel).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
}

#[tokio::test]
async fn restored_resume_after_uncertain_wait_rotates_cancel_capability() {
    assert_restored_resume_after_uncertain_wait_rotates_cancel_capability(true).await;
}

#[tokio::test]
async fn restored_resume_failure_after_uncertain_wait_returns_a_new_cancel_capability() {
    assert_restored_resume_after_uncertain_wait_rotates_cancel_capability(false).await;
}

#[tokio::test]
async fn image_base64_survives_http_model_and_response_history() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        json!("base64 image received"),
        vec![],
    )]));
    let test = test_app(model.clone(), directory.path()).await;
    let content = json!({"image": {"contentType": "image/png", "source": {"base64": "aGVsbG8="}}});
    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({"llmWorkerId": 23, "messages": [{"role": "USER", "content": content}]}),
        ))
        .await
        .expect("chat response");
    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["status"], "completed");
    assert_eq!(response["messages"][0]["content"], content);
    assert_eq!(
        model.invocations.lock().unwrap()[0].history[1].content,
        content
    );
}

#[tokio::test]
async fn approved_image_chat_preserves_image_in_continuation_and_resume_response() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "image-publish".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "release"}),
            }],
        ),
        model_response(json!("done"), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");
    let image = json!({"image": {"contentType": "image/jpeg", "source": {"base64": "aGVsbG8="}}});
    let proposal = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({"llmWorkerId": 23, "messages": [{"role": "USER", "content": image}]}),
        ))
        .await
        .expect("approval response");
    assert_eq!(proposal.status(), StatusCode::OK);
    let proposal = response_json(proposal).await;
    assert_eq!(proposal["status"], "approval_required");
    assert_eq!(proposal["messages"][0]["content"], image);
    let chat_id = proposal["chatId"].as_str().unwrap();
    let capability = proposal["resumeCapability"].as_str().unwrap();
    let resumed = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            json!({
                "resumeCapability": capability,
                "decisions": [{"callId": "image-publish", "decision": "approve"}]
            }),
        ))
        .await
        .expect("resume response");
    assert_eq!(resumed.status(), StatusCode::OK);
    let resumed = response_json(resumed).await;
    assert_eq!(resumed["status"], "completed");
    assert_eq!(resumed["messages"][0]["content"], image);
    assert_eq!(
        model.invocations.lock().unwrap()[1].history[1].content,
        image
    );
}

fn failing_model(reason: &str) -> Arc<FakeModel> {
    Arc::new(FakeModel {
        outputs: Mutex::new(VecDeque::from([Err(reason.to_owned())])),
        ..FakeModel::default()
    })
}

#[tokio::test]
async fn nonstream_model_failure_is_logged_with_the_chat_but_not_returned() {
    let (logs, _guard) = log_capture::capture_logs();
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(
        failing_model("provider said: quota exceeded"),
        directory.path(),
    )
    .await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}]
            }),
        ))
        .await
        .expect("chat response");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(response).await;
    assert!(!body.to_string().contains("quota exceeded"), "{body}");

    let logs = logs.contents();
    assert!(logs.contains("ERROR"), "{logs}");
    assert!(logs.contains("quota exceeded"), "{logs}");
    assert!(logs.contains("chat_id="), "{logs}");
    // The client's capability must never reach the log.
    if let Some(capability) = body["cancelCapability"].as_str() {
        assert!(!logs.contains(capability), "{logs}");
    }
}

#[tokio::test]
async fn reaching_the_turn_limit_is_logged_as_a_warning_not_an_error() {
    let (logs, _guard) = log_capture::capture_logs();
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![ToolCall {
            call_id: "list-call".to_owned(),
            name: "list_skills".to_owned(),
            arguments: json!({}),
        }],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_model_turns: 1,
            ..ChatConfig::default()
        },
    )
    .await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "keep going"}}]
            }),
        ))
        .await
        .expect("chat response");
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);

    let logs = logs.contents();
    assert!(logs.contains("WARN"), "{logs}");
    assert!(logs.contains("turn limit"), "{logs}");
    assert!(!logs.contains("ERROR"), "{logs}");
}

#[tokio::test]
async fn stream_model_failure_is_logged_with_the_chat_but_not_streamed() {
    let (logs, _guard) = log_capture::capture_logs();
    let directory = tempfile::tempdir().expect("temporary root");
    let test = test_app(
        failing_model("provider said: quota exceeded"),
        directory.path(),
    )
    .await;

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;
    assert_eq!(sse_event_count(&output, "error"), 1, "{output}");
    assert!(!output.contains("quota exceeded"), "{output}");
    let chat_id = output
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .and_then(|data| serde_json::from_str::<Value>(data).ok())
        .and_then(|envelope| envelope["chatId"].as_str().map(ToOwned::to_owned))
        .expect("the first SSE frame carries the chat ID");

    let logs = logs.contents();
    assert!(logs.contains("quota exceeded"), "{logs}");
    assert!(logs.contains(&chat_id), "{logs}");
}

#[tokio::test]
async fn concurrent_resume_conflict_is_logged_with_chat_id() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "call-1".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "hello"}),
            }],
        ),
        model_response(Value::String("done".to_owned()), Vec::new()),
    ]));
    let test = test_app(model, directory.path()).await;
    let register = test
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/v1/tools/publish",
            json!({
                "description": "Publish a message",
                "workerId": 55,
                "method": "run",
                "requiresApproval": true
            }),
        ))
        .await
        .expect("tool registration response");
    assert_eq!(register.status(), StatusCode::OK);

    let approval = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "publish"}}]
            }),
        ))
        .await
        .expect("approval response");
    assert_eq!(approval.status(), StatusCode::OK);
    let approval_body = response_json(approval).await;
    let chat_id = approval_body["chatId"]
        .as_str()
        .expect("chat ID")
        .to_owned();
    let resume_capability = approval_body["resumeCapability"]
        .as_str()
        .expect("resume capability")
        .to_owned();

    test.workers.block_next_wait_successfully();
    let resume_body = json!({
        "resumeCapability": resume_capability,
        "decisions": [{"callId": "call-1", "decision": "approve"}]
    });
    let app_for_first = test.app.clone();
    let uri = format!("/v1/chats/{chat_id}/resume");
    let first_uri = uri.clone();
    let first_body = resume_body.clone();
    let first_resume = tokio::spawn(async move {
        app_for_first
            .oneshot(request("POST", &first_uri, first_body))
            .await
            .expect("first resume response")
    });
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("first resume starts waiting on worker");

    let (logs, _guard) = log_capture::capture_logs();
    let second = test
        .app
        .clone()
        .oneshot(request("POST", &uri, resume_body))
        .await
        .expect("second resume response");
    assert_eq!(second.status(), StatusCode::BAD_GATEWAY);
    let second_body = response_json(second).await;
    assert_eq!(second_body["error"]["code"], "backend_error");
    assert!(!second_body.to_string().contains("already active"));

    let logs = logs.contents();
    assert!(logs.contains("INFO"), "{logs}");
    assert!(logs.contains("resume_chat"), "{logs}");
    assert!(logs.contains(&chat_id), "{logs}");
    assert!(logs.contains("already active"), "{logs}");
    assert!(!logs.contains(&resume_capability), "{logs}");
    assert!(!logs.contains("ERROR"), "{logs}");

    test.workers.release_wait_successfully();
    let first = first_resume.await.expect("first resume finishes");
    assert_eq!(first.status(), StatusCode::OK);
}

#[tokio::test]
async fn concurrent_restored_resume_conflict_is_logged_with_chat_id() {
    struct GatedResumeFactory {
        inner: Arc<TestFactory>,
        gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
    }

    #[async_trait]
    impl ChatOrchestratorFactory for GatedResumeFactory {
        async fn create(
            &self,
            llm_worker_id: i64,
            options: Option<agent_server::http::ChatOptions>,
        ) -> Result<Arc<ChatOrchestrator>, String> {
            self.inner.create(llm_worker_id, options).await
        }

        async fn create_for_resume(&self) -> Result<Arc<ChatOrchestrator>, String> {
            let gate = self.gate.lock().expect("resume gate lock").take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                release
                    .await
                    .map_err(|_| "resume gate was dropped".to_owned())?;
            }
            self.inner.create_for_resume().await
        }
    }

    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "call-1".to_owned(),
                name: "publish".to_owned(),
                arguments: json!({"message": "hello"}),
            }],
        ),
        model_response(Value::String("done".to_owned()), Vec::new()),
    ]));
    let test = test_app(model, directory.path()).await;
    let register = test
        .app
        .clone()
        .oneshot(request(
            "PUT",
            "/v1/tools/publish",
            json!({
                "description": "Publish a message",
                "workerId": 55,
                "method": "run",
                "requiresApproval": true
            }),
        ))
        .await
        .expect("tool registration response");
    assert_eq!(register.status(), StatusCode::OK);

    let approval = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "publish"}}]
            }),
        ))
        .await
        .expect("approval response");
    assert_eq!(approval.status(), StatusCode::OK);
    let approval_body = response_json(approval).await;
    let chat_id = approval_body["chatId"]
        .as_str()
        .expect("chat ID")
        .to_owned();
    let resume_capability = approval_body["resumeCapability"]
        .as_str()
        .expect("resume capability")
        .to_owned();

    // A fresh backend has no cached session for `chat_id`, forcing both resumes down the restore
    // path while sharing the same pending-approval store.
    let (entered_tx, entered_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let gated_factory = Arc::new(GatedResumeFactory {
        inner: test.factory.clone(),
        gate: Mutex::new(Some((entered_tx, release_rx))),
    });
    let restored_backend = Arc::new(AgentBackend::new(
        gated_factory,
        test.skills.clone(),
        test.registry.clone(),
    ));
    let config = HttpConfig::local_no_token(
        "127.0.0.1:9000"
            .parse::<SocketAddr>()
            .expect("valid test socket"),
    );
    let restored_app = router(config, restored_backend).expect("router validates");

    let uri = format!("/v1/chats/{chat_id}/resume");
    let resume_body = json!({
        "resumeCapability": resume_capability,
        "decisions": [{"callId": "call-1", "decision": "approve"}]
    });

    // Launch the gated request first so it passes `session_for_resume` (None) and pauses inside
    // `create_for_resume`, before the other request populates `sessions`.
    let app_for_second = restored_app.clone();
    let second_uri = uri.clone();
    let second_body = resume_body.clone();
    let second_resume = tokio::spawn(async move {
        app_for_second
            .oneshot(request("POST", &second_uri, second_body))
            .await
            .expect("second restored resume response")
    });
    tokio::time::timeout(Duration::from_secs(2), entered_rx)
        .await
        .expect("second resume pauses in create_for_resume")
        .expect("entered signal");

    test.workers.block_next_wait_successfully();
    let app_for_first = restored_app.clone();
    let first_uri = uri.clone();
    let first_body = resume_body.clone();
    let first_resume = tokio::spawn(async move {
        app_for_first
            .oneshot(request("POST", &first_uri, first_body))
            .await
            .expect("first restored resume response")
    });
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("first restored resume holds the session");

    let (logs, _guard) = log_capture::capture_logs();
    let _ = release_tx.send(());
    let second = second_resume.await.expect("second resume finishes");
    assert_eq!(second.status(), StatusCode::BAD_GATEWAY);

    let logs = logs.contents();
    assert!(logs.contains("INFO"), "{logs}");
    assert!(logs.contains("resume_chat"), "{logs}");
    assert!(logs.contains(&chat_id), "{logs}");
    assert!(logs.contains("already active"), "{logs}");
    assert!(!logs.contains(&resume_capability), "{logs}");
    assert!(!logs.contains("ERROR"), "{logs}");

    test.workers.release_wait_successfully();
    let first = first_resume.await.expect("first resume finishes");
    assert_eq!(first.status(), StatusCode::OK);
}

fn resume_body(capability: &str, call_id: &str, decision: &str) -> Value {
    json!({
        "resumeCapability": capability,
        "decisions": [{"callId": call_id, "decision": decision}]
    })
}

/// Every frame of a whole SSE body, in order.
fn sse_frames(output: &str) -> Vec<(String, Value)> {
    output
        .split("\n\n")
        .filter(|frame| frame.lines().any(|line| line.starts_with("event: ")))
        .map(|frame| parse_sse_frame(frame.as_bytes()))
        .collect()
}

fn event_names(frames: &[(String, Value)]) -> Vec<&str> {
    frames.iter().map(|(event, _)| event.as_str()).collect()
}

fn publish_tool_call(call_id: &str) -> ToolCall {
    ToolCall {
        call_id: call_id.to_owned(),
        name: "publish".to_owned(),
        arguments: json!({"message": "release"}),
    }
}

/// Starts a chat whose model proposes these calls of the approval-gated `publish` tool.
async fn propose_publish(test: &TestApp) -> Value {
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("tool registration");
    let proposal = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat response");
    let proposal = response_json(proposal).await;
    assert_eq!(proposal["status"], "approval_required", "{proposal}");
    proposal
}

#[tokio::test]
async fn tool_results_from_jobs_carry_their_job_id_and_clients_may_send_it_back() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![
                publish_tool_call("publish-1"),
                ToolCall {
                    call_id: "skills".to_owned(),
                    name: "list_skills".to_owned(),
                    arguments: json!({}),
                },
            ],
        ),
        model_response(json!("Published."), vec![]),
        model_response(json!("Again."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");

    let completed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("chat response");
    let completed = response_json(completed).await;
    assert_eq!(completed["status"], "completed", "{completed}");
    let tool_message = completed["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "TOOL")
        .expect("tool results")
        .clone();
    let results = &tool_message["content"]["toolResults"];
    assert_eq!(results[0]["callId"], "publish-1");
    assert_eq!(results[0]["jobId"], "owned-job-1");
    assert_eq!(results[1]["callId"], "skills");
    assert!(results[1].get("jobId").is_none(), "{results}");

    let mut history = completed["messages"].as_array().unwrap().clone();
    history.push(json!({"role": "USER", "content": {"text": "Once more."}}));
    let continued = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            json!({"llmWorkerId": 23, "messages": history}),
        ))
        .await
        .expect("continued chat response");
    assert_eq!(continued.status(), StatusCode::OK);
    let continued = response_json(continued).await;
    assert!(
        continued["messages"]
            .to_string()
            .contains("\"jobId\":\"owned-job-1\""),
        "{continued}"
    );

    for job_id in ["", &"7".repeat(65), "12 34", "12\n34"] {
        let mut history = completed["messages"].as_array().unwrap().clone();
        for message in &mut history {
            if message["role"] == "TOOL" {
                message["content"]["toolResults"][0]["jobId"] = json!(job_id);
            }
        }
        history.push(json!({"role": "USER", "content": {"text": "Once more."}}));
        let refused = test
            .app
            .clone()
            .oneshot(request(
                "POST",
                "/v1/chats",
                json!({"llmWorkerId": 23, "messages": history}),
            ))
            .await
            .expect("refused chat response");
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{job_id:?}");
    }
}

#[tokio::test]
async fn resume_stream_reports_the_approved_job_and_each_approval_in_turn() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![
                publish_tool_call("publish-1"),
                publish_tool_call("publish-2"),
            ],
        ),
        model_response(json!("Both published."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();
    let cancel_capability = proposal["cancelCapability"].as_str().unwrap();

    let first = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "approve",
            ),
        ))
        .await
        .expect("resume stream response");
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let frames = sse_frames(&read_sse_body(first).await);
    // The call still waiting is shown as a tool call before its own approval, as in a chat.
    assert_eq!(
        event_names(&frames),
        [
            "started",
            "tool_started",
            "tool_result",
            "tool_call",
            "approval_required"
        ]
    );
    assert_eq!(frames[0].1["chatId"], chat_id);
    assert_eq!(frames[0].1["event"]["cancelCapability"], cancel_capability);
    assert_eq!(
        frames[1].1["event"],
        json!({
            "type": "tool_started",
            "call_id": "publish-1",
            "name": "publish",
            "job_id": "owned-job-1"
        })
    );
    assert_eq!(frames[2].1["event"]["call_id"], "publish-1");
    assert_eq!(frames[3].1["event"]["call_id"], "publish-2");
    let second_capability = frames[4].1["event"]["resume_capability"]
        .as_str()
        .expect("the next approval's capability")
        .to_owned();
    assert_eq!(
        frames[4].1["event"]["pending_calls"][0]["callId"],
        "publish-2"
    );

    let second = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(&second_capability, "publish-2", "approve"),
        ))
        .await
        .expect("second resume stream response");
    let frames = sse_frames(&read_sse_body(second).await);
    assert_eq!(
        event_names(&frames),
        [
            "started",
            "tool_started",
            "tool_result",
            "text_delta",
            "completed"
        ]
    );
    assert_eq!(frames[1].1["event"]["call_id"], "publish-2");
    assert_eq!(frames[3].1["event"]["text"], "Both published.");
    let messages = frames[4].1["event"]["response"]["messages"].to_string();
    assert_eq!(messages.matches("\"jobId\":\"owned-job-1\"").count(), 2);
    assert_eq!(test.workers.started.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn resume_stream_after_a_rejection_reports_no_job() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!("Not published."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();

    let rejected = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "reject",
            ),
        ))
        .await
        .expect("resume stream response");
    let frames = sse_frames(&read_sse_body(rejected).await);
    assert_eq!(
        event_names(&frames),
        ["started", "tool_result", "text_delta", "completed"]
    );
    assert_eq!(frames[1].1["event"]["is_error"], true);
    assert!(test.workers.started.lock().unwrap().is_empty());
}

#[tokio::test]
async fn resume_stream_refusals_before_the_claim_are_http_errors_and_leave_the_approval() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!("Published."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();
    let capability = proposal["resumeCapability"].as_str().unwrap();
    let uri = format!("/v1/chats/{chat_id}/resume/stream");

    for (uri, body, status) in [
        (
            uri.clone(),
            resume_body("wrong-capability", "publish-1", "approve"),
            StatusCode::BAD_GATEWAY,
        ),
        (
            uri.clone(),
            resume_body(capability, "other-call", "approve"),
            StatusCode::BAD_GATEWAY,
        ),
        (
            "/v1/chats/guessed-chat/resume/stream".to_owned(),
            resume_body(capability, "publish-1", "approve"),
            StatusCode::BAD_GATEWAY,
        ),
        (
            uri.clone(),
            json!({
                "resumeCapability": capability,
                "decisions": [
                    {"callId": "publish-1", "decision": "approve"},
                    {"callId": "publish-2", "decision": "approve"}
                ]
            }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let refused = test
            .app
            .clone()
            .oneshot(request("POST", &uri, body.clone()))
            .await
            .expect("refused resume response");
        assert_eq!(refused.status(), status, "{body}");
        let refused = response_json(refused).await;
        assert!(refused.get("cancelCapability").is_none(), "{refused}");
    }
    assert!(test.workers.started.lock().unwrap().is_empty());

    let resumed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &uri,
            resume_body(capability, "publish-1", "approve"),
        ))
        .await
        .expect("resume stream response");
    let frames = sse_frames(&read_sse_body(resumed).await);
    assert_eq!(event_names(&frames).last(), Some(&"completed"));
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn restored_resume_stream_hands_out_its_new_cancel_capability_before_the_job() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!("Cancelled."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();
    let restarted = router(
        HttpConfig::local_no_token("127.0.0.1:9000".parse().unwrap()),
        Arc::new(AgentBackend::new(
            test.factory.clone(),
            test.skills.clone(),
            test.registry.clone(),
        )),
    )
    .expect("restarted router");
    let uri = format!("/v1/chats/{chat_id}/resume/stream");
    let refused = restarted
        .clone()
        .oneshot(request(
            "POST",
            &uri,
            resume_body("wrong-capability", "publish-1", "approve"),
        ))
        .await
        .expect("refused resume response");
    assert_eq!(refused.status(), StatusCode::BAD_GATEWAY);

    test.workers.block_next_wait();
    let resumed = restarted
        .clone()
        .oneshot(request(
            "POST",
            &uri,
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "approve",
            ),
        ))
        .await
        .expect("resume stream response");
    let mut events = resumed.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    let (event, envelope) = parse_sse_frame(&started);
    assert_eq!(event, "started");
    let capability = envelope["event"]["cancelCapability"]
        .as_str()
        .expect("cancel capability")
        .to_owned();
    assert_ne!(capability, proposal["cancelCapability"].as_str().unwrap());
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("the approved job is waited on");

    let cancelled = restarted
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(response_json(cancelled).await["cancelled"], true);
    assert_eq!(
        test.workers.cancelled.lock().unwrap().as_slice(),
        ["owned-job-1"]
    );
    let frames = sse_frames(&read_sse_rest(&mut events).await);
    let names = event_names(&frames);
    assert_eq!(names.first(), Some(&"tool_started"));
    assert_eq!(
        names
            .iter()
            .filter(|name| matches!(**name, "completed" | "error" | "approval_required"))
            .count(),
        1,
        "{names:?}"
    );
}

#[tokio::test]
async fn resume_stream_at_the_time_limit_ends_with_the_running_tool_job() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        Value::Null,
        vec![publish_tool_call("publish-1")],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();
    test.workers.block_next_wait();

    let resumed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "approve",
            ),
        ))
        .await
        .expect("resume stream response");
    let frames = sse_frames(&read_sse_body(resumed).await);
    assert_eq!(event_names(&frames), ["started", "tool_started", "error"]);
    assert_eq!(
        frames[2].1["event"],
        json!({
            "type": "error",
            "code": "time_limit_exceeded",
            "message": frames[2].1["event"]["message"],
            "unfinished_calls": [{"callId": "publish-1", "name": "publish", "jobId": "owned-job-1"}],
            "messages": frames[2].1["event"]["messages"]
        })
    );
    // The whole history, as `completed` would carry it, with the running call unanswered.
    assert_eq!(
        message_roles(&frames[2].1["event"]["messages"]),
        ["USER", "ASSISTANT"]
    );
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn closing_a_resume_stream_does_not_stop_the_resumed_chat() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!("Published."), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();

    let resumed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "approve",
            ),
        ))
        .await
        .expect("resume stream response");
    assert_eq!(resumed.status(), StatusCode::OK);
    drop(resumed);

    tokio::time::timeout(Duration::from_secs(2), async {
        while model.invocations.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the resumed chat goes on to the next model turn");
    assert_eq!(test.workers.started.lock().unwrap().len(), 1);
    assert!(test.workers.cancelled.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_slow_sse_receiver_still_gets_every_tool_event() {
    let directory = tempfile::tempdir().expect("temporary root");
    let calls = (0..9)
        .map(|index| publish_tool_call(&format!("publish-{index}")))
        .collect::<Vec<_>>();
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, calls),
        model_response(json!("All published."), vec![]),
    ]));
    let test = test_app(model.clone(), directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish nine times."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    assert_eq!(parse_sse_frame(&started).0, "started");
    // Nothing is read while the chat runs to its end, so every event waits in the queue.
    tokio::time::timeout(Duration::from_secs(2), async {
        while model.finished_stream_invocations.load(Ordering::SeqCst) != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the chat finishes without a reader");

    let frames = sse_frames(&read_sse_rest(&mut events).await);
    let tool_events = frames
        .iter()
        .filter(|(event, _)| event.starts_with("tool_"))
        .map(|(event, envelope)| format!("{event} {}", envelope["event"]["call_id"]))
        .collect::<Vec<_>>();
    let expected = (0..9)
        .flat_map(|index| {
            ["tool_call", "tool_started", "tool_result"]
                .map(|event| format!("{event} \"publish-{index}\""))
        })
        .collect::<Vec<_>>();
    assert_eq!(tool_events, expected);
    assert_eq!(event_names(&frames).last(), Some(&"completed"));
}

#[tokio::test]
async fn a_resume_sent_to_a_running_stream_is_refused_without_taking_its_events() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!("Published."), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait_successfully();

    let response = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish this."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let started = events
        .next()
        .await
        .expect("started frame")
        .expect("SSE data");
    let chat_id = parse_sse_frame(&started).1["chatId"]
        .as_str()
        .expect("chat ID")
        .to_owned();
    tokio::time::timeout(Duration::from_secs(2), test.workers.wait_started.notified())
        .await
        .expect("the tool job is waited on");

    for route in ["resume", "resume/stream"] {
        let refused = test
            .app
            .clone()
            .oneshot(request(
                "POST",
                &format!("/v1/chats/{chat_id}/{route}"),
                resume_body("guessed-capability", "publish-1", "approve"),
            ))
            .await
            .expect("refused resume response");
        assert_eq!(refused.status(), StatusCode::BAD_GATEWAY, "{route}");
    }

    test.workers.release_wait_successfully();
    let frames = sse_frames(&read_sse_rest(&mut events).await);
    assert_eq!(
        event_names(&frames),
        [
            "tool_call",
            "tool_started",
            "tool_result",
            "text_delta",
            "completed"
        ]
    );
}

#[tokio::test]
async fn a_resumed_answer_that_http_cannot_show_ends_the_resume_stream_as_unsupported() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(Value::Null, vec![publish_tool_call("publish-1")]),
        model_response(json!({"not": "text"}), vec![]),
    ]));
    let test = test_app(model, directory.path()).await;
    let proposal = propose_publish(&test).await;
    let chat_id = proposal["chatId"].as_str().unwrap();

    let resumed = test
        .app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume/stream"),
            resume_body(
                proposal["resumeCapability"].as_str().unwrap(),
                "publish-1",
                "approve",
            ),
        ))
        .await
        .expect("resume stream response");
    let frames = sse_frames(&read_sse_body(resumed).await);
    assert_eq!(
        event_names(&frames),
        ["started", "tool_started", "tool_result", "error"]
    );
    // The same code as a new stream whose answer HTTP cannot show.
    assert_eq!(frames[3].1["event"]["code"], "unsupported_chat_output");
}

// ---------------------------------------------------------------------------
// The history so far, returned when a chat stops for approval or fails, so that a client keeping
// the conversation can answer the unanswered calls and go on.
// ---------------------------------------------------------------------------

fn message_roles(messages: &Value) -> Vec<&str> {
    messages
        .as_array()
        .unwrap_or_else(|| panic!("messages is not an array: {messages}"))
        .iter()
        .map(|message| message["role"].as_str().expect("message role"))
        .collect()
}

fn call_ids<'a>(message: &'a Value, field: &str) -> Vec<&'a str> {
    message["content"][field]
        .as_array()
        .unwrap_or_else(|| panic!("no {field} in {message}"))
        .iter()
        .map(|entry| entry["callId"].as_str().expect("call ID"))
        .collect()
}

/// Sends the usual chat over SSE and returns its `error` event and the whole body.
async fn stream_error_event(test: TestApp) -> (Value, String) {
    let response = test
        .app
        .oneshot(request("POST", "/v1/chats/stream", chat_payload()))
        .await
        .expect("SSE response");
    let output = tokio::time::timeout(Duration::from_secs(2), read_sse_body(response))
        .await
        .expect("terminal event arrives");
    (find_sse_event(&output, "error"), output)
}

/// Sends the usual chat to `/v1/chats` and returns its status and body.
async fn chat_error_body(test: TestApp) -> (StatusCode, Value) {
    let response = test
        .app
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");
    (response.status(), response_json(response).await)
}

fn check_call(call_id: &str) -> ToolCall {
    ToolCall {
        call_id: call_id.to_owned(),
        name: "check".to_owned(),
        arguments: json!({"message": "status"}),
    }
}

/// An app whose model answers once with a `check` call, run at once, and a `publish` call,
/// which needs approval; then the given answers.
async fn check_then_publish_app(directory: &Path, later: Vec<ModelResponse>) -> TestApp {
    let mut outputs = vec![model_response(
        Value::Null,
        vec![check_call("check-1"), publish_tool_call("publish-1")],
    )];
    outputs.extend(later);
    let test = test_app(Arc::new(FakeModel::new(outputs)), directory).await;
    test.registry
        .register(
            ToolRegistration::new("check", "Check", 72, "check").with_requires_approval(false),
        )
        .await
        .expect("check registration");
    test.registry
        .register(ToolRegistration::new("publish", "Publish", 71, "publish"))
        .await
        .expect("publish registration");
    test
}

#[tokio::test]
async fn sse_approval_required_carries_the_history_up_to_the_pending_call() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = check_then_publish_app(directory.path(), vec![]).await;

    let response = test
        .app
        .oneshot(request("POST", "/v1/chats/stream", chat_payload()))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;

    let approval = find_sse_event(&output, "approval_required");
    let messages = &approval["event"]["messages"];
    assert_eq!(
        message_roles(messages),
        ["USER", "ASSISTANT", "TOOL"],
        "{output}"
    );
    assert_eq!(
        call_ids(&messages[1], "toolCalls"),
        ["check-1", "publish-1"]
    );
    // The pending call has no result yet; the client answers it if the approval is lost.
    assert_eq!(call_ids(&messages[2], "toolResults"), ["check-1"]);
}

#[tokio::test]
async fn an_approval_history_with_its_calls_answered_is_accepted_as_a_new_chat() {
    for follow_up in [None, Some("Publish it to staging instead.")] {
        let directory = tempfile::tempdir().expect("temporary root");
        let model_answer = model_response(json!("Understood."), vec![]);
        let test = check_then_publish_app(directory.path(), vec![model_answer]).await;
        let proposal = test
            .app
            .clone()
            .oneshot(request("POST", "/v1/chats/stream", chat_payload()))
            .await
            .expect("SSE response");
        let proposal = read_sse_body(proposal).await;
        let mut messages =
            find_sse_event(&proposal, "approval_required")["event"]["messages"].clone();
        messages[2]["content"]["toolResults"]
            .as_array_mut()
            .expect("tool results")
            .push(json!({
                "callId": "publish-1",
                "name": "publish",
                "result": {"error": "the approval expired"},
                "isError": true
            }));
        if let Some(text) = follow_up {
            messages
                .as_array_mut()
                .expect("messages")
                .push(json!({"role": "USER", "content": {"text": text}}));
        }

        let response = test
            .app
            .oneshot(request(
                "POST",
                "/v1/chats/stream",
                json!({"llmWorkerId": 23, "messages": messages}),
            ))
            .await
            .expect("SSE response");
        let output = read_sse_body(response).await;

        let completed = find_sse_event(&output, "completed");
        assert_eq!(
            completed["event"]["response"]["status"], "completed",
            "{output}"
        );
        let invocations = test.factory.model.invocations.lock().unwrap();
        let last = invocations.last().expect("the model was asked again");
        let expected_last_role = if follow_up.is_some() {
            Role::User
        } else {
            Role::Tool
        };
        assert_eq!(
            last.history.last().expect("history").role,
            expected_last_role,
            "{follow_up:?}"
        );
    }
}

/// A chat whose `publish` call, run without approval, is still running at the time limit.
async fn time_limited_app(directory: &Path) -> TestApp {
    let model = Arc::new(FakeModel::new([publish_call("publish-timeout")]));
    let test = test_app_with_config(
        model,
        directory,
        ChatConfig {
            max_elapsed: Duration::from_millis(40),
            ..ChatConfig::default()
        },
    )
    .await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();
    test
}

#[tokio::test]
async fn the_time_limit_returns_the_history_with_the_running_call_unanswered() {
    let directory = tempfile::tempdir().expect("temporary root");
    let (error, output) = stream_error_event(time_limited_app(directory.path()).await).await;
    assert_eq!(error["event"]["code"], "time_limit_exceeded");
    let messages = &error["event"]["messages"];
    assert_eq!(message_roles(messages), ["USER", "ASSISTANT"], "{output}");
    assert_eq!(call_ids(&messages[1], "toolCalls"), ["publish-timeout"]);

    let directory = tempfile::tempdir().expect("temporary root");
    let (status, body) = chat_error_body(time_limited_app(directory.path()).await).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(
        message_roles(&body["messages"]),
        ["USER", "ASSISTANT"],
        "{body}"
    );
    assert_eq!(
        body["unfinishedCalls"][0]["callId"], "publish-timeout",
        "{body}"
    );
}

#[tokio::test]
async fn the_turn_limit_returns_the_history_with_the_last_results() {
    let directory = tempfile::tempdir().expect("temporary root");
    let (error, output) = stream_error_event(turn_limited_app(directory.path(), false).await).await;
    assert_eq!(error["event"]["code"], "turn_limit_exceeded");
    let messages = &error["event"]["messages"];
    assert_eq!(
        message_roles(messages),
        ["USER", "ASSISTANT", "TOOL"],
        "{output}"
    );
    assert_eq!(call_ids(&messages[2], "toolResults"), ["publish-turn"]);

    let directory = tempfile::tempdir().expect("temporary root");
    let (_, body) = chat_error_body(turn_limited_app(directory.path(), false).await).await;
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    assert_eq!(
        message_roles(&body["messages"]),
        ["USER", "ASSISTANT", "TOOL"],
        "{body}"
    );
}

#[tokio::test]
async fn a_failed_model_call_returns_the_history_without_its_reason() {
    let reason = "provider said: quota exceeded";
    let directory = tempfile::tempdir().expect("temporary root");
    let (error, output) =
        stream_error_event(test_app(failing_model(reason), directory.path()).await).await;
    assert_eq!(error["event"]["code"], "orchestration_failed");
    assert_eq!(
        message_roles(&error["event"]["messages"]),
        ["USER"],
        "{output}"
    );
    assert!(!output.contains("quota exceeded"), "{output}");

    let directory = tempfile::tempdir().expect("temporary root");
    let (status, body) =
        chat_error_body(test_app(failing_model(reason), directory.path()).await).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"]["code"], "backend_error");
    assert_eq!(message_roles(&body["messages"]), ["USER"], "{body}");
    assert!(!body.to_string().contains("quota exceeded"), "{body}");
}

#[tokio::test]
async fn a_turn_with_invalid_tool_calls_is_left_out_of_the_history() {
    let blank_name = ToolCall {
        name: " ".to_owned(),
        ..publish_tool_call("blank-name")
    };
    let invalid_turns = [
        vec![publish_tool_call("same"), publish_tool_call("same")],
        vec![publish_tool_call("")],
        vec![publish_tool_call(" ")],
        vec![blank_name],
    ];
    for tool_calls in invalid_turns {
        let directory = tempfile::tempdir().expect("temporary root");
        let model = Arc::new(FakeModel::new([model_response(Value::Null, tool_calls)]));
        let (error, output) = stream_error_event(test_app(model, directory.path()).await).await;
        // The client can only send a history back if every message in it is accepted.
        assert_eq!(
            message_roles(&error["event"]["messages"]),
            ["USER"],
            "{output}"
        );
    }
}

#[tokio::test]
async fn the_output_limit_returns_the_history() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([model_response(
        json!("an answer longer than the limit"),
        vec![],
    )]));
    let test = test_app_with_config(
        model,
        directory.path(),
        ChatConfig {
            max_output_bytes: 8,
            ..ChatConfig::default()
        },
    )
    .await;
    let (error, output) = stream_error_event(test).await;
    assert_eq!(error["event"]["code"], "orchestration_failed");
    assert_eq!(
        message_roles(&error["event"]["messages"]),
        ["USER"],
        "{output}"
    );
}

#[tokio::test]
async fn a_cancelled_chat_returns_the_history() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([publish_call("publish-pending")]));
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.workers.block_next_wait();
    let response = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/chats/stream", chat_payload()))
        .await
        .expect("SSE response");
    let mut events = response.into_body().into_data_stream();
    let start = events.next().await.expect("start frame").expect("SSE data");
    let (_, start) = parse_sse_frame(&start);
    let chat_id = start["chatId"].as_str().expect("chat ID").to_owned();
    let capability = start["event"]["cancelCapability"]
        .as_str()
        .expect("cancel capability")
        .to_owned();
    test.workers.wait_started.notified().await;

    let cancel = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/cancel"),
            json!({"cancelCapability": capability}),
        ))
        .await
        .expect("cancel response");
    assert_eq!(response_json(cancel).await["cancelled"], true);
    let output = tokio::time::timeout(Duration::from_secs(2), read_sse_rest(&mut events))
        .await
        .expect("terminal event arrives");
    let error = find_sse_event(&output, "error");
    assert_eq!(error["event"]["code"], "orchestration_failed");
    // The cancelled job's failure is its result.
    let messages = &error["event"]["messages"];
    assert_eq!(
        message_roles(messages),
        ["USER", "ASSISTANT", "TOOL"],
        "{output}"
    );
    assert_eq!(call_ids(&messages[2], "toolResults"), ["publish-pending"]);
}

#[tokio::test]
async fn a_failure_after_a_resume_returns_the_whole_history() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = turn_limited_app(directory.path(), true).await;
    let initial = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");
    let initial = response_json(initial).await;
    let chat_id = initial["chatId"].as_str().expect("chat ID");

    let resumed = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            resume_body(
                initial["resumeCapability"].as_str().expect("capability"),
                "publish-turn",
                "approve",
            ),
        ))
        .await
        .expect("resume response");
    let body = response_json(resumed).await;
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    let messages = &body["messages"];
    assert_eq!(
        message_roles(messages),
        ["USER", "ASSISTANT", "TOOL"],
        "{body}"
    );
    assert_eq!(call_ids(&messages[2], "toolResults"), ["publish-turn"]);
}

#[tokio::test]
async fn a_refused_resume_returns_no_history() {
    let directory = tempfile::tempdir().expect("temporary root");
    let test = turn_limited_app(directory.path(), true).await;
    let initial = test
        .app
        .clone()
        .oneshot(request("POST", "/v1/chats", chat_payload()))
        .await
        .expect("chat response");
    let initial = response_json(initial).await;
    let chat_id = initial["chatId"].as_str().expect("chat ID");

    let resumed = test
        .app
        .oneshot(request(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            resume_body(&"0".repeat(64), "publish-turn", "approve"),
        ))
        .await
        .expect("resume response");
    assert_eq!(resumed.status(), StatusCode::BAD_GATEWAY);
    let body = response_json(resumed).await;
    assert!(body.get("messages").is_none(), "{body}");
}

#[tokio::test]
async fn sse_reports_subagent_progress_under_its_delegate_call_and_still_matches_the_final_text() {
    let directory = tempfile::tempdir().expect("temporary root");
    let model = Arc::new(FakeModel::new([
        model_response(
            Value::Null,
            vec![ToolCall {
                call_id: "delegate-1".to_owned(),
                name: "delegate_task".to_owned(),
                arguments: json!({"subagent": "publisher", "task": "Publish the release"}),
            }],
        ),
        model_response(Value::Null, vec![publish_tool_call("sub-1")]),
        model_response(json!("Published."), vec![]),
        model_response(json!("The publisher published it."), vec![]),
    ]));
    *model.text_deltas.lock().expect("text delta lock") = VecDeque::from([
        vec![],
        vec![],
        vec!["Publi".to_owned(), "shed.".to_owned()],
        vec!["The publisher published it.".to_owned()],
    ]);
    let test = test_app(model, directory.path()).await;
    test.registry
        .register(
            ToolRegistration::new("publish", "Publish", 71, "publish")
                .with_requires_approval(false),
        )
        .await
        .expect("tool registration");
    test.subagents
        .upsert(
            SubagentDefinition::new(
                "publisher",
                "Publishes releases",
                21,
                "Publish what you are asked to.",
            )
            .with_tools(["publish"]),
        )
        .await
        .expect("subagent registration");

    let response = test
        .app
        .oneshot(request(
            "POST",
            "/v1/chats/stream",
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "Publish the release."}}]
            }),
        ))
        .await
        .expect("SSE response");
    let output = read_sse_body(response).await;

    let frames = sse_frames(&output);
    let progress: Vec<String> = frames
        .iter()
        .filter(|(event, _)| {
            event.starts_with("tool_") || event == "text_delta" || event == "subagent_progress"
        })
        .map(|(event, envelope)| {
            // Unwrap a subagent's event from its `subagent_progress`.
            let (event, payload, parent) = match event.as_str() {
                "subagent_progress" => {
                    let inner = &envelope["event"]["event"];
                    (
                        inner["type"].as_str().expect("event type"),
                        inner,
                        envelope["event"]["parent_call_id"].as_str(),
                    )
                }
                event => (event, &envelope["event"], None),
            };
            let subject = payload["call_id"]
                .as_str()
                .or_else(|| payload["text"].as_str())
                .expect("call ID or text");
            match parent {
                Some(parent) => format!("{event} {subject} under {parent}"),
                None => format!("{event} {subject}"),
            }
        })
        .collect();
    assert_eq!(
        progress,
        [
            "tool_call delegate-1",
            "tool_call sub-1 under delegate-1",
            "tool_started sub-1 under delegate-1",
            "tool_result sub-1 under delegate-1",
            "text_delta Publi under delegate-1",
            "text_delta shed. under delegate-1",
            "tool_result delegate-1",
            "text_delta The publisher published it.",
        ],
        "{output}"
    );
    // The subagent's text is not a turn of the chat, so the final text still matches.
    assert_eq!(sse_event_count(&output, "completed"), 1, "{output}");
    assert_eq!(sse_event_count(&output, "error"), 0, "{output}");
}
