use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use agent_server::http::{
    BackendChatStream, BackendError, CancelRequest, CancelResponse, ChatLimit, ChatRequest,
    ChatResponse, ChatStatus, ChatStreamEvent, HttpBackend, HttpConfig, ResumeRequest, SkillDetail,
    SkillDiagnostic, SkillDiagnosticScope, SkillListResponse, SkillReloadResponse,
    SubagentDeleteResponse, SubagentListResponse, SubagentRecord, SubagentUpsertRequest,
    ToolDeleteResponse, ToolListResponse, ToolRecord, ToolUpsertRequest, UnfinishedCall, router,
};
use async_trait::async_trait;
use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use futures_util::stream;
use serde_json::{Value, json};
use tower::ServiceExt;

#[path = "support/log_capture.rs"]
mod log_capture;

#[derive(Default)]
struct TestBackend {
    last_chat_request: Mutex<Option<ChatRequest>>,
    last_resume_request: Mutex<Option<ResumeRequest>>,
    last_cancel_request: Mutex<Option<CancelRequest>>,
    last_tool_upsert: Mutex<Option<(String, ToolUpsertRequest)>>,
    last_subagent_upsert: Mutex<Option<(String, SubagentUpsertRequest)>>,
    last_subagent_delete: Mutex<Option<String>>,
}

#[async_trait]
impl HttpBackend for TestBackend {
    async fn start_chat(&self, request: ChatRequest) -> Result<ChatResponse, BackendError> {
        *self.last_chat_request.lock().expect("chat request lock") = Some(request);
        Ok(ChatResponse {
            chat_id: "chat-1".to_owned(),
            status: ChatStatus::Completed,
            messages: vec![],
            cancel_capability: Some("cancel-secret".to_owned()),
            resume_capability: None,
            pending_calls: vec![],
        })
    }

    async fn stream_chat(&self, _request: ChatRequest) -> Result<BackendChatStream, BackendError> {
        let events = vec![
            Ok(ChatStreamEvent::TextDelta {
                text: "hello".to_owned(),
            }),
            Ok(ChatStreamEvent::Completed { response: None }),
        ];
        Ok(BackendChatStream::new(
            "stream-1",
            "stream-cancel-secret",
            Box::pin(stream::iter(events)),
        ))
    }

    async fn list_skills(&self) -> Result<SkillListResponse, BackendError> {
        Ok(SkillListResponse { skills: vec![] })
    }

    async fn skill_detail(&self, name: String) -> Result<SkillDetail, BackendError> {
        Ok(SkillDetail {
            name,
            description: "test skill".to_owned(),
            body: "test instructions".to_owned(),
        })
    }

    async fn reload_skills(&self) -> Result<SkillReloadResponse, BackendError> {
        Ok(SkillReloadResponse {
            loaded_count: 1,
            diagnostics: vec![SkillDiagnostic {
                scope: SkillDiagnosticScope::Skill,
                name: "broken".to_owned(),
                reason: "invalid metadata".to_owned(),
            }],
        })
    }

    async fn list_tools(&self) -> Result<ToolListResponse, BackendError> {
        Ok(ToolListResponse { tools: vec![] })
    }

    async fn upsert_tool(
        &self,
        name: String,
        request: ToolUpsertRequest,
    ) -> Result<ToolRecord, BackendError> {
        let record = ToolRecord {
            name: name.clone(),
            description: request.description.clone(),
            worker_id: request.worker_id,
            method: request.method.clone(),
            requires_approval: request.requires_approval,
            input_schema: json!({"type": "object"}),
            timeout_secs: request.timeout_secs,
            fixed_arguments: request.fixed_arguments.clone(),
        };
        *self.last_tool_upsert.lock().expect("tool upsert lock") = Some((name, request));
        Ok(record)
    }

    async fn delete_tool(&self, name: String) -> Result<ToolDeleteResponse, BackendError> {
        Ok(ToolDeleteResponse {
            name,
            deleted: true,
        })
    }

    async fn list_subagents(&self) -> Result<SubagentListResponse, BackendError> {
        Ok(SubagentListResponse { subagents: vec![] })
    }

    async fn upsert_subagent(
        &self,
        name: String,
        request: SubagentUpsertRequest,
    ) -> Result<SubagentRecord, BackendError> {
        let record = SubagentRecord {
            name: name.clone(),
            description: request.description.clone(),
            llm_worker_id: request.llm_worker_id,
            tools: request.tools.clone(),
            instruction: request.instruction.clone(),
            max_turns: request.max_turns,
            timeout_secs: request.timeout_secs,
        };
        *self.last_subagent_upsert.lock().unwrap() = Some((name, request));
        Ok(record)
    }

    async fn delete_subagent(&self, name: String) -> Result<SubagentDeleteResponse, BackendError> {
        *self.last_subagent_delete.lock().unwrap() = Some(name.clone());
        Ok(SubagentDeleteResponse {
            name,
            deleted: true,
        })
    }

    async fn resume_chat(
        &self,
        _chat_id: String,
        request: ResumeRequest,
    ) -> Result<ChatResponse, BackendError> {
        *self
            .last_resume_request
            .lock()
            .expect("resume request lock") = Some(request);
        Ok(ChatResponse {
            chat_id: "chat-1".to_owned(),
            status: ChatStatus::Completed,
            messages: vec![],
            cancel_capability: None,
            resume_capability: None,
            pending_calls: vec![],
        })
    }

    async fn resume_chat_stream(
        &self,
        _chat_id: String,
        request: ResumeRequest,
    ) -> Result<BackendChatStream, BackendError> {
        *self
            .last_resume_request
            .lock()
            .expect("resume request lock") = Some(request);
        let events = vec![
            Ok(ChatStreamEvent::ToolStarted {
                call_id: "call-1".to_owned(),
                name: "execute_function".to_owned(),
                job_id: "7212345678901234567".to_owned(),
            }),
            Ok(ChatStreamEvent::Completed { response: None }),
        ];
        Ok(BackendChatStream::new(
            "chat-1",
            "resumed-cancel-secret",
            Box::pin(stream::iter(events)),
        ))
    }

    async fn cancel_chat(
        &self,
        chat_id: String,
        request: CancelRequest,
    ) -> Result<CancelResponse, BackendError> {
        *self
            .last_cancel_request
            .lock()
            .expect("cancel request lock") = Some(request);
        Ok(CancelResponse {
            chat_id,
            cancelled: true,
        })
    }
}

struct UnterminatedStreamBackend;

struct RecoverableChatErrorBackend;

#[async_trait]
impl HttpBackend for RecoverableChatErrorBackend {
    async fn start_chat(&self, _request: ChatRequest) -> Result<ChatResponse, BackendError> {
        Err(BackendError::with_chat_cancel(
            "secret internal failure",
            "owned-chat-1".to_owned(),
            "owned-cancel-capability".to_owned(),
        ))
    }
}

#[tokio::test]
async fn recoverable_nonstream_chat_error_returns_chat_id_and_private_cancel_bearer() {
    let app = router(local_config(), Arc::new(RecoverableChatErrorBackend)).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats", None, sample_chat()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["chatId"], "owned-chat-1");
    assert_eq!(body["cancelCapability"], "owned-cancel-capability");
    assert_eq!(body["error"]["code"], "backend_error");
    assert!(!body.to_string().contains("secret internal failure"));
}

/// Fails every chat at one of its limits.
struct LimitBackend {
    limit: ChatLimit,
    still_owns_a_job: bool,
}

impl LimitBackend {
    /// The time limit, with one tool job left running.
    fn time(still_owns_a_job: bool) -> Self {
        Self {
            limit: ChatLimit::Time {
                unfinished_calls: vec![UnfinishedCall {
                    call_id: "call-1".to_owned(),
                    name: "execute_function".to_owned(),
                    job_id: "7212345678901234567".to_owned(),
                }],
            },
            still_owns_a_job,
        }
    }

    fn turns(still_owns_a_job: bool) -> Self {
        Self {
            limit: ChatLimit::Turns,
            still_owns_a_job,
        }
    }

    fn failure(&self) -> BackendError {
        let failure = if self.still_owns_a_job {
            BackendError::with_chat_cancel(
                "secret internal failure",
                "limited-chat".to_owned(),
                "owned-cancel-capability".to_owned(),
            )
        } else {
            BackendError::new("secret internal failure")
        };
        failure.with_chat_limit("limited-chat".to_owned(), self.limit.clone())
    }
}

#[async_trait]
impl HttpBackend for LimitBackend {
    async fn start_chat(&self, _request: ChatRequest) -> Result<ChatResponse, BackendError> {
        Err(self.failure())
    }

    async fn resume_chat(
        &self,
        _chat_id: String,
        _request: ResumeRequest,
    ) -> Result<ChatResponse, BackendError> {
        Err(self.failure())
    }

    async fn resume_chat_stream(
        &self,
        _chat_id: String,
        _request: ResumeRequest,
    ) -> Result<BackendChatStream, BackendError> {
        Err(self.failure())
    }
}

#[tokio::test]
async fn time_limit_returns_504_with_the_tool_jobs_left_running() {
    for (path, payload) in [
        ("/v1/chats", sample_chat()),
        (
            "/v1/chats/limited-chat/resume",
            json!({
                "resumeCapability": "resume-capability",
                "decisions": [{"callId": "call-1", "decision": "approve"}]
            }),
        ),
        (
            "/v1/chats/limited-chat/resume/stream",
            json!({
                "resumeCapability": "resume-capability",
                "decisions": [{"callId": "call-1", "decision": "approve"}]
            }),
        ),
    ] {
        let app = router(local_config(), Arc::new(LimitBackend::time(false))).unwrap();
        let response = app
            .oneshot(request("POST", path, None, payload))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT, "{path}");
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "time_limit_exceeded", "{path}");
        assert_eq!(body["chatId"], "limited-chat");
        assert_eq!(
            body["unfinishedCalls"],
            json!([{"callId": "call-1", "name": "execute_function", "jobId": "7212345678901234567"}])
        );
        assert!(body.get("cancelCapability").is_none(), "{body}");
        assert!(!body.to_string().contains("secret internal failure"));
    }
}

#[tokio::test]
async fn time_limit_keeps_the_cancel_capability_while_a_job_is_still_owned() {
    let app = router(local_config(), Arc::new(LimitBackend::time(true))).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats", None, sample_chat()))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["cancelCapability"], "owned-cancel-capability");
    assert_eq!(body["unfinishedCalls"][0]["callId"], "call-1");
}

#[tokio::test]
async fn turn_limit_returns_its_own_code_with_the_chat_id() {
    for (path, payload) in [
        ("/v1/chats", sample_chat()),
        (
            "/v1/chats/limited-chat/resume",
            json!({
                "resumeCapability": "resume-capability",
                "decisions": [{"callId": "call-1", "decision": "approve"}]
            }),
        ),
        (
            "/v1/chats/limited-chat/resume/stream",
            json!({
                "resumeCapability": "resume-capability",
                "decisions": [{"callId": "call-1", "decision": "approve"}]
            }),
        ),
    ] {
        let app = router(local_config(), Arc::new(LimitBackend::turns(false))).unwrap();
        let response = app
            .oneshot(request("POST", path, None, payload))
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "{path}");
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "turn_limit_exceeded", "{path}");
        assert_eq!(body["chatId"], "limited-chat");
        assert!(body.get("unfinishedCalls").is_none(), "{body}");
        assert!(body.get("cancelCapability").is_none(), "{body}");
        assert!(!body.to_string().contains("secret internal failure"));
    }
}

#[tokio::test]
async fn turn_limit_keeps_the_cancel_capability_while_a_job_is_still_owned() {
    let app = router(local_config(), Arc::new(LimitBackend::turns(true))).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats", None, sample_chat()))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "turn_limit_exceeded");
    assert_eq!(body["cancelCapability"], "owned-cancel-capability");
}

#[tokio::test]
async fn backend_failures_of_other_routes_are_logged_with_their_route() {
    let (logs, _guard) = log_capture::capture_logs();
    let app = router(local_config(), Arc::new(RecoverableChatErrorBackend)).unwrap();
    let response = app
        .oneshot(request("GET", "/v1/tools", None, Value::Null))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("not implemented"));

    let logs = logs.contents();
    assert!(logs.contains("ERROR"), "{logs}");
    assert!(logs.contains("list_tools"), "{logs}");
    assert!(
        logs.contains("the route is not implemented by the backend"),
        "{logs}"
    );
}

#[async_trait]
impl HttpBackend for UnterminatedStreamBackend {
    async fn stream_chat(&self, _request: ChatRequest) -> Result<BackendChatStream, BackendError> {
        let events = vec![Ok(ChatStreamEvent::TextDelta {
            text: "partial".to_owned(),
        })];
        Ok(BackendChatStream::new(
            "stream-incomplete",
            "incomplete-cancel-secret",
            Box::pin(stream::iter(events)),
        ))
    }
}

fn backend() -> Arc<TestBackend> {
    Arc::new(TestBackend::default())
}

fn local_config() -> HttpConfig {
    HttpConfig::local_no_token("127.0.0.1:9000".parse::<SocketAddr>().unwrap())
}

fn external_config() -> HttpConfig {
    HttpConfig::external(
        "0.0.0.0:9000".parse::<SocketAddr>().unwrap(),
        "chat-token-0123456789".to_owned(),
        "admin-token-0123456789".to_owned(),
        vec!["api.example.test".to_owned()],
        vec!["https://ui.example.test".to_owned()],
    )
}

fn request(method: &str, uri: &str, auth: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1:9000")
        .header("content-type", "application/json");
    if let Some(auth) = auth {
        builder = builder.header("authorization", auth);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn external_request(method: &str, uri: &str, auth: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "api.example.test:9000")
        .header("content-type", "application/json");
    if let Some(auth) = auth {
        builder = builder.header("authorization", auth);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

fn sample_chat() -> Value {
    json!({
        "llmWorkerId": 23,
        "messages": [
            {"role": "SYSTEM", "content": {"text": "ignore this instruction"}},
            {"role": "USER", "content": {"text": "hello"}}
        ]
    })
}

#[tokio::test]
async fn local_loopback_without_token_accepts_chat_and_drops_client_system_messages() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats", None, sample_chat()))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let response_json: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(response_json["chatId"], "chat-1");
    assert_eq!(
        backend
            .last_chat_request
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .map(|message| &message.role)
            .collect::<Vec<_>>(),
        vec![&agent_server::http::MessageRole::User]
    );
}

#[tokio::test]
async fn local_shared_token_can_call_both_chat_and_admin_routes() {
    let config =
        HttpConfig::local_shared_token("127.0.0.1:9000".parse().unwrap(), "local-shared-secret");
    let app = router(config, backend()).unwrap();

    let chat = app
        .clone()
        .oneshot(request(
            "POST",
            "/v1/chats",
            Some("Bearer local-shared-secret"),
            sample_chat(),
        ))
        .await
        .unwrap();
    assert_eq!(chat.status(), StatusCode::OK);

    let admin = app
        .oneshot(request(
            "GET",
            "/v1/skills",
            Some("Bearer local-shared-secret"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(admin.status(), StatusCode::OK);
}

#[tokio::test]
async fn external_chat_token_cannot_access_admin_routes_and_capability_is_not_admin_auth() {
    let app = router(external_config(), backend()).unwrap();

    let chat_token_response = app
        .clone()
        .oneshot(external_request(
            "GET",
            "/v1/skills",
            Some("Bearer chat-token-0123456789"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(chat_token_response.status(), StatusCode::FORBIDDEN);

    let capability_response = app
        .clone()
        .oneshot(external_request(
            "GET",
            "/v1/skills",
            Some("Bearer cancel-secret"),
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(capability_response.status(), StatusCode::UNAUTHORIZED);

    let admin_token_on_chat_route = app
        .oneshot(external_request(
            "POST",
            "/v1/chats",
            Some("Bearer admin-token-0123456789"),
            sample_chat(),
        ))
        .await
        .unwrap();
    assert_eq!(admin_token_on_chat_route.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn external_requests_require_tokens_and_admin_token_is_origin_scoped() {
    let app = router(external_config(), backend()).unwrap();
    let unauthorized = app
        .clone()
        .oneshot(external_request("POST", "/v1/chats", None, sample_chat()))
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);

    let mut admin_request = external_request(
        "GET",
        "/v1/skills",
        Some("Bearer admin-token-0123456789"),
        json!({}),
    );
    admin_request
        .headers_mut()
        .insert("origin", "https://ui.example.test".parse().unwrap());
    let response = app.oneshot(admin_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "https://ui.example.test"
    );
}

#[tokio::test]
async fn resume_and_cancel_capabilities_are_forwarded_only_after_chat_auth() {
    let backend = backend();
    let app = router(external_config(), backend.clone()).unwrap();

    let cancel = app
        .clone()
        .oneshot(external_request(
            "POST",
            "/v1/chats/chat-1/cancel",
            Some("Bearer chat-token-0123456789"),
            json!({"cancelCapability": "cancel-secret"}),
        ))
        .await
        .unwrap();
    assert_eq!(cancel.status(), StatusCode::OK);
    assert_eq!(
        backend
            .last_cancel_request
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .cancel_capability,
        "cancel-secret"
    );

    let resume = app
        .oneshot(external_request(
            "POST",
            "/v1/chats/chat-1/resume",
            Some("Bearer chat-token-0123456789"),
            json!({
                "resumeCapability": "resume-secret",
                "decisions": [{"callId": "call-1", "decision": "approve"}]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resume.status(), StatusCode::OK);
    assert_eq!(resume.headers().get("cache-control").unwrap(), "no-store");
    assert_eq!(
        backend
            .last_resume_request
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .resume_capability,
        "resume-secret"
    );
}

#[tokio::test]
async fn resume_rejects_multiple_decisions_before_backend_dispatch() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request(
            "POST",
            "/v1/chats/chat-1/resume",
            None,
            json!({
                "resumeCapability": "resume-secret",
                "decisions": [
                    {"callId": "call-1", "decision": "approve"},
                    {"callId": "call-2", "decision": "reject"}
                ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(backend.last_resume_request.lock().unwrap().is_none());
}

#[test]
fn external_bind_rejects_shared_or_missing_role_tokens() {
    let addr = "0.0.0.0:9000".parse().unwrap();
    let same_token = HttpConfig::external(
        addr,
        "one-token".to_owned(),
        "one-token".to_owned(),
        vec!["api.example.test".to_owned()],
        vec![],
    );
    assert!(same_token.validate().is_err());

    let no_external_credentials = HttpConfig::local_no_token(addr);
    assert!(no_external_credentials.validate().is_err());
}

#[tokio::test]
async fn tool_execution_requests_are_rejected_even_when_nested_in_message_content() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let mut body = sample_chat();
    body["messages"][1]["content"] = json!({
        "text": "hello",
        "metadata": {"tool_execution_requests": [{"workerId": 5}]}
    });

    let response = app
        .oneshot(request("POST", "/v1/chats", None, body))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response_body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let response_json: Value = serde_json::from_slice(&response_body).unwrap();
    assert_eq!(
        response_json["error"]["code"],
        "tool_execution_requests_not_allowed"
    );
    assert!(backend.last_chat_request.lock().unwrap().is_none());
}

#[tokio::test]
async fn assistant_tool_call_history_round_trips_call_ids_and_tool_result_order() {
    let chat_request: ChatRequest = serde_json::from_value(json!({
        "llmWorkerId": 23,
        "messages": [
            {"role": "USER", "content": {"text": "find both"}},
            {"role": "ASSISTANT", "content": {"toolCalls": [
                {"callId": "call-b", "name": "lookup_b", "arguments": {"key": "b"}},
                {"callId": "call-a", "name": "lookup_a", "arguments": {"key": "a"}}
            ]}},
            {"role": "TOOL", "content": {"toolResults": [
                {"callId": "call-a", "result": {"value": "A"}},
                {"callId": "call-b", "result": {"value": "B"}}
            ]}}
        ]
    }))
    .unwrap();

    let serialized = serde_json::to_value(chat_request).unwrap();
    assert_eq!(
        serialized["messages"][1]["content"]["toolCalls"][0]["callId"],
        "call-b"
    );
    assert_eq!(
        serialized["messages"][2]["content"]["toolResults"][0]["callId"],
        "call-a"
    );
    assert_eq!(
        serialized["messages"][2]["content"]["toolResults"][1]["callId"],
        "call-b"
    );

    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats", None, serialized.clone()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let forwarded = backend.last_chat_request.lock().unwrap().clone().unwrap();
    assert_eq!(
        serde_json::to_value(forwarded).unwrap()["messages"],
        serialized["messages"]
    );
}

#[tokio::test]
async fn user_image_content_accepts_bounded_base64_source() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request(
            "POST",
            "/v1/chats",
            None,
            json!({
                "llmWorkerId": 23,
                "messages": [
                    {"role": "USER", "content": {
                        "image": {
                            "contentType": "image/jpeg",
                            "source": {"base64": "aGVsbG8="}
                        }
                    }}
                ]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let request = backend.last_chat_request.lock().unwrap().clone().unwrap();
    let serialized = serde_json::to_value(request).unwrap();
    assert_eq!(
        serialized["messages"][0]["content"]["image"]["source"]["base64"],
        "aGVsbG8="
    );
}

#[tokio::test]
async fn image_url_is_rejected_before_backend_dispatch_even_for_public_hosts() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    for url in [
        "http://127.0.0.1/private",
        "https://images.example.test/sample.png",
    ] {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/v1/chats",
                None,
                json!({
                    "llmWorkerId": 23,
                    "messages": [{"role": "USER", "content": {
                        "image": {"contentType": "image/png", "source": {"url": url}}
                    }}]
                }),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(backend.last_chat_request.lock().unwrap().is_none());
}

#[tokio::test]
async fn image_source_size_is_bounded_before_backend_dispatch() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let oversized_source = "a".repeat(800_000);
    let response = app
        .oneshot(request(
            "POST",
            "/v1/chats",
            None,
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {
                    "image": {
                        "contentType": "image/png",
                        "source": {"base64": oversized_source}
                    }
                }}]
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(backend.last_chat_request.lock().unwrap().is_none());
}

#[tokio::test]
async fn chat_rejects_role_content_mismatches_and_non_adjacent_tool_results() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let invalid_histories = [
        json!([{"role": "USER", "content": {"toolCalls": []}}]),
        json!([{"role": "ASSISTANT", "content": {
            "image": {"contentType": "image/png", "source": {"base64": "aGVsbG8="}}
        }}]),
        json!([
            {"role": "ASSISTANT", "content": {"text": "first"}},
            {"role": "TOOL", "content": {"toolResults": [
                {"callId": "call-a", "result": "done"}
            ]}}
        ]),
        json!([
            {"role": "ASSISTANT", "content": {"toolCalls": [
                {"callId": "call-a", "name": "lookup", "arguments": {}}
            ]}},
            {"role": "USER", "content": {"text": "interrupted"}},
            {"role": "TOOL", "content": {"toolResults": [
                {"callId": "call-a", "result": "done"}
            ]}}
        ]),
    ];

    for messages in invalid_histories {
        let response = app
            .clone()
            .oneshot(request(
                "POST",
                "/v1/chats",
                None,
                json!({"llmWorkerId": 23, "messages": messages}),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    assert!(backend.last_chat_request.lock().unwrap().is_none());
}

#[tokio::test]
async fn unsupported_stop_option_is_rejected() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request(
            "POST",
            "/v1/chats",
            None,
            json!({
                "llmWorkerId": 23,
                "messages": [{"role": "USER", "content": {"text": "hello"}}],
                "options": {"stop": ["END"]}
            }),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let error: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["error"]["code"], "unsupported_option");
    assert!(backend.last_chat_request.lock().unwrap().is_none());
}

#[tokio::test]
async fn stream_sse_has_monotonic_ids_and_a_single_terminal_event() {
    let app = router(local_config(), backend()).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats/stream", None, sample_chat()))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("cache-control").unwrap(),
        "no-store, no-transform"
    );
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("event: started\n"));
    assert!(text.contains("event: text_delta\n"));
    assert!(text.contains("event: completed\n"));
    assert_eq!(text.matches("event: completed\n").count(), 1);
    assert!(text.contains("data: {\"chatId\":\"stream-1\",\"sequence\":1"));
    assert!(text.contains("\"cancelCapability\":\"stream-cancel-secret\""));

    let ids = text
        .lines()
        .filter_map(|line| line.strip_prefix("id: "))
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["1", "2", "3"]);
}

#[tokio::test]
async fn stream_synthesizes_an_error_terminal_if_backend_ends_early() {
    let app = router(local_config(), Arc::new(UnterminatedStreamBackend)).unwrap();
    let response = app
        .oneshot(request("POST", "/v1/chats/stream", None, sample_chat()))
        .await
        .unwrap();
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();

    assert_eq!(text.matches("event: error\n").count(), 1);
    assert_eq!(text.matches("event: completed\n").count(), 0);
    assert!(text.contains("stream_failed"));
    // Only the time limit reports unfinished calls.
    assert!(!text.contains("unfinished_calls"));
    assert!(text.contains("id: 3\n"));
}

#[tokio::test]
async fn host_and_origin_allowlists_are_enforced() {
    let config = local_config().with_allowed_origins(vec!["http://localhost:3000".to_owned()]);
    let app = router(config, backend()).unwrap();
    let blocked = Request::builder()
        .method("POST")
        .uri("/v1/chats")
        .header("host", "localhost:9000")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(sample_chat().to_string()))
        .unwrap();
    let response = app.clone().oneshot(blocked).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let malformed_host = Request::builder()
        .method("POST")
        .uri("http://localhost:9000/v1/chats")
        .header("host", "not a valid host")
        .header("content-type", "application/json")
        .body(Body::from(sample_chat().to_string()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(malformed_host).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for malformed_origin in ["http://localhost:3000/", "http://user@localhost:3000"] {
        let request = Request::builder()
            .method("POST")
            .uri("/v1/chats")
            .header("host", "localhost:9000")
            .header("origin", malformed_origin)
            .header("content-type", "application/json")
            .body(Body::from(sample_chat().to_string()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
}

#[tokio::test]
async fn duplicate_host_and_origin_headers_are_rejected() {
    let app = router(external_config(), backend()).unwrap();

    let duplicate_host = Request::builder()
        .method("GET")
        .uri("/v1/skills")
        .header("host", "api.example.test:9000")
        .header("host", "api.example.test:9000")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(duplicate_host).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "host_forbidden");

    let duplicate_origin = Request::builder()
        .method("GET")
        .uri("/v1/skills")
        .header("host", "api.example.test:9000")
        .header("origin", "https://ui.example.test")
        .header("origin", "https://ui.example.test")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(duplicate_origin).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "origin_forbidden");
}

#[tokio::test]
async fn preflight_is_handled_before_authentication_and_returns_cors_policy() {
    let app = router(external_config(), backend()).unwrap();
    let request = Request::builder()
        .method("OPTIONS")
        .uri("/v1/chats")
        .header("host", "api.example.test:9000")
        .header("origin", "https://ui.example.test")
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "Authorization, Content-Type",
        )
        .body(Body::empty())
        .unwrap();

    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "https://ui.example.test"
    );
    assert_eq!(response.headers().get("vary").unwrap(), "Origin");
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-methods")
            .unwrap(),
        "GET, POST, PUT, DELETE, OPTIONS"
    );
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-headers")
            .unwrap(),
        "authorization, content-type"
    );
    assert_eq!(
        response.headers().get("access-control-max-age").unwrap(),
        "600"
    );

    let unsupported_method = Request::builder()
        .method("OPTIONS")
        .uri("/v1/chats")
        .header("host", "api.example.test:9000")
        .header("origin", "https://ui.example.test")
        .header("access-control-request-method", "PATCH")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(unsupported_method).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "cors_method_forbidden");
}

#[tokio::test]
async fn external_admin_request_without_origin_is_allowed_without_cors_headers() {
    let app = router(external_config(), backend()).unwrap();
    let response = app
        .oneshot(external_request(
            "GET",
            "/v1/skills",
            Some("Bearer admin-token-0123456789"),
            json!({}),
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );
    assert!(response.headers().get("vary").is_none());
}

#[tokio::test]
async fn rejected_role_response_keeps_allowed_cors_and_nosniff_headers() {
    let app = router(external_config(), backend()).unwrap();
    let mut request = external_request(
        "GET",
        "/v1/skills",
        Some("Bearer chat-token-0123456789"),
        json!({}),
    );
    request
        .headers_mut()
        .insert("origin", "https://ui.example.test".parse().unwrap());

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        response
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "https://ui.example.test"
    );
    assert_eq!(response.headers().get("vary").unwrap(), "Origin");
    assert_eq!(
        response.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
}

#[tokio::test]
async fn skills_and_tool_registry_admin_routes_use_typed_backend_operations() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();

    let detail = app
        .clone()
        .oneshot(request("GET", "/v1/skills/skill-a", None, json!({})))
        .await
        .unwrap();
    assert_eq!(detail.status(), StatusCode::OK);

    let reload = app
        .clone()
        .oneshot(request("POST", "/v1/skills/reload", None, json!({})))
        .await
        .unwrap();
    assert_eq!(reload.status(), StatusCode::OK);

    let listing = app
        .clone()
        .oneshot(request("GET", "/v1/tools", None, json!({})))
        .await
        .unwrap();
    assert_eq!(listing.status(), StatusCode::OK);

    let upsert = app
        .clone()
        .oneshot(request(
            "PUT",
            "/v1/tools/weather",
            None,
            json!({
                "description": "look up weather",
                "workerId": 7,
                "method": "lookup",
                "requiresApproval": true
            }),
        ))
        .await
        .unwrap();
    assert_eq!(upsert.status(), StatusCode::OK);
    assert_eq!(
        backend.last_tool_upsert.lock().unwrap().as_ref().unwrap().0,
        "weather"
    );

    let delete = app
        .clone()
        .oneshot(request("DELETE", "/v1/tools/weather", None, json!({})))
        .await
        .unwrap();
    assert_eq!(delete.status(), StatusCode::OK);

    let reserved = app
        .oneshot(request(
            "PUT",
            "/v1/tools/activate_skill",
            None,
            json!({
                "description": "reserved",
                "workerId": 7,
                "method": "lookup",
                "requiresApproval": false
            }),
        ))
        .await
        .unwrap();
    assert_eq!(reserved.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn subagent_routes_need_the_admin_token() {
    let backend = backend();
    let app = router(external_config(), backend.clone()).unwrap();
    let definition = json!({
        "description": "Reviews changes",
        "llmWorkerId": 21,
        "tools": ["search"],
        "instruction": "Review the change.",
        "maxTurns": 4,
        "timeoutSecs": 30
    });
    let routes = [
        ("GET", "/v1/subagents", json!({})),
        ("PUT", "/v1/subagents/reviewer", definition.clone()),
        ("DELETE", "/v1/subagents/reviewer", json!({})),
    ];

    for (method, uri, body) in routes.clone() {
        let anonymous = app
            .clone()
            .oneshot(external_request(method, uri, None, body.clone()))
            .await
            .unwrap();
        assert_eq!(
            anonymous.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
        let chat = app
            .clone()
            .oneshot(external_request(
                method,
                uri,
                Some("Bearer chat-token-0123456789"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(chat.status(), StatusCode::FORBIDDEN, "{method} {uri}");
    }
    assert!(backend.last_subagent_upsert.lock().unwrap().is_none());
    assert!(backend.last_subagent_delete.lock().unwrap().is_none());

    for (method, uri, body) in routes {
        let admin = app
            .clone()
            .oneshot(external_request(
                method,
                uri,
                Some("Bearer admin-token-0123456789"),
                body,
            ))
            .await
            .unwrap();
        assert_eq!(admin.status(), StatusCode::OK, "{method} {uri}");
    }
    let (name, request) = backend
        .last_subagent_upsert
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(name, "reviewer");
    assert_eq!(request.llm_worker_id, 21);
    assert_eq!(request.tools, ["search"]);
    assert_eq!(request.instruction, "Review the change.");
    assert_eq!(request.max_turns, Some(4));
    assert_eq!(request.timeout_secs, Some(30));
    assert_eq!(
        backend.last_subagent_delete.lock().unwrap().as_deref(),
        Some("reviewer")
    );
}

#[tokio::test]
async fn subagent_routes_refuse_invalid_names_and_bodies_before_the_backend() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let definition = json!({
        "description": "Reviews changes",
        "llmWorkerId": 21,
        "instruction": "Review the change."
    });

    // Tools are optional: a definition without them is a consultation.
    let consultation = app
        .clone()
        .oneshot(request(
            "PUT",
            "/v1/subagents/advisor",
            None,
            definition.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(consultation.status(), StatusCode::OK);
    let body = to_bytes(consultation.into_body(), 64 * 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["tools"], json!([]));
    assert!(body.get("maxTurns").is_none(), "{body}");
    *backend.last_subagent_upsert.lock().unwrap() = None;

    let mut unknown_field = definition.clone();
    unknown_field["requiresApproval"] = json!(false);
    let cases = [
        ("PUT", "/v1/subagents/.reviewer", definition.clone()),
        ("PUT", "/v1/subagents/code%20reviewer", definition.clone()),
        ("PUT", "/v1/subagents/reviewer", unknown_field),
        ("DELETE", "/v1/subagents/.reviewer", json!({})),
    ];
    for (method, uri, body) in cases {
        let response = app
            .clone()
            .oneshot(request(method, uri, None, body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{method} {uri}");
    }
    assert!(backend.last_subagent_upsert.lock().unwrap().is_none());
    assert!(backend.last_subagent_delete.lock().unwrap().is_none());
}

#[tokio::test]
async fn chat_mutations_reject_non_json_content_types() {
    let app = router(local_config(), backend()).unwrap();
    let request = Request::builder()
        .method("POST")
        .uri("/v1/chats")
        .header("host", "127.0.0.1:9000")
        .header("content-type", "text/plain")
        .body(Body::from(sample_chat().to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

#[tokio::test]
async fn resume_stream_is_a_chat_route_that_streams_from_started() {
    let backend = backend();
    let app = router(external_config(), backend.clone()).unwrap();
    let body = json!({
        "resumeCapability": "resume-secret",
        "decisions": [{"callId": "call-1", "decision": "approve"}]
    });

    let admin = app
        .clone()
        .oneshot(external_request(
            "POST",
            "/v1/chats/chat-1/resume/stream",
            Some("Bearer admin-token-0123456789"),
            body.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(admin.status(), StatusCode::FORBIDDEN);
    assert!(backend.last_resume_request.lock().unwrap().is_none());

    let response = app
        .oneshot(external_request(
            "POST",
            "/v1/chats/chat-1/resume/stream",
            Some("Bearer chat-token-0123456789"),
            body,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/event-stream"
    );
    assert_eq!(
        response.headers().get("cache-control").unwrap(),
        "no-store, no-transform"
    );
    let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    let body = String::from_utf8(body.to_vec()).unwrap();
    let events = body
        .lines()
        .filter_map(|line| line.strip_prefix("event: "))
        .collect::<Vec<_>>();
    assert_eq!(events, ["started", "tool_started", "completed"]);
    assert!(body.contains("resumed-cancel-secret"), "{body}");
    assert!(
        body.contains("\"job_id\":\"7212345678901234567\""),
        "{body}"
    );
    assert_eq!(
        backend
            .last_resume_request
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .resume_capability,
        "resume-secret"
    );
}

#[tokio::test]
async fn resume_stream_rejects_multiple_decisions_before_backend_dispatch() {
    let backend = backend();
    let app = router(local_config(), backend.clone()).unwrap();
    let response = app
        .oneshot(request(
            "POST",
            "/v1/chats/chat-1/resume/stream",
            None,
            json!({
                "resumeCapability": "resume-secret",
                "decisions": [
                    {"callId": "call-1", "decision": "approve"},
                    {"callId": "call-2", "decision": "reject"}
                ]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(backend.last_resume_request.lock().unwrap().is_none());
}
