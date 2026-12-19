//! HTTP/JSON and SSE boundary for the Agent Server.
//!
//! This module deliberately depends only on the injected backend contract. The
//! backend is responsible for skills, chat orchestration, and jobworkerp access.

use std::{
    borrow::Cow, collections::HashSet, convert::Infallible, error::Error, fmt, net::SocketAddr,
    pin::Pin, sync::Arc,
};

use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, State, rejection::JsonRejection},
    http::{HeaderName, HeaderValue, StatusCode, header},
    middleware,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post, put},
};
use futures_util::{Stream, StreamExt, stream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::names::{RESERVED_TOOL_NAMES, valid_public_name};
use crate::tool_registry::{valid_fixed_arguments, valid_tool_timeout};

const DEFAULT_MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_CONFIGURED_BODY_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_BASE64_CHARS: usize = 512 * 1024;

mod security;

use security::OriginKey;

/// Authentication choices are explicit so an external listener cannot
/// accidentally inherit the local no-token behavior.
#[derive(Clone)]
pub enum HttpAuth {
    LocalNoToken,
    LocalSharedToken(String),
    External {
        chat_token: String,
        admin_token: String,
    },
}

/// Bind and browser-origin policy for the HTTP server.
#[derive(Clone)]
pub struct HttpConfig {
    pub bind_addr: SocketAddr,
    pub auth: HttpAuth,
    /// Host names or IP literals, without ports. Wildcards are never accepted.
    pub allowed_hosts: Vec<String>,
    /// Exact HTTP(S) origins. An empty list disables browser-origin requests.
    pub allowed_origins: Vec<String>,
    pub max_body_bytes: usize,
}

impl HttpConfig {
    /// Create an explicitly unauthenticated loopback-only configuration.
    pub fn local_no_token(bind_addr: SocketAddr) -> Self {
        Self::local(bind_addr, HttpAuth::LocalNoToken)
    }

    /// Create a loopback-only configuration whose single token can call both
    /// chat and administrator routes.
    pub fn local_shared_token(bind_addr: SocketAddr, token: impl Into<String>) -> Self {
        Self::local(bind_addr, HttpAuth::LocalSharedToken(token.into()))
    }

    /// Create an externally-bound configuration with role-separated tokens.
    pub fn external(
        bind_addr: SocketAddr,
        chat_token: impl Into<String>,
        admin_token: impl Into<String>,
        allowed_hosts: Vec<String>,
        allowed_origins: Vec<String>,
    ) -> Self {
        Self {
            bind_addr,
            auth: HttpAuth::External {
                chat_token: chat_token.into(),
                admin_token: admin_token.into(),
            },
            allowed_hosts,
            allowed_origins,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }

    /// Replace the exact browser-origin allowlist.
    pub fn with_allowed_origins(mut self, allowed_origins: Vec<String>) -> Self {
        self.allowed_origins = allowed_origins;
        self
    }

    /// Change the request-body cap, constrained to a finite positive size.
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// Validate bind scope, authentication, and origin/host restrictions.
    pub fn validate(&self) -> Result<(), HttpConfigError> {
        let loopback_bind = self.bind_addr.ip().is_loopback();
        match &self.auth {
            HttpAuth::LocalNoToken if !loopback_bind => {
                return Err(HttpConfigError::new(
                    "no-token mode is permitted only on a loopback bind address",
                ));
            }
            HttpAuth::LocalSharedToken(token) => {
                if !loopback_bind {
                    return Err(HttpConfigError::new(
                        "a local shared token is permitted only on a loopback bind address",
                    ));
                }
                security::validate_token("local shared token", token)?;
            }
            HttpAuth::External {
                chat_token,
                admin_token,
            } => {
                security::validate_token("chat token", chat_token)?;
                security::validate_token("admin token", admin_token)?;
                if security::constant_time_eq(chat_token.as_bytes(), admin_token.as_bytes()) {
                    return Err(HttpConfigError::new(
                        "external chat and admin tokens must be distinct",
                    ));
                }
            }
            HttpAuth::LocalNoToken => {}
        }

        if self.allowed_hosts.is_empty() {
            return Err(HttpConfigError::new(
                "at least one allowed host is required",
            ));
        }
        for host in &self.allowed_hosts {
            let normalized = security::normalize_host(host)
                .ok_or_else(|| HttpConfigError::new("an allowed host is invalid"))?;
            if normalized == "*" {
                return Err(HttpConfigError::new("wildcard hosts are not permitted"));
            }
            if security::loopback_bind_is_local(&self.auth)
                && !security::is_loopback_host(&normalized)
            {
                return Err(HttpConfigError::new(
                    "local mode may allow only localhost or loopback IP hosts",
                ));
            }
        }

        for origin in &self.allowed_origins {
            let parsed = security::parse_origin(origin)
                .ok_or_else(|| HttpConfigError::new("an allowed origin is invalid"))?;
            if origin.trim() == "*" || origin.eq_ignore_ascii_case("null") {
                return Err(HttpConfigError::new(
                    "wildcard and null origins are not permitted",
                ));
            }
            if security::loopback_bind_is_local(&self.auth)
                && (!security::is_loopback_host(&parsed.host)
                    || !self.allowed_hosts.iter().any(|host| {
                        security::normalize_host(host).as_deref() == Some(parsed.host.as_str())
                    }))
            {
                return Err(HttpConfigError::new(
                    "local mode may allow only origins on configured loopback hosts",
                ));
            }
        }

        if self.max_body_bytes == 0 || self.max_body_bytes > MAX_CONFIGURED_BODY_BYTES {
            return Err(HttpConfigError::new(
                "the HTTP body limit must be between 1 byte and 64 MiB",
            ));
        }
        Ok(())
    }

    fn local(bind_addr: SocketAddr, auth: HttpAuth) -> Self {
        let mut allowed_hosts = vec!["localhost".to_owned()];
        let bind_host = bind_addr.ip().to_string();
        if !allowed_hosts.iter().any(|host| host == &bind_host) {
            allowed_hosts.push(bind_host);
        }
        Self {
            bind_addr,
            auth,
            allowed_hosts,
            allowed_origins: Vec::new(),
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        }
    }
}

/// A startup-configuration error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HttpConfigError(String);

impl HttpConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for HttpConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for HttpConfigError {}

/// The only entry point needed by the process integration layer. It fails
/// closed before a listener can be started with an unsafe authentication setup.
pub fn router(
    config: HttpConfig,
    backend: Arc<dyn HttpBackend>,
) -> Result<Router, HttpConfigError> {
    config.validate()?;

    let state = AppState::new(config, backend);
    Ok(Router::new()
        .route("/v1/chats", post(start_chat))
        .route("/v1/chats/stream", post(stream_chat))
        .route("/v1/chats/{chat_id}/resume", post(resume_chat))
        .route(
            "/v1/chats/{chat_id}/resume/stream",
            post(resume_chat_stream),
        )
        .route("/v1/chats/{chat_id}/cancel", post(cancel_chat))
        .route("/v1/skills", get(list_skills))
        .route("/v1/skills/reload", post(reload_skills))
        .route("/v1/skills/{name}", get(skill_detail))
        .route("/v1/tools", get(list_tools))
        .route("/v1/tools/{name}", put(upsert_tool).delete(delete_tool))
        .route("/v1/subagents", get(list_subagents))
        .route(
            "/v1/subagents/{name}",
            put(upsert_subagent).delete(delete_subagent),
        )
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(state.config.max_body_bytes))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security::security_middleware,
        ))
        .with_state(state))
}

/// Typed interface supplied by the process integration layer. Implementations
/// may connect to orchestration/storage code, but the HTTP module has no direct
/// jobworkerp dependency or concrete backend.
#[async_trait]
pub trait HttpBackend: Send + Sync + 'static {
    async fn start_chat(&self, _request: ChatRequest) -> Result<ChatResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn stream_chat(&self, _request: ChatRequest) -> Result<BackendChatStream, BackendError> {
        Err(BackendError::unavailable())
    }

    /// Validate and consume the supplied chat-scoped capability in the backend;
    /// it does not replace the HTTP chat bearer token.
    async fn resume_chat(
        &self,
        _chat_id: String,
        _request: ResumeRequest,
    ) -> Result<ChatResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    /// Like `resume_chat`, but returns once the approval has been claimed and passed its checks,
    /// and streams the rest. A refusal before that is an error here, not an event, so it gets the
    /// same HTTP error as `resume_chat`.
    async fn resume_chat_stream(
        &self,
        _chat_id: String,
        _request: ResumeRequest,
    ) -> Result<BackendChatStream, BackendError> {
        Err(BackendError::unavailable())
    }

    /// Validate the capability against this chat's owned jobs before cancelling;
    /// the HTTP layer never treats it as route authentication.
    async fn cancel_chat(
        &self,
        _chat_id: String,
        _request: CancelRequest,
    ) -> Result<CancelResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn list_skills(&self) -> Result<SkillListResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn skill_detail(&self, _name: String) -> Result<SkillDetail, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn reload_skills(&self) -> Result<SkillReloadResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn list_tools(&self) -> Result<ToolListResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn upsert_tool(
        &self,
        _name: String,
        _request: ToolUpsertRequest,
    ) -> Result<ToolRecord, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn delete_tool(&self, _name: String) -> Result<ToolDeleteResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn list_subagents(&self) -> Result<SubagentListResponse, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn upsert_subagent(
        &self,
        _name: String,
        _request: SubagentUpsertRequest,
    ) -> Result<SubagentRecord, BackendError> {
        Err(BackendError::unavailable())
    }

    async fn delete_subagent(&self, _name: String) -> Result<SubagentDeleteResponse, BackendError> {
        Err(BackendError::unavailable())
    }
}

/// A backend failure is intentionally opaque to HTTP clients; details can be
/// retained by the backend's own diagnostics without exposing internal paths.
/// A rejection is the exception: the caller's request was wrong, and its message says why.
#[derive(Clone)]
pub struct BackendError {
    message: String,
    cancel_chat_id: Option<String>,
    cancel_capability: Option<String>,
    kind: Option<FailureKind>,
    /// The history up to where a started chat stopped, returned with the error.
    history: Option<Vec<ChatMessage>>,
}

/// What a failure means to the client beyond its generic error; the two never come together.
#[derive(Clone)]
enum FailureKind {
    // Boxed to keep `BackendError` small: it is the error type of most backend calls.
    Limit(Box<ChatLimitFailure>),
    Rejected(Rejection),
}

/// Why the backend refused a request that sending again unchanged cannot fix.
#[derive(Clone, Copy, Debug)]
pub enum Rejection {
    /// The tool definition does not fit the registry or the Worker's method.
    InvalidTool,
    /// The named tool is not registered.
    ToolNotFound,
    /// The subagent definition does not fit the registry, jobworkerp or the registered tools.
    InvalidSubagent,
    /// The named subagent is not registered.
    SubagentNotFound,
}

/// A chat stopped at one of its limits rather than failing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatLimitFailure {
    pub chat_id: String,
    pub limit: ChatLimit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatLimit {
    /// The time limit, with the tool jobs left running.
    Time {
        unfinished_calls: Vec<UnfinishedCall>,
    },
    /// The model turn limit. The chat stops between turns, so no tool job is left running; a job
    /// whose result is uncertain is still owned and reported through the cancel capability.
    Turns,
}

impl ChatLimit {
    /// The error code and message, the same in the HTTP body and the SSE `error` event.
    fn code_and_message(&self) -> (&'static str, &'static str) {
        match self {
            Self::Time { .. } => ("time_limit_exceeded", "the chat reached its time limit"),
            Self::Turns => ("turn_limit_exceeded", "the chat reached its turn limit"),
        }
    }

    /// 504 for the time limit: the chat ran out of time while any tool job it was waiting for
    /// keeps running. The turn limit stays 502 like any chat that could not complete; its code
    /// tells it apart.
    fn status(&self) -> StatusCode {
        match self {
            Self::Time { .. } => StatusCode::GATEWAY_TIMEOUT,
            Self::Turns => StatusCode::BAD_GATEWAY,
        }
    }

    /// Only the time limit reports unfinished calls, possibly none.
    fn unfinished_calls(&self) -> Option<&[UnfinishedCall]> {
        match self {
            Self::Time { unfinished_calls } => Some(unfinished_calls),
            Self::Turns => None,
        }
    }
}

/// A tool call whose job was still running at the time limit. The job is not cancelled; the
/// caller can follow it on jobworkerp by `job_id` (decimal text, because job IDs exceed the
/// integers JSON clients handle exactly).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnfinishedCall {
    pub call_id: String,
    pub name: String,
    pub job_id: String,
}

impl fmt::Debug for BackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BackendError")
            .field("message", &self.message)
            .field(
                "cancel_chat_id",
                &self.cancel_chat_id.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "cancel_capability",
                &self.cancel_capability.as_ref().map(|_| "[REDACTED]"),
            )
            .field("limit", &self.chat_limit().map(|failure| &failure.limit))
            .field("rejection", &self.rejection())
            .field("history_messages", &self.history.as_ref().map(Vec::len))
            .finish()
    }
}

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            cancel_chat_id: None,
            cancel_capability: None,
            kind: None,
            history: None,
        }
    }

    /// A refusal whose message is safe to return to the caller.
    pub fn rejected(rejection: Rejection, message: impl Into<String>) -> Self {
        Self {
            kind: Some(FailureKind::Rejected(rejection)),
            ..Self::new(message)
        }
    }

    pub fn rejection(&self) -> Option<Rejection> {
        match self.kind {
            Some(FailureKind::Rejected(rejection)) => Some(rejection),
            _ => None,
        }
    }

    /// Only a resumed request which actually started and retained a job may receive this bearer.
    pub fn with_cancel_capability(message: impl Into<String>, capability: String) -> Self {
        Self {
            cancel_capability: Some(capability),
            ..Self::new(message)
        }
    }

    /// Only a chat with a still-owned job may disclose this cancellation context on failure.
    pub fn with_chat_cancel(
        message: impl Into<String>,
        chat_id: String,
        capability: String,
    ) -> Self {
        Self {
            cancel_chat_id: Some(chat_id),
            cancel_capability: Some(capability),
            ..Self::new(message)
        }
    }

    /// Marks the failure as one of the chat's limits, so the client gets a distinct code.
    pub fn with_chat_limit(mut self, chat_id: String, limit: ChatLimit) -> Self {
        self.kind = Some(FailureKind::Limit(Box::new(ChatLimitFailure {
            chat_id,
            limit,
        })));
        self
    }

    /// Returns the history up to where the chat stopped along with the error, so that the client
    /// can answer the calls left without a result and send it again as a new chat.
    pub fn with_history(mut self, history: Vec<ChatMessage>) -> Self {
        self.history = Some(history);
        self
    }

    pub fn history(&self) -> Option<&[ChatMessage]> {
        self.history.as_deref()
    }

    pub fn chat_limit(&self) -> Option<&ChatLimitFailure> {
        match &self.kind {
            Some(FailureKind::Limit(failure)) => Some(failure.as_ref()),
            _ => None,
        }
    }

    pub fn cancel_chat_id(&self) -> Option<&str> {
        self.cancel_chat_id.as_deref()
    }

    pub fn cancel_capability(&self) -> Option<&str> {
        self.cancel_capability.as_deref()
    }

    pub(crate) fn unavailable() -> Self {
        Self::new("the route is not implemented by the backend")
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for BackendError {}

pub type ChatEventStream =
    Pin<Box<dyn Stream<Item = Result<ChatStreamEvent, BackendError>> + Send>>;

/// Stream id and event source returned by a chat backend.
pub struct BackendChatStream {
    pub chat_id: String,
    /// Available before the first model job starts so the client can cancel in-flight work.
    pub cancel_capability: String,
    pub events: ChatEventStream,
}

impl BackendChatStream {
    pub fn new(
        chat_id: impl Into<String>,
        cancel_capability: impl Into<String>,
        events: ChatEventStream,
    ) -> Self {
        Self {
            chat_id: chat_id.into(),
            cancel_capability: cancel_capability.into(),
            events,
        }
    }
}

#[derive(Clone)]
struct AppState {
    config: HttpConfig,
    backend: Arc<dyn HttpBackend>,
    allowed_hosts: HashSet<String>,
    allowed_origins: HashSet<OriginKey>,
}

impl AppState {
    fn new(config: HttpConfig, backend: Arc<dyn HttpBackend>) -> Self {
        let allowed_hosts = config
            .allowed_hosts
            .iter()
            .filter_map(|host| security::normalize_host(host))
            .collect();
        let allowed_origins = config
            .allowed_origins
            .iter()
            .filter_map(|origin| security::parse_origin(origin))
            .collect();
        Self {
            config,
            backend,
            allowed_hosts,
            allowed_origins,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatRequest {
    pub llm_worker_id: u64,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub options: Option<ChatOptions>,
    /// Optional consistency check; route selection remains authoritative.
    #[serde(default)]
    pub stream: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatOptions {
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatMessage {
    pub role: MessageRole,
    pub content: ChatContent,
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ChatContent {
    Text(TextContent),
    ToolCalls(ToolCallsContent),
    ToolResults(ToolResultsContent),
    Image(ImageContent),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TextContent {
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultsContent {
    #[serde(rename = "toolResults", alias = "tool_results")]
    pub tool_results: Vec<ToolResult>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCallsContent {
    #[serde(rename = "toolCalls", alias = "tool_calls")]
    pub tool_calls: Vec<AssistantToolCall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssistantToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImageContent {
    pub image: ImagePayload,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImagePayload {
    pub content_type: String,
    pub source: ImageSource,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ImageSource {
    Url(String),
    Base64(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolResult {
    pub call_id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub result: Value,
    #[serde(default)]
    pub is_error: bool,
    /// The jobworkerp job that produced the result, as decimal text. A client may send it back
    /// with the history; it is kept for the caller and never used to choose a job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatStatus {
    Completed,
    ApprovalRequired,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChatResponse {
    pub chat_id: String,
    pub status: ChatStatus,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_capability: Option<String>,
    #[serde(default)]
    pub pending_calls: Vec<PendingCall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PendingCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ResumeRequest {
    pub resume_capability: String,
    pub decisions: Vec<ToolDecision>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolDecision {
    pub call_id: String,
    pub decision: ApprovalDecision,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Reject,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelRequest {
    pub cancel_capability: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CancelResponse {
    pub chat_id: String,
    pub cancelled: bool,
}

/// Backend-to-SSE events. The route adds a monotonically increasing sequence
/// and the backend chat id, and guarantees exactly one terminal frame.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatStreamEvent {
    Started {
        #[serde(rename = "cancelCapability")]
        cancel_capability: String,
    },
    TextDelta {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolStarted {
        call_id: String,
        name: String,
        job_id: String,
    },
    ToolResult {
        call_id: String,
        result: Value,
        #[serde(default)]
        is_error: bool,
    },
    /// A `text_delta`, `tool_call`, `tool_started`, or `tool_result` event of the subagent running
    /// the chat's `delegate_task` call `parent_call_id`. It comes whole inside its own type so
    /// that a client that does not know subagents passes over it, rather than taking the
    /// subagent's calls and text for the chat's own.
    SubagentProgress {
        parent_call_id: String,
        event: Box<ChatStreamEvent>,
    },
    ApprovalRequired {
        pending_calls: Vec<PendingCall>,
        resume_capability: String,
        /// The history up to the pending call, as `ChatResponse.messages`. The pending call and
        /// the calls after it in the same response have no result yet.
        #[serde(default)]
        messages: Vec<ChatMessage>,
    },
    Completed {
        response: Option<ChatResponse>,
    },
    Error {
        code: String,
        message: String,
        /// Present, possibly empty, exactly for the time limit (`ChatStreamEvent::limit`), as
        /// `unfinishedCalls` is in the 504 body.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unfinished_calls: Option<Vec<UnfinishedCall>>,
        /// The history up to where a started chat stopped; calls whose result did not arrive have
        /// none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<ChatMessage>>,
    },
}

impl ChatStreamEvent {
    pub fn failure(code: &str, message: &str) -> Self {
        Self::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            unfinished_calls: None,
            messages: None,
        }
    }

    pub fn limit(limit: &ChatLimit) -> Self {
        let (code, message) = limit.code_and_message();
        Self::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            unfinished_calls: limit.unfinished_calls().map(<[UnfinishedCall]>::to_vec),
            messages: None,
        }
    }

    /// The terminal event of a chat that stopped with `error`: its limit or a generic failure,
    /// with the history up to where it stopped.
    pub fn stopped(error: BackendError) -> Self {
        let (code, message, unfinished_calls) = match error.chat_limit() {
            Some(failure) => {
                let (code, message) = failure.limit.code_and_message();
                let unfinished_calls = failure.limit.unfinished_calls().map(<[_]>::to_vec);
                (code, message, unfinished_calls)
            }
            None => (
                "orchestration_failed",
                "the Agent Server could not complete the chat",
                None,
            ),
        };
        Self::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            unfinished_calls,
            messages: error.history,
        }
    }

    fn event_name(&self) -> &'static str {
        match self {
            Self::Started { .. } => "started",
            Self::TextDelta { .. } => "text_delta",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolStarted { .. } => "tool_started",
            Self::ToolResult { .. } => "tool_result",
            Self::SubagentProgress { .. } => "subagent_progress",
            Self::ApprovalRequired { .. } => "approval_required",
            Self::Completed { .. } => "completed",
            Self::Error { .. } => "error",
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::ApprovalRequired { .. } | Self::Completed { .. } | Self::Error { .. }
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillListResponse {
    pub skills: Vec<SkillSummary>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillDetail {
    pub name: String,
    pub description: String,
    pub body: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillReloadResponse {
    pub loaded_count: usize,
    pub diagnostics: Vec<SkillDiagnostic>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillDiagnostic {
    pub scope: SkillDiagnosticScope,
    pub name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillDiagnosticScope {
    Root,
    Skill,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolListResponse {
    pub tools: Vec<ToolRecord>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolRecord {
    pub name: String,
    pub description: String,
    pub worker_id: u64,
    pub method: String,
    pub requires_approval: bool,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub fixed_arguments: Map<String, Value>,
}

/// Input intentionally omits `input_schema`; schema authority stays with the
/// backend's worker-method lookup, not an HTTP caller.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolUpsertRequest {
    pub description: String,
    pub worker_id: u64,
    pub method: String,
    pub requires_approval: bool,
    /// How long the tool's job may run on jobworkerp, in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Arguments decided here instead of by the model.
    #[serde(default)]
    pub fixed_arguments: Map<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolDeleteResponse {
    pub name: String,
    pub deleted: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentListResponse {
    pub subagents: Vec<SubagentRecord>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentRecord {
    pub name: String,
    pub description: String,
    pub llm_worker_id: u64,
    /// Registered tool names the subagent may call. Empty for a subagent that is only consulted.
    pub tools: Vec<String>,
    pub instruction: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentUpsertRequest {
    pub description: String,
    pub llm_worker_id: u64,
    #[serde(default)]
    pub tools: Vec<String>,
    pub instruction: String,
    /// How many model turns one run may take, up to the chat's turn limit.
    #[serde(default)]
    pub max_turns: Option<u32>,
    /// How long one run may take, in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentDeleteResponse {
    pub name: String,
    pub deleted: bool,
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: Cow<'static, str>,
}

struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: Cow<'static, str>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn bad_request(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn backend() -> Self {
        Self::new(
            StatusCode::BAD_GATEWAY,
            "backend_error",
            "the Agent Server backend could not complete the request",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorEnvelope {
                error: ErrorBody {
                    code: self.code,
                    message: self.message,
                },
            }),
        )
            .into_response()
    }
}

async fn start_chat(
    State(state): State<AppState>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match decode_chat_json(payload) {
        Ok(request) => match prepare_chat_request(request, false) {
            Ok(request) => request,
            Err(error) => return error.into_response(),
        },
        Err(error) => return error.into_response(),
    };
    match state.backend.start_chat(request).await {
        Ok(response) => security::no_store(Json(response).into_response()),
        Err(error) => chat_failure(&error),
    }
}

/// The response for a failed chat or resume: its limit or the generic error, without the backend's
/// error text. It adds the cancellation context the backend allows (a chat still owning a job;
/// a restored resume's new capability, which the caller has not seen) and the history up to where
/// the chat stopped. A limit's cancel capability is included only while the chat still owns a job.
fn chat_failure(error: &BackendError) -> Response {
    let capability = error
        .cancel_capability()
        .filter(|value| valid_capability(value));
    let (status, body) = match error.chat_limit() {
        Some(failure) => {
            let (code, message) = failure.limit.code_and_message();
            (
                failure.limit.status(),
                ChatFailureBody {
                    error: ErrorBody {
                        code,
                        message: Cow::Borrowed(message),
                    },
                    chat_id: Some(&failure.chat_id),
                    unfinished_calls: failure.limit.unfinished_calls(),
                    cancel_capability: capability,
                    messages: error.history(),
                },
            )
        }
        None => {
            let (chat_id, cancel_capability) = match (error.cancel_chat_id(), capability) {
                (Some(chat_id), Some(capability)) if valid_capability(chat_id) => {
                    (Some(chat_id), Some(capability))
                }
                (None, capability) => (None, capability),
                _ => (None, None),
            };
            let ApiError {
                status,
                code,
                message,
            } = ApiError::backend();
            (
                status,
                ChatFailureBody {
                    error: ErrorBody { code, message },
                    chat_id,
                    unfinished_calls: None,
                    cancel_capability,
                    messages: error.history(),
                },
            )
        }
    };
    security::no_store((status, Json(body)).into_response())
}

/// Serialized straight from the failure, without an intermediate JSON tree: the history can be
/// as large as the request body.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChatFailureBody<'a> {
    error: ErrorBody,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unfinished_calls: Option<&'a [UnfinishedCall]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cancel_capability: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<&'a [ChatMessage]>,
}

/// The client gets only a generic error; the reason goes to the log. `BackendError` displays only
/// its message, never the cancel or resume capabilities it may carry. Chat routes are logged by
/// the backend, which knows the chat ID and the kind of failure. A rejection is the caller's
/// mistake, so its reason goes to the caller instead.
fn backend_failure(route: &'static str, error: &BackendError) -> Response {
    let Some(rejection) = error.rejection() else {
        tracing::error!(route, error = %error, "Agent Server backend request failed");
        return ApiError::backend().into_response();
    };
    let message = error.to_string();
    match rejection {
        Rejection::InvalidTool => ApiError::bad_request("invalid_tool", message),
        Rejection::ToolNotFound => ApiError::new(StatusCode::NOT_FOUND, "tool_not_found", message),
        Rejection::InvalidSubagent => ApiError::bad_request("invalid_subagent", message),
        Rejection::SubagentNotFound => {
            ApiError::new(StatusCode::NOT_FOUND, "subagent_not_found", message)
        }
    }
    .into_response()
}

async fn stream_chat(
    State(state): State<AppState>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match decode_chat_json(payload) {
        Ok(request) => match prepare_chat_request(request, true) {
            Ok(request) => request,
            Err(error) => return error.into_response(),
        },
        Err(error) => return error.into_response(),
    };
    match state.backend.stream_chat(request).await {
        Ok(stream) => chat_stream_response("stream_chat", stream),
        Err(_) => ApiError::backend().into_response(),
    }
}

/// The SSE response for a chat stream: `started` with the stream's cancel capability, then the
/// backend's events.
fn chat_stream_response(route: &'static str, backend_stream: BackendChatStream) -> Response {
    if backend_stream.chat_id.trim().is_empty()
        || !valid_capability(&backend_stream.cancel_capability)
    {
        tracing::error!(
            route,
            "Agent Server backend returned an invalid chat stream"
        );
        return ApiError::backend().into_response();
    }
    let chat_id = backend_stream.chat_id.clone();
    let stream = sse_events(
        chat_id,
        backend_stream.cancel_capability,
        backend_stream.events,
    );
    let mut response = Sse::new(stream).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-transform"),
    );
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

async fn resume_chat(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match resume_request(&chat_id, payload) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match state.backend.resume_chat(chat_id, request).await {
        Ok(response) => security::no_store(Json(response).into_response()),
        Err(error) => chat_failure(&error),
    }
}

async fn resume_chat_stream(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match resume_request(&chat_id, payload) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    match state.backend.resume_chat_stream(chat_id, request).await {
        Ok(stream) => chat_stream_response("resume_chat_stream", stream),
        Err(error) => chat_failure(&error),
    }
}

fn resume_request(
    chat_id: &str,
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<ResumeRequest, ApiError> {
    let request = decode_json::<ResumeRequest>(payload)?;
    let one_decision = matches!(
        request.decisions.as_slice(),
        [decision] if !decision.call_id.trim().is_empty()
    );
    if chat_id.trim().is_empty() || !valid_capability(&request.resume_capability) || !one_decision {
        return Err(ApiError::bad_request(
            "invalid_request",
            "the resume request is invalid",
        ));
    }
    Ok(request)
}

async fn cancel_chat(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match decode_json::<CancelRequest>(payload) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if chat_id.trim().is_empty() || !valid_capability(&request.cancel_capability) {
        return ApiError::bad_request("invalid_request", "the cancel request is invalid")
            .into_response();
    }
    match state.backend.cancel_chat(chat_id, request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("cancel_chat", &error),
    }
}

async fn list_skills(State(state): State<AppState>) -> Response {
    match state.backend.list_skills().await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("list_skills", &error),
    }
}

async fn skill_detail(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if !valid_public_name(&name) {
        return ApiError::bad_request("invalid_name", "the skill name is invalid").into_response();
    }
    match state.backend.skill_detail(name).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("skill_detail", &error),
    }
}

async fn reload_skills(State(state): State<AppState>) -> Response {
    match state.backend.reload_skills().await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("reload_skills", &error),
    }
}

async fn list_tools(State(state): State<AppState>) -> Response {
    match state.backend.list_tools().await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("list_tools", &error),
    }
}

async fn upsert_tool(
    State(state): State<AppState>,
    Path(name): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match decode_json::<ToolUpsertRequest>(payload) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if !valid_public_name(&name)
        || RESERVED_TOOL_NAMES.contains(&name.as_str())
        || request.worker_id == 0
        || request.method.trim().is_empty()
        || request.method.len() > 128
        || request.description.len() > 16 * 1024
        // The registry checks these two as well; checking here answers before it is reached.
        || !valid_tool_timeout(request.timeout_secs)
        || !valid_fixed_arguments(&request.fixed_arguments)
    {
        return ApiError::bad_request("invalid_tool", "the tool definition is invalid")
            .into_response();
    }
    match state.backend.upsert_tool(name, request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("upsert_tool", &error),
    }
}

async fn delete_tool(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if !valid_public_name(&name) || RESERVED_TOOL_NAMES.contains(&name.as_str()) {
        return ApiError::bad_request("invalid_tool", "the tool name is invalid").into_response();
    }
    match state.backend.delete_tool(name).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("delete_tool", &error),
    }
}

async fn list_subagents(State(state): State<AppState>) -> Response {
    match state.backend.list_subagents().await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("list_subagents", &error),
    }
}

/// Only the name is checked here: the registry checks the definition, and its reasons are more
/// useful to the administrator than a generic refusal.
async fn upsert_subagent(
    State(state): State<AppState>,
    Path(name): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let request = match decode_json::<SubagentUpsertRequest>(payload) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if !valid_public_name(&name) {
        return invalid_subagent_name();
    }
    match state.backend.upsert_subagent(name, request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("upsert_subagent", &error),
    }
}

async fn delete_subagent(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if !valid_public_name(&name) {
        return invalid_subagent_name();
    }
    match state.backend.delete_subagent(name).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => backend_failure("delete_subagent", &error),
    }
}

fn invalid_subagent_name() -> Response {
    ApiError::bad_request("invalid_subagent", "the subagent name is invalid").into_response()
}

async fn not_found() -> Response {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        "the route does not exist",
    )
    .into_response()
}

fn prepare_chat_request(
    mut request: ChatRequest,
    streaming_route: bool,
) -> Result<ChatRequest, ApiError> {
    if request.llm_worker_id == 0 || request.messages.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "llmWorkerId and at least one message are required",
        ));
    }
    if request
        .stream
        .is_some_and(|stream| stream != streaming_route)
    {
        return Err(ApiError::bad_request(
            "invalid_request",
            "the stream option conflicts with the selected route",
        ));
    }
    validate_image_sources(&request.messages)?;
    if let Some(options) = &request.options
        && (options
            .temperature
            .is_some_and(|v| !(0.0..=2.0).contains(&v))
            || options.top_p.is_some_and(|v| !(0.0..=1.0).contains(&v))
            || options.max_tokens.is_some_and(|v| v == 0))
    {
        return Err(ApiError::bad_request(
            "invalid_request",
            "one or more chat options are outside the supported range",
        ));
    }

    request
        .messages
        .retain(|message| message.role != MessageRole::System);
    if request.messages.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "at least one non-system message is required",
        ));
    }
    validate_chat_messages(&request.messages)?;
    request.stream = None;
    Ok(request)
}

fn decode_json<T: DeserializeOwned>(
    payload: Result<Json<Value>, JsonRejection>,
) -> Result<T, ApiError> {
    let value = decode_json_value(payload)?;
    serde_json::from_value(value).map_err(|_| {
        ApiError::bad_request(
            "invalid_request",
            "the request body does not match the supported schema",
        )
    })
}

fn decode_chat_json(payload: Result<Json<Value>, JsonRejection>) -> Result<ChatRequest, ApiError> {
    let value = decode_json_value(payload)?;
    if value
        .get("options")
        .and_then(Value::as_object)
        .is_some_and(|options| options.contains_key("stop"))
    {
        return Err(ApiError::bad_request(
            "unsupported_option",
            "the stop option is not supported by the current chat backend",
        ));
    }
    serde_json::from_value(value).map_err(|_| {
        ApiError::bad_request(
            "invalid_request",
            "the request body does not match the supported schema",
        )
    })
}

fn decode_json_value(payload: Result<Json<Value>, JsonRejection>) -> Result<Value, ApiError> {
    let value = payload
        .map_err(|_| ApiError::bad_request("invalid_json", "the request body must be valid JSON"))?
        .0;
    if contains_tool_execution_requests(&value) {
        return Err(ApiError::bad_request(
            "tool_execution_requests_not_allowed",
            "tool_execution_requests are execution directives and are not accepted from clients",
        ));
    }
    Ok(value)
}

fn validate_chat_messages(messages: &[ChatMessage]) -> Result<(), ApiError> {
    for (index, message) in messages.iter().enumerate() {
        let combination_allowed = match &message.role {
            MessageRole::User => matches!(
                &message.content,
                ChatContent::Text(_) | ChatContent::Image(_)
            ),
            MessageRole::Assistant => matches!(
                &message.content,
                ChatContent::Text(_) | ChatContent::ToolCalls(_)
            ),
            MessageRole::Tool => {
                matches!(&message.content, ChatContent::ToolResults(_))
            }
            MessageRole::System => false,
        };
        if !combination_allowed {
            return Err(ApiError::bad_request(
                "invalid_message",
                "the message role does not support this content type",
            ));
        }

        if let ChatContent::ToolCalls(calls) = &message.content
            && !valid_tool_call_history(calls, messages.get(index + 1))
        {
            return Err(ApiError::bad_request(
                "invalid_tool_history",
                "assistant tool calls must be followed by matching tool results",
            ));
        }

        if let ChatContent::ToolResults(results) = &message.content {
            let immediately_follows_calls =
                index > 0 && matches!(&messages[index - 1].content, ChatContent::ToolCalls(_));
            if !immediately_follows_calls || results.tool_results.is_empty() {
                return Err(ApiError::bad_request(
                    "invalid_tool_history",
                    "tool results must immediately follow assistant tool calls",
                ));
            }
            if results
                .tool_results
                .iter()
                .filter_map(|result| result.job_id.as_deref())
                .any(|job_id| !valid_job_id(job_id))
            {
                return Err(ApiError::bad_request(
                    "invalid_message",
                    "a tool result's job ID must be 1 to 64 visible characters",
                ));
            }
        }
    }
    Ok(())
}

/// A job ID sent back with the history is only kept, never used, so this bounds its size and
/// keeps it printable rather than requiring jobworkerp's decimal form.
fn valid_job_id(job_id: &str) -> bool {
    (1..=64).contains(&job_id.len()) && job_id.chars().all(|c| c.is_ascii_graphic())
}

fn validate_image_sources(messages: &[ChatMessage]) -> Result<(), ApiError> {
    for message in messages {
        if let ChatContent::Image(ImageContent { image }) = &message.content
            && !valid_image_payload(image)
        {
            return Err(ApiError::bad_request(
                "invalid_image",
                "image content type or source is invalid or exceeds its size limit",
            ));
        }
    }
    Ok(())
}

fn valid_tool_call_history(calls: &ToolCallsContent, next_message: Option<&ChatMessage>) -> bool {
    if calls.tool_calls.is_empty() {
        return false;
    }
    let Some(next_message) = next_message else {
        return false;
    };
    if next_message.role != MessageRole::Tool {
        return false;
    }
    let ChatContent::ToolResults(results) = &next_message.content else {
        return false;
    };
    if results.tool_results.is_empty() {
        return false;
    }

    let call_ids: HashSet<&str> = calls
        .tool_calls
        .iter()
        .map(|call| call.call_id.as_str())
        .collect();
    let result_ids: HashSet<&str> = results
        .tool_results
        .iter()
        .map(|result| result.call_id.as_str())
        .collect();
    call_ids.len() == calls.tool_calls.len()
        && result_ids.len() == results.tool_results.len()
        && calls
            .tool_calls
            .iter()
            .all(|call| !call.call_id.trim().is_empty() && !call.name.trim().is_empty())
        && results
            .tool_results
            .iter()
            .all(|result| !result.call_id.trim().is_empty())
        && call_ids == result_ids
}

fn valid_image_payload(image: &ImagePayload) -> bool {
    let Some((media_type, media_subtype)) = image.content_type.split_once('/') else {
        return false;
    };
    if image.content_type.len() > 128
        || !media_type.eq_ignore_ascii_case("image")
        || media_subtype.is_empty()
        || !media_subtype
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-'))
    {
        return false;
    }

    match &image.source {
        // Fetching a client-selected URL from a Worker is an SSRF and unbounded-download
        // primitive. Reject the source explicitly rather than accepting and silently dropping it.
        ImageSource::Url(_) => false,
        ImageSource::Base64(encoded) => valid_base64_image_source(encoded),
    }
}

fn valid_base64_image_source(encoded: &str) -> bool {
    let bytes = encoded.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BASE64_CHARS || !encoded.is_ascii() {
        return false;
    }
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    if padding > 2 || (padding > 0 && !bytes.len().is_multiple_of(4)) {
        return false;
    }
    let data_len = bytes.len() - padding;
    if padding == 0 && data_len % 4 == 1 {
        return false;
    }
    bytes[..data_len]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'+' | b'/'))
}

fn contains_tool_execution_requests(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object
                .keys()
                .any(|key| key == "tool_execution_requests" || key == "toolExecutionRequests")
                || object.values().any(contains_tool_execution_requests)
        }
        Value::Array(items) => items.iter().any(contains_tool_execution_requests),
        _ => false,
    }
}

fn valid_capability(capability: &str) -> bool {
    !capability.trim().is_empty()
        && capability.len() <= 2048
        && !capability.chars().any(char::is_whitespace)
}

fn sse_events(
    chat_id: String,
    cancel_capability: String,
    events: ChatEventStream,
) -> impl Stream<Item = Result<Event, Infallible>> {
    struct StreamState {
        chat_id: String,
        cancel_capability: String,
        events: ChatEventStream,
        sequence: u64,
        started: bool,
        terminal: bool,
    }

    let state = StreamState {
        chat_id,
        cancel_capability,
        events,
        sequence: 0,
        started: false,
        terminal: false,
    };
    stream::unfold(state, |mut state| async move {
        if state.terminal {
            return None;
        }
        if !state.started {
            state.started = true;
            return Some((
                Ok(sse_event(
                    &state.chat_id,
                    &mut state.sequence,
                    ChatStreamEvent::Started {
                        cancel_capability: state.cancel_capability.clone(),
                    },
                )),
                state,
            ));
        }

        loop {
            match state.events.next().await {
                Some(Ok(ChatStreamEvent::Started { .. })) => continue,
                Some(Ok(event)) => {
                    state.terminal = event.is_terminal();
                    let frame = sse_event(&state.chat_id, &mut state.sequence, event);
                    return Some((Ok(frame), state));
                }
                Some(Err(_)) | None => {
                    tracing::error!(
                        chat_id = %state.chat_id,
                        "Agent Server chat stream ended before a terminal event"
                    );
                    state.terminal = true;
                    let event = ChatStreamEvent::failure(
                        "stream_failed",
                        "the chat stream ended before a terminal event",
                    );
                    let frame = sse_event(&state.chat_id, &mut state.sequence, event);
                    return Some((Ok(frame), state));
                }
            }
        }
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SseEnvelope<'a> {
    chat_id: &'a str,
    sequence: u64,
    event: ChatStreamEvent,
}

fn sse_event(chat_id: &str, sequence: &mut u64, event: ChatStreamEvent) -> Event {
    *sequence += 1;
    let event_name = event.event_name();
    let data = serde_json::to_string(&SseEnvelope {
        chat_id,
        sequence: *sequence,
        event,
    })
    .unwrap_or_else(|_| "{}".to_owned());
    Event::default()
        .event(event_name)
        .id(sequence.to_string())
        .data(data)
}
