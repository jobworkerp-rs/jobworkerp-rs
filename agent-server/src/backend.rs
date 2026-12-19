//! Production adapter between the HTTP contract and the model-independent orchestrator.

use crate::chat::{
    CapabilityIssuer, ChatError, ChatFailure, ChatMessage as DomainMessage, ChatOrchestrator,
    ChatProgress, ChatRequest as DomainRequest, ChatResponse as DomainResponse,
    ChatStatus as DomainStatus, ModelOptions, OsCapabilityIssuer, ProgressCallback,
    ResumeRequest as DomainResumeRequest, Role, ToolCall as DomainToolCall,
    ToolResult as DomainToolResult,
};
use crate::http::{
    self, ApprovalDecision, BackendChatStream, BackendError, CancelRequest, CancelResponse,
    ChatContent, ChatEventStream, ChatLimit, ChatMessage, ChatOptions, ChatRequest, ChatResponse,
    ChatStatus, ChatStreamEvent, HttpBackend, MessageRole, PendingCall, Rejection, ResumeRequest,
    SkillDetail, SkillDiagnostic, SkillDiagnosticScope, SkillListResponse, SkillReloadResponse,
    SkillSummary, SubagentDeleteResponse, SubagentListResponse, SubagentRecord,
    SubagentUpsertRequest, ToolDeleteResponse, ToolListResponse, ToolRecord, ToolResult,
    ToolUpsertRequest, UnfinishedCall,
};
use crate::skills::SkillCatalog;
use crate::subagent_registry::{SubagentDefinition, SubagentRegistry, SubagentRegistryError};
use crate::tool_registry::{ToolRegistration, ToolRegistry, ToolRegistryError};
use async_trait::async_trait;
use futures_util::stream;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;
use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

const DEFAULT_APPROVAL_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(1);
const MIN_SESSION_SWEEP_INTERVAL: Duration = Duration::from_millis(10);

#[derive(Clone, Default)]
struct StreamedTextTurn {
    delivered_prefix: String,
    stopped: bool,
}

/// Builds chat orchestrators. Implementations must not invoke the model while constructing them;
/// model selection is provided to each domain request and persisted with pending approvals.
#[async_trait]
pub trait ChatOrchestratorFactory: Send + Sync + 'static {
    async fn create(
        &self,
        llm_worker_id: i64,
        options: Option<ChatOptions>,
    ) -> Result<Arc<ChatOrchestrator>, String>;

    /// Create an unbound orchestrator for restoring a pending approval after process restart.
    /// Model selection must come only from the orchestrator's stored continuation, never from the
    /// resume request.
    async fn create_for_resume(&self) -> Result<Arc<ChatOrchestrator>, String>;
}

#[derive(Clone)]
struct ChatSession {
    orchestrator: Arc<ChatOrchestrator>,
    cancel_capability: String,
    awaiting_cleanup: Arc<AtomicBool>,
    active_uses: Arc<AtomicUsize>,
    orphaned: Arc<AtomicBool>,
    cleanup_started: Arc<AtomicBool>,
    approval_expires_at: Option<Instant>,
}

impl ChatSession {
    fn acquire_use(&self) -> ActiveSessionUse {
        self.active_uses.fetch_add(1, Ordering::AcqRel);
        ActiveSessionUse(self.active_uses.clone())
    }
}

struct ActiveSessionUse(Arc<AtomicUsize>);

impl Drop for ActiveSessionUse {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct SessionExecutionGuard {
    sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
    chat_id: String,
    session: ChatSession,
    active_use: Option<ActiveSessionUse>,
    armed: bool,
}

impl SessionExecutionGuard {
    fn new(
        sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
        chat_id: String,
        session: ChatSession,
        active_use: ActiveSessionUse,
    ) -> Self {
        Self {
            sessions,
            chat_id,
            session,
            active_use: Some(active_use),
            armed: true,
        }
    }

    /// Takes a use of the session for one execution of the chat.
    fn acquire(
        sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
        chat_id: &str,
        session: &ChatSession,
    ) -> Self {
        Self::new(
            sessions,
            chat_id.to_owned(),
            session.clone(),
            session.acquire_use(),
        )
    }

    fn disarm(&mut self) {
        self.armed = false;
        // Releasing the lease under the session lock makes re-entry observe the fully processed
        // result (including a refreshed approval deadline or a retained owned job).
        let _sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.active_use.take();
    }

    fn start_orphan_cleanup_if_idle(&self) {
        if self.session.active_uses.load(Ordering::Acquire) != 0
            || !self.session.orphaned.load(Ordering::Acquire)
            || self
                .session
                .cleanup_started
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return;
        }

        self.session.awaiting_cleanup.store(true, Ordering::Release);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.session.cleanup_started.store(false, Ordering::Release);
            return;
        };
        let sessions = self.sessions.clone();
        let chat_id = self.chat_id.clone();
        let session = self.session.clone();
        runtime.spawn(async move {
            let mut retry_delay = Duration::from_millis(100);
            loop {
                if !AgentBackend::session_is_stored(&sessions, &chat_id, &session) {
                    return;
                }
                match session
                    .orchestrator
                    .cancel_all_jobs(&chat_id, &session.cancel_capability)
                    .await
                {
                    Ok(true) => {
                        AgentBackend::remove_session_if_same(&sessions, &chat_id, &session);
                        return;
                    }
                    Ok(false) if !session.orchestrator.has_pending_jobs(&chat_id) => {
                        AgentBackend::remove_session_if_same(&sessions, &chat_id, &session);
                        return;
                    }
                    Ok(false) | Err(_) => {
                        tokio::time::sleep(retry_delay).await;
                        retry_delay = retry_delay.saturating_mul(2).min(Duration::from_secs(30));
                    }
                }
            }
        });
    }
}

impl Drop for SessionExecutionGuard {
    fn drop(&mut self) {
        if self.active_use.is_none() {
            return;
        }
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.armed {
            let stored = sessions.get(&self.chat_id).is_some_and(|stored| {
                Arc::ptr_eq(&stored.orchestrator, &self.session.orchestrator)
            });
            if stored {
                if self.session.orchestrator.has_owned_jobs(&self.chat_id) {
                    // No successor can acquire this session until cleanup completes.
                    self.session.orphaned.store(true, Ordering::Release);
                } else {
                    sessions.remove(&self.chat_id);
                }
            }
        }
        self.active_use.take();
        drop(sessions);
        self.start_orphan_cleanup_if_idle();
    }
}

/// Concrete HTTP backend for the independent Agent Server.
///
/// Model selection is carried by each request and persisted in the orchestrator's continuation,
/// allowing pending approvals to be restored by an unbound orchestrator after process restart.
pub struct AgentBackend {
    factory: Arc<dyn ChatOrchestratorFactory>,
    skills: Arc<SkillCatalog>,
    tools: Arc<ToolRegistry>,
    /// Without it the subagent routes answer that they are unavailable.
    subagents: Option<Arc<SubagentRegistry>>,
    capability_issuer: Arc<dyn CapabilityIssuer>,
    approval_ttl: Duration,
    sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
    sweeper_started: AtomicBool,
}

impl AgentBackend {
    pub fn new(
        factory: Arc<dyn ChatOrchestratorFactory>,
        skills: Arc<SkillCatalog>,
        tools: Arc<ToolRegistry>,
    ) -> Self {
        Self::with_approval_ttl(factory, skills, tools, DEFAULT_APPROVAL_TTL)
    }

    pub fn with_capability_issuer(
        factory: Arc<dyn ChatOrchestratorFactory>,
        skills: Arc<SkillCatalog>,
        tools: Arc<ToolRegistry>,
        capability_issuer: Arc<dyn CapabilityIssuer>,
    ) -> Self {
        Self::with_capability_issuer_and_approval_ttl(
            factory,
            skills,
            tools,
            capability_issuer,
            DEFAULT_APPROVAL_TTL,
        )
    }

    /// Construct a backend whose in-memory approval-session lifetime matches its approval store.
    pub fn with_approval_ttl(
        factory: Arc<dyn ChatOrchestratorFactory>,
        skills: Arc<SkillCatalog>,
        tools: Arc<ToolRegistry>,
        approval_ttl: Duration,
    ) -> Self {
        Self::with_capability_issuer_and_approval_ttl(
            factory,
            skills,
            tools,
            Arc::new(OsCapabilityIssuer),
            approval_ttl,
        )
    }

    /// Construct a backend with explicit capability generation and approval-session lifetimes.
    pub fn with_capability_issuer_and_approval_ttl(
        factory: Arc<dyn ChatOrchestratorFactory>,
        skills: Arc<SkillCatalog>,
        tools: Arc<ToolRegistry>,
        capability_issuer: Arc<dyn CapabilityIssuer>,
        approval_ttl: Duration,
    ) -> Self {
        Self {
            factory,
            skills,
            tools,
            subagents: None,
            capability_issuer,
            approval_ttl,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            sweeper_started: AtomicBool::new(false),
        }
    }

    /// Serves the subagent admin routes from this registry.
    pub fn with_subagents(mut self, subagents: Arc<SubagentRegistry>) -> Self {
        self.subagents = Some(subagents);
        self
    }

    fn subagent_registry(&self) -> Result<&SubagentRegistry, BackendError> {
        self.subagents
            .as_deref()
            .ok_or_else(BackendError::unavailable)
    }

    fn ensure_session_sweeper(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Constructors and test adapters can be used without a Tokio runtime. The first
            // asynchronous chat request will start the sweeper once a runtime is available.
            return;
        };
        if self
            .sweeper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        // The detached task owns only a weak reference. It periodically upgrades that reference
        // for one sweep, then drops it before waiting again, so it cannot extend backend lifetime.
        let sessions = Arc::downgrade(&self.sessions);
        let sweep_interval = self
            .approval_ttl
            .min(MAX_SESSION_SWEEP_INTERVAL)
            .max(MIN_SESSION_SWEEP_INTERVAL);
        runtime.spawn(async move {
            let mut interval = tokio::time::interval(sweep_interval);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                let Some(sessions) = sessions.upgrade() else {
                    break;
                };
                Self::sweep_expired_sessions(&sessions, Instant::now());
                drop(sessions);
            }
        });
    }

    async fn create_session(
        &self,
        request: &ChatRequest,
        streaming: bool,
    ) -> Result<(String, ChatSession, i64, ModelOptions, Vec<DomainMessage>), BackendError> {
        self.ensure_session_sweeper();
        let (llm_worker_id, options, history) = request_to_domain(request, streaming)?;
        let chat_id = self.issue_capability()?;
        let orchestrator = self
            .factory
            .create(llm_worker_id, request.options.clone())
            .await
            .map_err(BackendError::new)?;
        let cancel_capability = orchestrator
            .prepare_chat_execution(&chat_id)
            .map_err(|error| BackendError::new(error.to_string()))?;
        let session = ChatSession {
            orchestrator,
            cancel_capability,
            awaiting_cleanup: Arc::new(AtomicBool::new(false)),
            active_uses: Arc::new(AtomicUsize::new(0)),
            orphaned: Arc::new(AtomicBool::new(false)),
            cleanup_started: Arc::new(AtomicBool::new(false)),
            approval_expires_at: None,
        };
        if chat_id == session.cancel_capability {
            return Err(BackendError::new(
                "the issuer returned the same chat identifier and cancel capability",
            ));
        }
        let mut sessions = self.lock_sessions();
        if sessions.contains_key(&chat_id) {
            return Err(BackendError::new(
                "the capability issuer produced a duplicate chat identifier",
            ));
        }
        sessions.insert(chat_id.clone(), session.clone());
        Ok((chat_id, session, llm_worker_id, options, history))
    }

    fn issue_capability(&self) -> Result<String, BackendError> {
        let capability = self.capability_issuer.issue().map_err(BackendError::new)?;
        if capability.is_empty()
            || capability.len() > 128
            || !capability
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(BackendError::new(
                "the capability issuer returned an invalid value",
            ));
        }
        Ok(capability)
    }

    async fn create_resume_session(&self, chat_id: &str) -> Result<ChatSession, BackendError> {
        let orchestrator = self
            .factory
            .create_for_resume()
            .await
            .map_err(BackendError::new)?;
        let cancel_capability = orchestrator
            .prepare_chat_execution(chat_id)
            .map_err(|error| BackendError::new(error.to_string()))?;
        if chat_id == cancel_capability {
            return Err(BackendError::new(
                "the issuer returned the same chat identifier and cancel capability",
            ));
        }
        Ok(ChatSession {
            orchestrator,
            cancel_capability,
            awaiting_cleanup: Arc::new(AtomicBool::new(false)),
            active_uses: Arc::new(AtomicUsize::new(0)),
            orphaned: Arc::new(AtomicBool::new(false)),
            cleanup_started: Arc::new(AtomicBool::new(false)),
            approval_expires_at: None,
        })
    }

    fn session_for_resume(
        &self,
        chat_id: &str,
    ) -> Result<Option<(ChatSession, ActiveSessionUse)>, BackendError> {
        let mut sessions = self.lock_sessions();
        let expired_and_idle = sessions.get(chat_id).is_some_and(|session| {
            session
                .approval_expires_at
                .is_some_and(|expires_at| expires_at <= Instant::now())
                && session.active_uses.load(Ordering::Acquire) == 0
                && !session.orchestrator.has_pending_jobs(chat_id)
        });
        if expired_and_idle {
            sessions.remove(chat_id);
        }
        let Some(session) = sessions.get(chat_id).cloned() else {
            return Ok(None);
        };
        if session.active_uses.load(Ordering::Acquire) != 0
            || session.orphaned.load(Ordering::Acquire)
        {
            return Err(BackendError::new(
                "a chat execution or cleanup is already active",
            ));
        }
        let active_use = session.acquire_use();
        Ok(Some((session, active_use)))
    }

    fn remember_session_for_resume(
        &self,
        chat_id: &str,
        session: ChatSession,
    ) -> Result<(ChatSession, ActiveSessionUse), BackendError> {
        let mut sessions = self.lock_sessions();
        if sessions.get(chat_id).is_some_and(|stored| {
            stored.active_uses.load(Ordering::Acquire) != 0
                || stored.orphaned.load(Ordering::Acquire)
        }) {
            return Err(BackendError::new(
                "a chat execution or cleanup is already active",
            ));
        }
        let session = sessions
            .entry(chat_id.to_owned())
            .or_insert(session)
            .clone();
        let active_use = session.acquire_use();
        Ok((session, active_use))
    }

    /// Checks a resume request and takes the chat's session for it, restoring the session when
    /// this process does not hold it. The approval itself is claimed later, by the orchestrator.
    async fn prepare_resume(
        &self,
        operation: &'static str,
        chat_id: String,
        request: ResumeRequest,
    ) -> Result<PreparedResume, BackendError> {
        let decision = match <[_; 1]>::try_from(request.decisions) {
            Ok([decision])
                if !chat_id.trim().is_empty()
                    && !request.resume_capability.trim().is_empty()
                    && !decision.call_id.trim().is_empty() =>
            {
                decision
            }
            _ => {
                let error = BackendError::new("the resume request is invalid");
                log_chat_refusal(operation, &chat_id, &error);
                return Err(error);
            }
        };
        self.ensure_session_sweeper();
        let (session, active_use, restored) = match self
            .session_for_resume(&chat_id)
            .inspect_err(|error| log_chat_refusal(operation, &chat_id, error))?
        {
            Some((session, active_use)) => (session, active_use, false),
            None => {
                let restored_session = self
                    .create_resume_session(&chat_id)
                    .await
                    .inspect_err(|error| log_backend_failure(operation, error))?;
                let (session, active_use) = self
                    .remember_session_for_resume(&chat_id, restored_session)
                    .inspect_err(|error| log_chat_refusal(operation, &chat_id, error))?;
                (session, active_use, true)
            }
        };
        let guard = SessionExecutionGuard::new(
            self.sessions.clone(),
            chat_id.clone(),
            session.clone(),
            active_use,
        );
        Ok(PreparedResume {
            request: DomainResumeRequest {
                chat_id: chat_id.clone(),
                call_id: decision.call_id,
                capability: request.resume_capability,
                approve: decision.decision == ApprovalDecision::Approve,
            },
            chat_id,
            session,
            restored,
            guard,
            sessions: self.sessions.clone(),
            approval_ttl: self.approval_ttl,
        })
    }

    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<String, ChatSession>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn remove_session(sessions: &Mutex<HashMap<String, ChatSession>>, chat_id: &str) {
        sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(chat_id);
    }

    fn session_is_stored(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
    ) -> bool {
        sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(chat_id)
            .is_some_and(|stored| Arc::ptr_eq(&stored.orchestrator, &session.orchestrator))
    }

    fn remove_session_if_same(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
    ) {
        let mut sessions = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions
            .get(chat_id)
            .is_some_and(|stored| Arc::ptr_eq(&stored.orchestrator, &session.orchestrator))
        {
            sessions.remove(chat_id);
        }
    }

    fn mark_approval_expiry(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
        approval_ttl: Duration,
    ) {
        let expires_at = Instant::now() + approval_ttl;
        let mut sessions = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(stored) = sessions.get_mut(chat_id)
            && Arc::ptr_eq(&stored.orchestrator, &session.orchestrator)
        {
            // A newly issued approval owns a fresh store deadline, so its in-memory session gets
            // a matching fresh deadline as well.
            stored.approval_expires_at = Some(expires_at);
        }
    }

    /// The HTTP form of a chat's response, after which the session is updated for it. A response
    /// that cannot be converted is returned as the error and leaves the session to the caller.
    fn map_successful_response(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
        approval_ttl: Duration,
        response: DomainResponse,
    ) -> Result<ChatResponse, BackendError> {
        let status = response.status;
        let mapped = domain_response_to_http(response, chat_id, &session.cancel_capability)?;
        Self::update_session_after_successful_response(
            sessions,
            chat_id,
            session,
            status,
            approval_ttl,
        );
        Ok(mapped)
    }

    fn update_session_after_successful_response(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
        status: DomainStatus,
        approval_ttl: Duration,
    ) {
        match status {
            DomainStatus::Completed => Self::finish_session(sessions, chat_id, session),
            DomainStatus::ApprovalRequired => {
                Self::mark_approval_expiry(sessions, chat_id, session, approval_ttl);
            }
        }
    }

    fn sweep_expired_sessions(sessions: &Mutex<HashMap<String, ChatSession>>, now: Instant) {
        let mut sessions = sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.retain(|chat_id, session| {
            let expired = session
                .approval_expires_at
                .is_some_and(|expires_at| expires_at <= now);
            let in_use = session.active_uses.load(Ordering::Acquire) != 0;
            !expired || in_use || session.orchestrator.has_pending_jobs(chat_id)
        });
    }

    fn finish_session(
        sessions: &Mutex<HashMap<String, ChatSession>>,
        chat_id: &str,
        session: &ChatSession,
    ) {
        // A result wait can be uncertain even when the chat completes. Retain the executor,
        // job ID, and capability until the caller can retry Delete; do not strand a live job.
        // Set the marker before checking the tracker: a concurrent successful Delete must see
        // it and remove the session, even if it races with this error-handling path.
        session.awaiting_cleanup.store(true, Ordering::Release);
        if !session.orchestrator.has_pending_jobs(chat_id) {
            Self::remove_session(sessions, chat_id);
        }
    }
}

#[async_trait]
impl HttpBackend for AgentBackend {
    async fn start_chat(&self, request: ChatRequest) -> Result<ChatResponse, BackendError> {
        let (chat_id, session, llm_worker_id, options, history) = self
            .create_session(&request, false)
            .await
            .inspect_err(|error| log_backend_failure("start_chat", error))?;
        let mut execution_guard =
            SessionExecutionGuard::acquire(self.sessions.clone(), &chat_id, &session);
        let result = session
            .orchestrator
            .chat(DomainRequest {
                chat_id: chat_id.clone(),
                llm_worker_id,
                options,
                history,
            })
            .await;
        if let Err(failure) = &result {
            log_chat_failure("start_chat", &chat_id, &failure.error);
        }
        let output = match result {
            Ok(response) => Self::map_successful_response(
                &self.sessions,
                &chat_id,
                &session,
                self.approval_ttl,
                response,
            )
            .map_err(|error| {
                log_backend_failure("start_chat", &error);
                let recoverable = session.orchestrator.has_pending_jobs(&chat_id);
                Self::finish_session(&self.sessions, &chat_id, &session);
                if recoverable {
                    BackendError::with_chat_cancel(
                        error.to_string(),
                        chat_id.clone(),
                        session.cancel_capability.clone(),
                    )
                } else {
                    error
                }
            }),
            Err(error) => {
                let recoverable = session.orchestrator.has_pending_jobs(&chat_id);
                Self::finish_session(&self.sessions, &chat_id, &session);
                let failure = if recoverable {
                    BackendError::with_chat_cancel(
                        error.to_string(),
                        chat_id.clone(),
                        session.cancel_capability.clone(),
                    )
                } else {
                    BackendError::new(error.to_string())
                };
                Err(with_stop_context(failure, error, &chat_id))
            }
        };
        execution_guard.disarm();
        output
    }

    async fn stream_chat(&self, request: ChatRequest) -> Result<BackendChatStream, BackendError> {
        let (chat_id, session, llm_worker_id, options, history) = self
            .create_session(&request, true)
            .await
            .inspect_err(|error| log_backend_failure("stream_chat", error))?;
        let input_message_count = history.len();
        let (progress, events) = StreamProgress::new();
        let execution = StreamExecution {
            guard: SessionExecutionGuard::acquire(self.sessions.clone(), &chat_id, &session),
            orchestrator: session.orchestrator.clone(),
            sessions: self.sessions.clone(),
            chat_id: chat_id.clone(),
            session: session.clone(),
            approval_ttl: self.approval_ttl,
            llm_worker_id,
            options,
            history,
            input_message_count,
            progress,
        };

        // Keep orchestration independent of the response body's lifetime: closing an SSE
        // connection is not a cancellation request.
        tokio::spawn(run_stream_execution(execution));
        Ok(BackendChatStream::new(
            chat_id,
            session.cancel_capability,
            events,
        ))
    }

    async fn resume_chat(
        &self,
        chat_id: String,
        request: ResumeRequest,
    ) -> Result<ChatResponse, BackendError> {
        let prepared = self.prepare_resume("resume_chat", chat_id, request).await?;
        let result = prepared.resume().await;
        prepared.complete("resume_chat", result)
    }

    async fn resume_chat_stream(
        &self,
        chat_id: String,
        request: ResumeRequest,
    ) -> Result<BackendChatStream, BackendError> {
        const OPERATION: &str = "resume_chat_stream";
        let prepared = self.prepare_resume(OPERATION, chat_id, request).await?;
        let (progress, events, accepted) = StreamProgress::for_resume();
        let chat_id = prepared.chat_id.clone();
        let cancel_capability = prepared.session.cancel_capability.clone();
        // As for a new stream, the resumed chat runs on even if the client goes away.
        tokio::spawn(run_resume_stream(prepared, progress));
        match accepted.await {
            Ok(Ok(())) => Ok(BackendChatStream::new(chat_id, cancel_capability, events)),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(BackendError::new(
                "the resumed chat stopped before its approval was accepted",
            )),
        }
    }

    async fn cancel_chat(
        &self,
        chat_id: String,
        request: CancelRequest,
    ) -> Result<CancelResponse, BackendError> {
        // Clone the session before awaiting so cancellation cannot hold the registry lock while
        // worker RPCs run or prevent concurrent session cleanup.
        let session = { self.lock_sessions().get(&chat_id).cloned() };
        let cancelled = if let Some(session) = session {
            let cancelled = session
                .orchestrator
                .cancel_all_jobs(&chat_id, &request.cancel_capability)
                .await
                .map_err(|error| BackendError::new(error.to_string()))?;
            if cancelled
                && session.awaiting_cleanup.load(Ordering::Acquire)
                && !session.orchestrator.has_pending_jobs(&chat_id)
            {
                Self::remove_session(&self.sessions, &chat_id);
            }
            cancelled
        } else {
            false
        };
        Ok(CancelResponse { chat_id, cancelled })
    }

    async fn list_skills(&self) -> Result<SkillListResponse, BackendError> {
        Ok(SkillListResponse {
            skills: self
                .skills
                .snapshot()
                .list()
                .into_iter()
                .map(|skill| SkillSummary {
                    name: skill.name,
                    description: skill.description,
                })
                .collect(),
        })
    }

    async fn skill_detail(&self, name: String) -> Result<SkillDetail, BackendError> {
        let snapshot = self.skills.snapshot();
        let activation = snapshot
            .activate(&name)
            .map_err(|error| BackendError::new(error.to_string()))?;
        let summary = snapshot
            .list()
            .into_iter()
            .find(|skill| skill.name == activation.name)
            .ok_or_else(|| BackendError::new("the skill disappeared from its snapshot"))?;
        Ok(SkillDetail {
            name: activation.name,
            description: summary.description,
            body: activation.content,
        })
    }

    async fn reload_skills(&self) -> Result<SkillReloadResponse, BackendError> {
        let report = self.skills.reload();
        Ok(SkillReloadResponse {
            loaded_count: report.skill_count,
            diagnostics: report
                .diagnostics
                .into_iter()
                .map(|diagnostic| SkillDiagnostic {
                    scope: if diagnostic.skill_name.is_some() {
                        SkillDiagnosticScope::Skill
                    } else {
                        SkillDiagnosticScope::Root
                    },
                    // Do not expose administrator-configured filesystem paths in the HTTP API.
                    name: diagnostic
                        .skill_name
                        .unwrap_or_else(|| "configured-root".to_owned()),
                    reason: diagnostic.message,
                })
                .collect(),
        })
    }

    async fn list_tools(&self) -> Result<ToolListResponse, BackendError> {
        let snapshot = self
            .tools
            .snapshot_for_request()
            .await
            .map_err(|error| BackendError::new(error.to_string()))?;
        let tools = snapshot
            .tools()
            .iter()
            .map(|(name, tool)| {
                registration_to_record(name, tool.registration(), tool.input_schema().clone())
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ToolListResponse { tools })
    }

    async fn upsert_tool(
        &self,
        name: String,
        request: ToolUpsertRequest,
    ) -> Result<ToolRecord, BackendError> {
        let worker_id = request_worker_id(request.worker_id, Rejection::InvalidTool)?;
        let registration = ToolRegistration {
            name: name.clone(),
            description: request.description,
            worker_id,
            using: request.method,
            requires_approval: request.requires_approval,
            timeout_secs: request.timeout_secs,
            fixed_arguments: request.fixed_arguments,
        };
        let exists = self
            .tools
            .list()
            .map_err(|error| BackendError::new(error.to_string()))?
            .iter()
            .any(|current| current.name == name);
        if exists {
            self.tools.update(registration).await
        } else {
            self.tools.register(registration).await
        }
        .map_err(|error| {
            if error.is_invalid_registration() {
                BackendError::rejected(Rejection::InvalidTool, error.to_string())
            } else {
                BackendError::new(error.to_string())
            }
        })?;
        let snapshot = self
            .tools
            .snapshot_for_request()
            .await
            .map_err(|error| BackendError::new(error.to_string()))?;
        let tool = snapshot
            .get(&name)
            .ok_or_else(|| BackendError::new("the registered tool is unavailable"))?;
        registration_to_record(&name, tool.registration(), tool.input_schema().clone())
    }

    async fn delete_tool(&self, name: String) -> Result<ToolDeleteResponse, BackendError> {
        self.tools.remove(&name).map_err(|error| match error {
            ToolRegistryError::ToolNotFound { .. } => {
                BackendError::rejected(Rejection::ToolNotFound, error.to_string())
            }
            _ => BackendError::new(error.to_string()),
        })?;
        Ok(ToolDeleteResponse {
            name,
            deleted: true,
        })
    }

    async fn list_subagents(&self) -> Result<SubagentListResponse, BackendError> {
        let subagents = self
            .subagent_registry()?
            .list()
            .map_err(|error| BackendError::new(error.to_string()))?
            .into_iter()
            .map(definition_to_record)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(SubagentListResponse { subagents })
    }

    async fn upsert_subagent(
        &self,
        name: String,
        request: SubagentUpsertRequest,
    ) -> Result<SubagentRecord, BackendError> {
        let definition = SubagentDefinition {
            name,
            description: request.description,
            llm_worker_id: request_worker_id(request.llm_worker_id, Rejection::InvalidSubagent)?,
            tools: request.tools,
            instruction: request.instruction,
            max_turns: request.max_turns,
            timeout_secs: request.timeout_secs,
        };
        self.subagent_registry()?
            .upsert(definition.clone())
            .await
            .map_err(|error| {
                if error.is_invalid_definition() {
                    BackendError::rejected(Rejection::InvalidSubagent, error.to_string())
                } else {
                    BackendError::new(error.to_string())
                }
            })?;
        definition_to_record(definition)
    }

    async fn delete_subagent(&self, name: String) -> Result<SubagentDeleteResponse, BackendError> {
        self.subagent_registry()?
            .remove(&name)
            .map_err(|error| match error {
                SubagentRegistryError::SubagentNotFound { .. } => {
                    BackendError::rejected(Rejection::SubagentNotFound, error.to_string())
                }
                _ => BackendError::new(error.to_string()),
            })?;
        Ok(SubagentDeleteResponse {
            name,
            deleted: true,
        })
    }
}

/// A Worker ID from a request, which JSON carries unsigned and jobworkerp stores signed.
fn request_worker_id(worker_id: u64, rejection: Rejection) -> Result<i64, BackendError> {
    i64::try_from(worker_id).map_err(|_| {
        BackendError::rejected(rejection, "the Worker ID is outside the supported range")
    })
}

/// A registered Worker ID for a response. A registry keeps only positive IDs.
fn record_worker_id(worker_id: i64) -> Result<u64, BackendError> {
    u64::try_from(worker_id).map_err(|_| BackendError::new("the registered Worker ID is invalid"))
}

fn definition_to_record(definition: SubagentDefinition) -> Result<SubagentRecord, BackendError> {
    Ok(SubagentRecord {
        llm_worker_id: record_worker_id(definition.llm_worker_id)?,
        name: definition.name,
        description: definition.description,
        tools: definition.tools,
        instruction: definition.instruction,
        max_turns: definition.max_turns,
        timeout_secs: definition.timeout_secs,
    })
}

/// Adds what the client learns about a chat that stopped: the limit it reached, if any, and the
/// history up to where it stopped. A history HTTP cannot show is left out (and logged): the error
/// itself still reaches the client.
fn with_stop_context(failure: BackendError, error: ChatFailure, chat_id: &str) -> BackendError {
    let failure = match chat_limit(&error.error) {
        Some(limit) => failure.with_chat_limit(chat_id.to_owned(), limit),
        None => failure,
    };
    match error.history.as_deref().map(domain_history_to_http) {
        Some(Ok(history)) => failure.with_history(history),
        Some(Err(conversion)) => {
            log_backend_failure("with_stop_context", &conversion);
            failure
        }
        None => failure,
    }
}

/// The limit a chat stopped at, with the tool jobs it left running at the time limit.
fn chat_limit(error: &ChatError) -> Option<ChatLimit> {
    match error {
        ChatError::TimeLimitExceeded { unfinished_calls } => Some(ChatLimit::Time {
            unfinished_calls: unfinished_calls
                .iter()
                .map(|call| UnfinishedCall {
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    job_id: call.job_id.clone(),
                })
                .collect(),
        }),
        ChatError::TurnLimitExceeded => Some(ChatLimit::Turns),
        _ => None,
    }
}

// HTTP clients only get a generic error, so the backend keeps the reason in the log. Only
// failures on the server side are errors; the rest are expected in normal use.
fn log_chat_failure(operation: &'static str, chat_id: &str, error: &ChatError) {
    match error {
        ChatError::InvalidChatId
        | ChatError::InvalidModelSelection
        | ChatError::InvalidModelOptions
        | ChatError::InvalidCallId
        | ChatError::UnsafeHistory
        | ChatError::EmptyHistory
        | ChatError::ChatAlreadyActive
        | ChatError::Cancelled
        | ChatError::ApprovalNotFound => log_chat_refusal(operation, chat_id, error),
        ChatError::TurnLimitExceeded
        | ChatError::TimeLimitExceeded { .. }
        | ChatError::OutputLimitExceeded
        | ChatError::StaleApproval => {
            tracing::warn!(operation, chat_id, error = %error, "Agent Server chat stopped at a limit");
        }
        _ => tracing::error!(operation, chat_id, error = %error, "Agent Server chat failed"),
    }
}

fn log_chat_refusal(operation: &'static str, chat_id: &str, error: &dyn std::fmt::Display) {
    tracing::info!(
        operation,
        chat_id,
        error = %error,
        "Agent Server chat was refused or cancelled"
    );
}

/// For failures outside the chat loop: preparing the session or converting its result.
fn log_backend_failure(operation: &'static str, error: &dyn std::fmt::Display) {
    tracing::error!(operation, error = %error, "Agent Server chat request failed");
}

/// A resume that holds its chat's session until the resumed execution has been handled.
struct PreparedResume {
    chat_id: String,
    session: ChatSession,
    restored: bool,
    guard: SessionExecutionGuard,
    request: DomainResumeRequest,
    sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
    approval_ttl: Duration,
}

impl PreparedResume {
    async fn resume(&self) -> Result<DomainResponse, ChatFailure> {
        self.session.orchestrator.resume(self.request.clone()).await
    }

    async fn resume_with_progress(
        &self,
        progress: ProgressCallback,
    ) -> Result<DomainResponse, ChatFailure> {
        self.session
            .orchestrator
            .resume_with_progress(self.request.clone(), progress)
            .await
    }

    fn complete(
        self,
        operation: &'static str,
        result: Result<DomainResponse, ChatFailure>,
    ) -> Result<ChatResponse, BackendError> {
        let output = match result {
            Ok(response) => self.map_response(response).inspect_err(|error| {
                log_backend_failure(operation, error);
                self.finish_session();
            }),
            Err(error) => Err(self.fail(operation, error)),
        };
        self.release();
        output
    }

    /// Converts the resumed chat's response for HTTP, then finishes the session or keeps it for
    /// the next approval, as the response's status says.
    fn map_response(&self, response: DomainResponse) -> Result<ChatResponse, BackendError> {
        AgentBackend::map_successful_response(
            &self.sessions,
            &self.chat_id,
            &self.session,
            self.approval_ttl,
            response,
        )
    }

    /// The error for a failed resume. A session still owning a job is finished but kept for its
    /// cancellation, and a restored one hands out its capability, which the caller has not seen.
    fn fail(&self, operation: &'static str, error: ChatFailure) -> BackendError {
        let (chat_id, session) = (self.chat_id.as_str(), &self.session);
        log_chat_failure(operation, chat_id, &error.error);
        let owns_jobs = session.orchestrator.has_pending_jobs(chat_id);
        if owns_jobs {
            self.finish_session();
        } else if self.restored {
            // A restored session is registered before awaiting resume so it can be cancelled
            // safely if the request future is dropped. A resume with no live job has nothing to
            // retain in that cache.
            AgentBackend::remove_session_if_same(&self.sessions, chat_id, session);
        }
        let failure = if owns_jobs && self.restored {
            BackendError::with_cancel_capability(
                error.to_string(),
                session.cancel_capability.clone(),
            )
        } else {
            BackendError::new(error.to_string())
        };
        with_stop_context(failure, error, chat_id)
    }

    fn finish_session(&self) {
        AgentBackend::finish_session(&self.sessions, &self.chat_id, &self.session);
    }

    /// Ends the resume's hold on the session, so that the chat can be resumed again.
    fn release(mut self) {
        self.guard.disarm();
    }
}

/// How many events may wait unread before text deltas are dropped.
const TEXT_DELTA_QUEUE_LIMIT: usize = 16;

/// The events of one SSE response. Tool events and the final events are always queued: a client
/// recovering after Agent Server stops relies on them, and the chat's turn and output limits
/// bound their number and size. Text deltas are dropped once the client falls behind; the final
/// events send the text they missed.
#[derive(Clone)]
struct EventQueue {
    sender: mpsc::UnboundedSender<Result<ChatStreamEvent, BackendError>>,
    unread: Arc<AtomicUsize>,
}

impl EventQueue {
    fn new() -> (Self, ChatEventStream) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let unread = Arc::new(AtomicUsize::new(0));
        let events = stream::unfold(
            (receiver, unread.clone()),
            |(mut receiver, unread)| async move {
                let event = receiver.recv().await?;
                unread.fetch_sub(1, Ordering::AcqRel);
                Some((event, (receiver, unread)))
            },
        );
        (Self { sender, unread }, Box::pin(events))
    }

    /// False once the client has gone away.
    fn push(&self, event: ChatStreamEvent) -> bool {
        self.unread.fetch_add(1, Ordering::AcqRel);
        if self.sender.send(Ok(event)).is_err() {
            self.unread.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    }

    fn push_text(&self, event: ChatStreamEvent) -> bool {
        self.unread.load(Ordering::Acquire) < TEXT_DELTA_QUEUE_LIMIT && self.push(event)
    }
}

/// The SSE event of a tool's progress, or `None` for progress that is not a tool's.
fn tool_event(progress: ChatProgress) -> Option<ChatStreamEvent> {
    Some(match progress {
        ChatProgress::ToolCall(call) => ChatStreamEvent::ToolCall {
            call_id: call.call_id,
            name: call.name,
            arguments: call.arguments,
        },
        ChatProgress::ToolStarted {
            call_id,
            name,
            job_id,
        } => ChatStreamEvent::ToolStarted {
            call_id,
            name,
            job_id,
        },
        ChatProgress::ToolResult(result) => ChatStreamEvent::ToolResult {
            call_id: result.call_id,
            result: result.content,
            is_error: result.is_error,
        },
        ChatProgress::TextDelta { .. }
        | ChatProgress::ResumeAccepted { .. }
        | ChatProgress::Subagent { .. } => return None,
    })
}

/// Turns a chat's progress into the events of its SSE response.
#[derive(Clone)]
struct StreamProgress {
    queue: EventQueue,
    streamed_text_turns: Arc<Mutex<HashMap<usize, StreamedTextTurn>>>,
    resume: Arc<Mutex<ResumeAcceptance>>,
}

#[derive(Default)]
struct ResumeAcceptance {
    prior_message_count: Option<usize>,
    waiting: Option<oneshot::Sender<Result<(), BackendError>>>,
}

impl StreamProgress {
    fn new() -> (Self, ChatEventStream) {
        let (queue, events) = EventQueue::new();
        let progress = Self {
            queue,
            streamed_text_turns: Arc::default(),
            resume: Arc::default(),
        };
        (progress, events)
    }

    /// For a resume: the receiver resolves once the approval is accepted, or with the error that
    /// ended the resume before that.
    fn for_resume() -> (
        Self,
        ChatEventStream,
        oneshot::Receiver<Result<(), BackendError>>,
    ) {
        let (progress, events) = Self::new();
        let (sender, receiver) = oneshot::channel();
        progress.lock_resume().waiting = Some(sender);
        (progress, events, receiver)
    }

    fn callback(&self) -> ProgressCallback {
        let progress = self.clone();
        Arc::new(move |event| progress.observe(event))
    }

    fn observe(&self, progress: ChatProgress) {
        match progress {
            ChatProgress::TextDelta { turn, text } => self.push_text_delta(turn, text),
            ChatProgress::ResumeAccepted {
                prior_message_count,
            } => self.accept_resume(prior_message_count),
            ChatProgress::Subagent {
                parent_call_id,
                progress,
            } => self.push_subagent_progress(parent_call_id, *progress),
            progress => {
                if let Some(event) = tool_event(progress) {
                    self.queue.push(event);
                }
            }
        }
    }

    /// A subagent's text is not a turn of the chat's history, so it is left out of the final
    /// text matching and may be dropped for a slow client: its answer arrives as the result of
    /// its `delegate_task` call.
    fn push_subagent_progress(&self, parent_call_id: String, progress: ChatProgress) {
        let subagent_event = |event| ChatStreamEvent::SubagentProgress {
            parent_call_id,
            event: Box::new(event),
        };
        match progress {
            ChatProgress::TextDelta { text, .. } => {
                self.queue
                    .push_text(subagent_event(ChatStreamEvent::TextDelta { text }));
            }
            progress => {
                if let Some(event) = tool_event(progress).map(subagent_event) {
                    self.queue.push(event);
                }
            }
        }
    }

    fn push_text_delta(&self, turn: usize, text: String) {
        let mut streamed = self
            .streamed_text_turns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let delivery = streamed.entry(turn).or_default();
        if delivery.stopped {
            return;
        }
        if self
            .queue
            .push_text(ChatStreamEvent::TextDelta { text: text.clone() })
        {
            delivery.delivered_prefix.push_str(&text);
        } else {
            // Once any delta is missed, later deltas cannot be delivered without creating a gap.
            // The final events resume from the last successfully queued prefix instead.
            delivery.stopped = true;
        }
    }

    fn accept_resume(&self, prior_message_count: usize) {
        let mut resume = self.lock_resume();
        resume.prior_message_count = Some(prior_message_count);
        if let Some(waiting) = resume.waiting.take() {
            let _ = waiting.send(Ok(()));
        }
    }

    fn refuse_resume(&self, error: BackendError) {
        if let Some(waiting) = self.lock_resume().waiting.take() {
            let _ = waiting.send(Err(error));
        }
    }

    fn accepted_prior_message_count(&self) -> Option<usize> {
        self.lock_resume().prior_message_count
    }

    fn lock_resume(&self) -> MutexGuard<'_, ResumeAcceptance> {
        self.resume
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The events that end the stream: the text deltas missed and the final event, or the error
    /// event. Fails when the response cannot be shown as events.
    fn final_events(
        &self,
        outcome: Result<ChatResponse, BackendError>,
        input_message_count: usize,
    ) -> Result<Vec<ChatStreamEvent>, BackendError> {
        match outcome {
            Ok(response) => {
                let streamed_text_turns = self
                    .streamed_text_turns
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                response_events(response, input_message_count, &streamed_text_turns)
            }
            Err(error) => Ok(vec![ChatStreamEvent::stopped(error)]),
        }
    }

    fn push_all(&self, events: Vec<ChatStreamEvent>) {
        for event in events {
            if !self.queue.push(event) {
                break;
            }
        }
    }
}

struct StreamExecution {
    /// Holds the session while the chat runs, so that a resume of the same chat is refused
    /// instead of running alongside it.
    guard: SessionExecutionGuard,
    orchestrator: Arc<ChatOrchestrator>,
    sessions: Arc<Mutex<HashMap<String, ChatSession>>>,
    chat_id: String,
    session: ChatSession,
    approval_ttl: Duration,
    llm_worker_id: i64,
    options: ModelOptions,
    history: Vec<DomainMessage>,
    input_message_count: usize,
    progress: StreamProgress,
}

async fn run_stream_execution(execution: StreamExecution) {
    const OPERATION: &str = "stream_chat";
    let result = execution
        .orchestrator
        .chat_with_progress(
            DomainRequest {
                chat_id: execution.chat_id.clone(),
                llm_worker_id: execution.llm_worker_id,
                options: execution.options,
                history: execution.history,
            },
            execution.progress.callback(),
        )
        .await;
    if let Err(failure) = &result {
        log_chat_failure(OPERATION, &execution.chat_id, &failure.error);
    }
    let finish_session = || {
        AgentBackend::finish_session(&execution.sessions, &execution.chat_id, &execution.session);
    };
    let progress = &execution.progress;
    let events = match result {
        Ok(response) => AgentBackend::map_successful_response(
            &execution.sessions,
            &execution.chat_id,
            &execution.session,
            execution.approval_ttl,
            response,
        )
        .and_then(|response| progress.final_events(Ok(response), execution.input_message_count)),
        Err(error) => {
            finish_session();
            progress.final_events(
                Err(with_stop_context(
                    BackendError::new(error.to_string()),
                    error,
                    &execution.chat_id,
                )),
                execution.input_message_count,
            )
        }
    };
    let events =
        events.unwrap_or_else(|error| unrepresentable_events(OPERATION, &error, finish_session));
    // The session is given back before the final events, so that a client can resume the chat
    // as soon as it reads them.
    let mut guard = execution.guard;
    guard.disarm();
    progress.push_all(events);
}

async fn run_resume_stream(prepared: PreparedResume, progress: StreamProgress) {
    const OPERATION: &str = "resume_chat_stream";
    let result = prepared.resume_with_progress(progress.callback()).await;
    let Some(prior) = progress.accepted_prior_message_count() else {
        let outcome = prepared.complete(OPERATION, result);
        progress.refuse_resume(outcome.err().unwrap_or_else(|| {
            BackendError::new("the resumed chat ended without accepting its approval")
        }));
        return;
    };
    // The client already has the history from before the resume; only what follows is streamed.
    let events = match result {
        Ok(response) => prior_http_message_count(&response.history, prior).and_then(|count| {
            let response = prepared.map_response(response)?;
            progress.final_events(Ok(response), count)
        }),
        Err(error) => progress.final_events(Err(prepared.fail(OPERATION, error)), 0),
    }
    .unwrap_or_else(|error| {
        unrepresentable_events(OPERATION, &error, || prepared.finish_session())
    });
    // The session is given back before the final events, so that a client can resume the chat
    // again as soon as it reads them.
    prepared.release();
    progress.push_all(events);
}

/// Ends a stream whose response cannot be shown as events with an error event saying so.
fn unrepresentable_events(
    operation: &'static str,
    error: &BackendError,
    finish_session: impl FnOnce(),
) -> Vec<ChatStreamEvent> {
    log_backend_failure(operation, error);
    finish_session();
    vec![unsupported_chat_output()]
}

/// How many HTTP messages the first `prior` domain messages of a history become.
fn prior_http_message_count(
    history: &[DomainMessage],
    prior: usize,
) -> Result<usize, BackendError> {
    let prior_history = history.get(..prior).ok_or_else(|| {
        BackendError::new("the orchestrator removed messages from the conversation history")
    })?;
    Ok(domain_history_to_http(prior_history)?.len())
}

fn unsupported_chat_output() -> ChatStreamEvent {
    ChatStreamEvent::failure(
        "unsupported_chat_output",
        "the orchestration result could not be represented by the HTTP contract",
    )
}

fn request_to_domain(
    request: &ChatRequest,
    streaming: bool,
) -> Result<(i64, ModelOptions, Vec<DomainMessage>), BackendError> {
    if request.llm_worker_id == 0 || request.messages.is_empty() {
        return Err(BackendError::new(
            "a positive LLM Worker ID and at least one message are required",
        ));
    }
    if request
        .stream
        .is_some_and(|requested| requested != streaming)
    {
        return Err(BackendError::new(
            "the stream option conflicts with the selected route",
        ));
    }
    let llm_worker_id = i64::try_from(request.llm_worker_id)
        .map_err(|_| BackendError::new("the LLM Worker ID is outside the supported range"))?;
    let mut history = Vec::with_capacity(request.messages.len());
    let mut pending_calls: Option<HashMap<String, String>> = None;

    for message in &request.messages {
        if message.role == MessageRole::System {
            continue;
        }
        if message.tool_call_id.is_some() {
            return Err(BackendError::new(
                "message-level toolCallId cannot be represented by the chat domain",
            ));
        }
        let domain_message = match (&message.role, &message.content) {
            (MessageRole::User, ChatContent::Text(text)) => {
                if pending_calls.is_some() {
                    return Err(invalid_tool_history());
                }
                DomainMessage::new(Role::User, Value::String(text.text.clone()))
            }
            (MessageRole::User, ChatContent::Image(image)) => {
                if pending_calls.is_some() {
                    return Err(invalid_tool_history());
                }
                let content = serde_json::to_value(image)
                    .map_err(|_| BackendError::new("image content cannot be encoded"))?;
                DomainMessage::new(Role::User, content)
            }
            (MessageRole::Assistant, ChatContent::Text(text)) => {
                if pending_calls.is_some() {
                    return Err(invalid_tool_history());
                }
                DomainMessage::new(Role::Assistant, Value::String(text.text.clone()))
            }
            (MessageRole::Assistant, ChatContent::ToolCalls(calls)) => {
                if pending_calls.is_some() || calls.tool_calls.is_empty() {
                    return Err(invalid_tool_history());
                }
                let mut names = HashMap::new();
                let mut domain_calls = Vec::with_capacity(calls.tool_calls.len());
                for call in &calls.tool_calls {
                    if call.call_id.trim().is_empty()
                        || call.name.trim().is_empty()
                        || names
                            .insert(call.call_id.clone(), call.name.clone())
                            .is_some()
                    {
                        return Err(invalid_tool_history());
                    }
                    domain_calls.push(DomainToolCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    });
                }
                pending_calls = Some(names);
                let mut result = DomainMessage::new(Role::Assistant, Value::Null);
                result.tool_calls = domain_calls;
                result
            }
            (MessageRole::Tool, ChatContent::ToolResults(results)) => {
                let expected = pending_calls.take().ok_or_else(invalid_tool_history)?;
                if results.tool_results.is_empty() || expected.len() != results.tool_results.len() {
                    return Err(invalid_tool_history());
                }
                let mut seen = HashSet::new();
                let mut domain_results = Vec::with_capacity(results.tool_results.len());
                for result in &results.tool_results {
                    let Some(expected_name) = expected.get(&result.call_id) else {
                        return Err(invalid_tool_history());
                    };
                    if !seen.insert(result.call_id.as_str())
                        || result
                            .name
                            .as_ref()
                            .is_some_and(|name| name != expected_name)
                    {
                        return Err(invalid_tool_history());
                    }
                    domain_results.push(DomainToolResult {
                        call_id: result.call_id.clone(),
                        name: result.name.clone().unwrap_or_else(|| expected_name.clone()),
                        content: result.result.clone(),
                        is_error: result.is_error,
                        job_id: result.job_id.clone(),
                    });
                }
                if seen.len() != expected.len() {
                    return Err(invalid_tool_history());
                }
                let mut result = DomainMessage::new(Role::Tool, Value::Null);
                result.tool_results = domain_results;
                result
            }
            _ => {
                return Err(BackendError::new(
                    "the message role and content cannot be represented by the chat domain",
                ));
            }
        };
        history.push(domain_message);
    }
    if pending_calls.is_some() || history.is_empty() {
        return Err(invalid_tool_history());
    }
    let options = request
        .options
        .as_ref()
        .map(|options| ModelOptions {
            temperature: options.temperature,
            top_p: options.top_p,
            max_tokens: options.max_tokens,
        })
        .unwrap_or_default();
    Ok((llm_worker_id, options, history))
}

fn invalid_tool_history() -> BackendError {
    BackendError::new("assistant tool calls and TOOL results are not a matching sequence")
}

fn domain_response_to_http(
    response: crate::chat::ChatResponse,
    expected_chat_id: &str,
    cancel_capability: &str,
) -> Result<ChatResponse, BackendError> {
    if response.chat_id != expected_chat_id {
        return Err(BackendError::new(
            "the orchestrator returned a response for a different chat",
        ));
    }
    let messages = domain_history_to_http(&response.history)?;
    let (status, resume_capability, pending_calls) = match response.status {
        DomainStatus::Completed if response.pending_approval.is_none() => {
            (ChatStatus::Completed, None, Vec::new())
        }
        DomainStatus::ApprovalRequired => {
            let pending = response
                .pending_approval
                .ok_or_else(|| BackendError::new("approval response has no pending call"))?;
            (
                ChatStatus::ApprovalRequired,
                Some(pending.resume_capability),
                vec![PendingCall {
                    call_id: pending.call_id,
                    name: pending.name,
                    arguments: pending.arguments,
                }],
            )
        }
        _ => {
            return Err(BackendError::new(
                "the orchestrator returned an inconsistent status",
            ));
        }
    };
    Ok(ChatResponse {
        chat_id: response.chat_id,
        status,
        messages,
        cancel_capability: Some(cancel_capability.to_owned()),
        resume_capability,
        pending_calls,
    })
}

fn domain_history_to_http(history: &[DomainMessage]) -> Result<Vec<ChatMessage>, BackendError> {
    let mut messages = Vec::with_capacity(history.len());
    let mut index = 0;
    while index < history.len() {
        if history[index].role != Role::Tool {
            if let Some(message) = domain_message_to_http(&history[index])? {
                messages.push(message);
            }
            index += 1;
            continue;
        }

        let mut results = Vec::new();
        while index < history.len() && history[index].role == Role::Tool {
            let Some(message) = domain_message_to_http(&history[index])? else {
                return Err(BackendError::new("TOOL results cannot be hidden"));
            };
            let ChatContent::ToolResults(content) = message.content else {
                return Err(BackendError::new("TOOL message projection is inconsistent"));
            };
            results.extend(content.tool_results);
            index += 1;
        }
        messages.push(ChatMessage {
            role: MessageRole::Tool,
            content: ChatContent::ToolResults(http::ToolResultsContent {
                tool_results: results,
            }),
            tool_call_id: None,
        });
    }
    Ok(messages)
}

fn domain_message_to_http(message: &DomainMessage) -> Result<Option<ChatMessage>, BackendError> {
    if message.tool_execution_requests.is_some()
        || value_contains_execution_request(&message.content)
        || message
            .tool_calls
            .iter()
            .any(|call| value_contains_execution_request(&call.arguments))
        || message
            .tool_results
            .iter()
            .any(|result| value_contains_execution_request(&result.content))
    {
        return Err(BackendError::new(
            "the chat history contains unsupported execution directives",
        ));
    }

    let (role, content) = match message.role {
        Role::System => {
            if !message.tool_calls.is_empty() || !message.tool_results.is_empty() {
                return Err(BackendError::new(
                    "system messages cannot contain tool calls or results",
                ));
            }
            return Ok(None);
        }
        Role::User => {
            if !message.tool_calls.is_empty() || !message.tool_results.is_empty() {
                return Err(BackendError::new("user messages cannot contain tool data"));
            }
            let content = if let Some(text) = message.content.as_str() {
                ChatContent::Text(http::TextContent {
                    text: text.to_owned(),
                })
            } else {
                ChatContent::Image(
                    serde_json::from_value::<http::ImageContent>(message.content.clone()).map_err(
                        |_| BackendError::new("user image cannot be represented as HTTP content"),
                    )?,
                )
            };
            (MessageRole::User, content)
        }
        Role::Assistant => {
            if !message.tool_results.is_empty() {
                return Err(BackendError::new(
                    "assistant messages cannot contain tool results",
                ));
            }
            if !message.tool_calls.is_empty() {
                if !message.content.is_null() {
                    return Err(BackendError::new(
                        "assistant text and tool calls cannot be represented in one HTTP message",
                    ));
                }
                let calls = message
                    .tool_calls
                    .iter()
                    .map(|call| http::AssistantToolCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .collect();
                (
                    MessageRole::Assistant,
                    ChatContent::ToolCalls(http::ToolCallsContent { tool_calls: calls }),
                )
            } else {
                let text = message.content.as_str().ok_or_else(|| {
                    BackendError::new("assistant content cannot be represented as HTTP text")
                })?;
                (
                    MessageRole::Assistant,
                    ChatContent::Text(http::TextContent {
                        text: text.to_owned(),
                    }),
                )
            }
        }
        Role::Tool => {
            if !message.tool_calls.is_empty() || message.tool_results.is_empty() {
                return Err(BackendError::new(
                    "TOOL messages must contain tool results only",
                ));
            }
            let results = message
                .tool_results
                .iter()
                .map(|result| ToolResult {
                    call_id: result.call_id.clone(),
                    name: Some(result.name.clone()),
                    result: result.content.clone(),
                    is_error: result.is_error,
                    job_id: result.job_id.clone(),
                })
                .collect();
            (
                MessageRole::Tool,
                ChatContent::ToolResults(http::ToolResultsContent {
                    tool_results: results,
                }),
            )
        }
    };
    Ok(Some(ChatMessage {
        role,
        content,
        tool_call_id: None,
    }))
}

fn response_events(
    response: ChatResponse,
    input_message_count: usize,
    streamed_text_turns: &HashMap<usize, StreamedTextTurn>,
) -> Result<Vec<ChatStreamEvent>, BackendError> {
    if input_message_count > response.messages.len() {
        return Err(BackendError::new(
            "the orchestrator removed messages from the conversation history",
        ));
    }
    let mut events = Vec::new();
    let mut turn = 0_usize;
    for message in response.messages.iter().skip(input_message_count) {
        let message_turn = if message.role == MessageRole::Assistant {
            let message_turn = turn;
            turn = turn.saturating_add(1);
            Some(message_turn)
        } else {
            None
        };
        match &message.content {
            ChatContent::Text(text) if message.role == MessageRole::Assistant => {
                let streamed_prefix = message_turn
                    .and_then(|message_turn| streamed_text_turns.get(&message_turn))
                    .map(|delivery| delivery.delivered_prefix.as_str())
                    .unwrap_or_default();
                if !text.text.starts_with(streamed_prefix) {
                    return Err(BackendError::new(
                        "streamed assistant text does not match the final response",
                    ));
                }
                let unsent_text = &text.text[streamed_prefix.len()..];
                if !unsent_text.is_empty() {
                    events.push(ChatStreamEvent::TextDelta {
                        text: unsent_text.to_owned(),
                    });
                }
            }
            // The model can stream transient commentary before selecting tools. Tool calls are
            // authoritative for this turn; delivered commentary is not part of final history.
            ChatContent::ToolCalls(_) if message.role == MessageRole::Assistant => {}
            ChatContent::ToolResults(_) if message.role == MessageRole::Tool => {}
            _ => {
                return Err(BackendError::new(
                    "generated chat content cannot be represented as SSE events",
                ));
            }
        }
    }
    if streamed_text_turns
        .keys()
        .any(|streamed_turn| *streamed_turn >= turn)
    {
        return Err(BackendError::new(
            "streamed assistant text has no matching final response turn",
        ));
    }
    match response.status {
        ChatStatus::Completed => events.push(ChatStreamEvent::Completed {
            response: Some(response),
        }),
        ChatStatus::ApprovalRequired => events.push(ChatStreamEvent::ApprovalRequired {
            pending_calls: response.pending_calls,
            resume_capability: response
                .resume_capability
                .ok_or_else(|| BackendError::new("approval response has no capability"))?,
            messages: response.messages,
        }),
    }
    Ok(events)
}

fn registration_to_record(
    name: &str,
    registration: &ToolRegistration,
    input_schema: Value,
) -> Result<ToolRecord, BackendError> {
    Ok(ToolRecord {
        name: name.to_owned(),
        description: registration.description.clone(),
        worker_id: record_worker_id(registration.worker_id)?,
        method: registration.using.clone(),
        requires_approval: registration.requires_approval,
        input_schema,
        timeout_secs: registration.timeout_secs,
        fixed_arguments: registration.fixed_arguments.clone(),
    })
}

fn value_contains_execution_request(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.keys().any(|key| {
                matches!(
                    key.as_str(),
                    "tool_execution_requests" | "toolExecutionRequests"
                )
            }) || fields.values().any(value_contains_execution_request)
        }
        Value::Array(values) => values.iter().any(value_contains_execution_request),
        _ => false,
    }
}
