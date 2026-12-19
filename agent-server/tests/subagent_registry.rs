use agent_server::registry_file::{MAX_REGISTRY_FILE_BYTES, RegistryFileError};
use agent_server::subagent_registry::{
    ChatWorkerChecker, ChatWorkerError, MAX_SUBAGENT_DESCRIPTION_BYTES,
    MAX_SUBAGENT_INSTRUCTION_BYTES, MAX_SUBAGENT_TOOLS, MAX_SUBAGENTS, SubagentDefinition,
    SubagentRegistry, SubagentRegistryError,
};
use agent_server::tool_registry::{
    ResolvedInputSchema, SchemaResolutionError, ToolRegistration, ToolRegistry,
    WorkerSchemaResolver,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};

/// The global model turn limit the tests open registries with.
const MAX_TURNS: usize = 12;
const CHAT_WORKER: i64 = 21;
const OTHER_CHAT_WORKER: i64 = 22;
const TOOL_WORKER: i64 = 41;

/// Answers by worker ID; an unknown ID is a chat worker.
#[derive(Default)]
struct FakeChatWorkers {
    answers: Mutex<HashMap<i64, ChatWorkerError>>,
    pause: Mutex<Option<Arc<CheckPause>>>,
}

struct CheckPause {
    started: Notify,
    release: Semaphore,
}

impl FakeChatWorkers {
    fn answer(&self, worker_id: i64, error: ChatWorkerError) {
        self.answers.lock().unwrap().insert(worker_id, error);
    }

    fn pause_next_check(&self) -> Arc<CheckPause> {
        let pause = Arc::new(CheckPause {
            started: Notify::new(),
            release: Semaphore::new(0),
        });
        *self.pause.lock().unwrap() = Some(pause.clone());
        pause
    }
}

#[async_trait]
impl ChatWorkerChecker for FakeChatWorkers {
    async fn check_chat_worker(&self, worker_id: i64) -> Result<(), ChatWorkerError> {
        let pause = self.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause.started.notify_one();
            pause.release.acquire().await.unwrap().forget();
        }
        match self.answers.lock().unwrap().get(&worker_id) {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }
}

/// Every worker method resolves to the same object schema.
struct AnySchema;

#[async_trait]
impl WorkerSchemaResolver for AnySchema {
    async fn resolve_input_schema(
        &self,
        _worker_id: i64,
        _using: &str,
    ) -> Result<ResolvedInputSchema, SchemaResolutionError> {
        Ok(ResolvedInputSchema {
            schema: json!({"type": "object", "properties": {"query": {"type": "string"}}}),
            revision: "revision-1".to_owned(),
        })
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    workers: Arc<FakeChatWorkers>,
    tools: Arc<ToolRegistry>,
}

impl Fixture {
    /// A ToolRegistry with `search`, which needs no approval, and `publish`, which does.
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let tools = Arc::new(
            ToolRegistry::open(directory.path().join("tools.json"), Arc::new(AnySchema))
                .await
                .unwrap(),
        );
        tools
            .register(
                ToolRegistration::new("search", "Search", TOOL_WORKER, "run")
                    .with_requires_approval(false),
            )
            .await
            .unwrap();
        tools
            .register(ToolRegistration::new(
                "publish",
                "Publish",
                TOOL_WORKER,
                "run",
            ))
            .await
            .unwrap();
        Self {
            directory,
            workers: Arc::new(FakeChatWorkers::default()),
            tools,
        }
    }

    fn file(&self) -> PathBuf {
        self.directory.path().join("subagents.json")
    }

    async fn open(&self) -> Result<SubagentRegistry, SubagentRegistryError> {
        SubagentRegistry::open(
            self.file(),
            self.workers.clone(),
            self.tools.clone(),
            MAX_TURNS,
        )
        .await
    }

    async fn registry(&self) -> SubagentRegistry {
        self.open().await.unwrap()
    }
}

fn definition(name: &str) -> SubagentDefinition {
    SubagentDefinition::new(
        name,
        format!("Description for {name}"),
        CHAT_WORKER,
        format!("You are {name}."),
    )
}

/// Saves `count` definitions named `agent0`, `agent1`, ...
async fn fill(registry: &SubagentRegistry, count: usize) {
    for index in 0..count {
        registry
            .upsert(definition(&format!("agent{index}")))
            .await
            .unwrap();
    }
}

fn read_file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_file(path: &Path, contents: Value) {
    fs::write(path, serde_json::to_vec(&contents).unwrap()).unwrap();
}

#[tokio::test]
async fn definitions_survive_restart_in_name_order_and_optional_fields_are_written_only_when_set() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    let reviewer = definition("reviewer")
        .with_tools(["search"])
        .with_max_turns(4)
        .with_timeout_secs(30);
    registry.upsert(reviewer.clone()).await.unwrap();
    registry.upsert(definition("advisor")).await.unwrap();

    assert_eq!(
        read_file(&fixture.file()),
        json!({
            "version": 1,
            "subagents": [
                {
                    "name": "advisor",
                    "description": "Description for advisor",
                    "llmWorkerId": CHAT_WORKER,
                    "instruction": "You are advisor."
                },
                {
                    "name": "reviewer",
                    "description": "Description for reviewer",
                    "llmWorkerId": CHAT_WORKER,
                    "tools": ["search"],
                    "instruction": "You are reviewer.",
                    "maxTurns": 4,
                    "timeoutSecs": 30
                }
            ]
        })
    );

    drop(registry);
    let reopened = fixture.registry().await;
    assert_eq!(
        reopened.list().unwrap(),
        vec![definition("advisor"), reviewer]
    );
}

#[tokio::test]
async fn upsert_replaces_a_definition_and_remove_deletes_it_from_the_file() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    registry.upsert(definition("reviewer")).await.unwrap();

    let changed = SubagentDefinition::new(
        "reviewer",
        "Reviews changes",
        OTHER_CHAT_WORKER,
        "Review carefully.",
    )
    .with_tools(["search"]);
    registry.upsert(changed.clone()).await.unwrap();
    assert_eq!(registry.list().unwrap(), vec![changed]);

    registry.remove("reviewer").unwrap();
    assert!(registry.list().unwrap().is_empty());
    assert_eq!(read_file(&fixture.file())["subagents"], json!([]));
    assert!(matches!(
        registry.remove("reviewer"),
        Err(SubagentRegistryError::SubagentNotFound { .. })
    ));
}

#[tokio::test]
async fn a_definition_without_tools_is_a_consultation() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    registry.upsert(definition("advisor")).await.unwrap();
    registry
        .upsert(definition("reviewer").with_tools(["search"]))
        .await
        .unwrap();

    let listed = registry.list().unwrap();
    assert!(listed[0].is_consultation());
    assert!(!listed[1].is_consultation());
}

#[tokio::test]
async fn the_model_worker_must_exist_and_offer_llm_chat() {
    let fixture = Fixture::new().await;
    fixture.workers.answer(404, ChatWorkerError::WorkerNotFound);
    fixture.workers.answer(75, ChatWorkerError::NotChatWorker);
    fixture.workers.answer(
        503,
        ChatWorkerError::Unavailable("connection refused".to_owned()),
    );
    let registry = fixture.registry().await;

    let missing = registry
        .upsert(SubagentDefinition::new("a", "A", 404, "Do A."))
        .await
        .unwrap_err();
    assert!(matches!(
        missing,
        SubagentRegistryError::MissingWorker { worker_id: 404 }
    ));
    assert!(missing.is_invalid_definition());

    let not_chat = registry
        .upsert(SubagentDefinition::new("a", "A", 75, "Do A."))
        .await
        .unwrap_err();
    assert!(matches!(
        not_chat,
        SubagentRegistryError::NotChatWorker { worker_id: 75 }
    ));
    assert!(not_chat.is_invalid_definition());
    assert!(not_chat.to_string().contains("75"), "{not_chat}");

    // jobworkerp not answering is not the definition's fault.
    let unavailable = registry
        .upsert(SubagentDefinition::new("a", "A", 503, "Do A."))
        .await
        .unwrap_err();
    assert!(matches!(
        unavailable,
        SubagentRegistryError::WorkerCheckFailed { worker_id: 503, .. }
    ));
    assert!(!unavailable.is_invalid_definition());

    assert!(registry.list().unwrap().is_empty());
    assert!(!fixture.file().exists());
}

#[tokio::test]
async fn tools_must_be_registered_unique_and_free_of_approval() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;

    let unknown = registry
        .upsert(definition("reviewer").with_tools(["search", "unknown"]))
        .await
        .unwrap_err();
    assert!(
        matches!(&unknown, SubagentRegistryError::MissingTool { tool, .. } if tool == "unknown")
    );
    assert!(unknown.is_invalid_definition());

    // A subagent's calls cannot stop for approval: approval resumes only the parent chat.
    let approval = registry
        .upsert(definition("reviewer").with_tools(["publish"]))
        .await
        .unwrap_err();
    assert!(
        matches!(&approval, SubagentRegistryError::ToolRequiresApproval { tool, .. } if tool == "publish")
    );
    assert!(approval.is_invalid_definition());

    for tools in [
        vec!["search", "search"],
        vec!["delegate_task"],
        vec!["activate_skill"],
        vec![""],
    ] {
        let error = registry
            .upsert(definition("reviewer").with_tools(tools.clone()))
            .await
            .unwrap_err();
        assert!(
            matches!(error, SubagentRegistryError::InvalidDefinition { .. }),
            "{tools:?}: {error}"
        );
    }
    assert!(registry.list().unwrap().is_empty());
}

#[tokio::test]
async fn definitions_outside_the_limits_are_refused() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    let too_many_tools = (0..=MAX_SUBAGENT_TOOLS)
        .map(|index| format!("tool{index}"))
        .collect::<Vec<_>>();
    let cases = [
        ("empty name", definition("")),
        ("name with a space", definition("code reviewer")),
        ("name starting with a dot", definition(".reviewer")),
        ("name too long", definition(&"r".repeat(129))),
        (
            "empty description",
            SubagentDefinition::new("reviewer", " ", CHAT_WORKER, "Review."),
        ),
        (
            "description too long",
            SubagentDefinition::new(
                "reviewer",
                "d".repeat(MAX_SUBAGENT_DESCRIPTION_BYTES + 1),
                CHAT_WORKER,
                "Review.",
            ),
        ),
        (
            "empty instruction",
            SubagentDefinition::new("reviewer", "Reviews", CHAT_WORKER, "\n"),
        ),
        (
            "instruction too long",
            SubagentDefinition::new(
                "reviewer",
                "Reviews",
                CHAT_WORKER,
                "i".repeat(MAX_SUBAGENT_INSTRUCTION_BYTES + 1),
            ),
        ),
        (
            "worker id zero",
            SubagentDefinition::new("reviewer", "Reviews", 0, "Review."),
        ),
        ("zero turns", definition("reviewer").with_max_turns(0)),
        (
            "more turns than the chat may take",
            definition("reviewer").with_max_turns(MAX_TURNS as u32 + 1),
        ),
        ("zero timeout", definition("reviewer").with_timeout_secs(0)),
        (
            "timeout over a day",
            definition("reviewer").with_timeout_secs(24 * 60 * 60 + 1),
        ),
        (
            "too many tools",
            definition("reviewer").with_tools(too_many_tools),
        ),
    ];
    for (case, definition) in cases {
        let error = registry.upsert(definition).await.unwrap_err();
        assert!(
            matches!(error, SubagentRegistryError::InvalidDefinition { .. }),
            "{case}: {error}"
        );
        assert!(error.is_invalid_definition(), "{case}");
    }

    // The bounds themselves are allowed.
    registry
        .upsert(
            SubagentDefinition::new(
                "r".repeat(128),
                "d".repeat(MAX_SUBAGENT_DESCRIPTION_BYTES),
                CHAT_WORKER,
                "i".repeat(MAX_SUBAGENT_INSTRUCTION_BYTES),
            )
            .with_max_turns(MAX_TURNS as u32)
            .with_timeout_secs(24 * 60 * 60),
        )
        .await
        .unwrap();
    registry
        .upsert(
            definition("reviewer")
                .with_max_turns(1)
                .with_timeout_secs(1),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn the_number_of_definitions_is_limited_but_existing_ones_can_still_change() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    fill(&registry, MAX_SUBAGENTS).await;

    let error = registry.upsert(definition("one-more")).await.unwrap_err();
    assert!(matches!(
        error,
        SubagentRegistryError::TooManySubagents { limit } if limit == MAX_SUBAGENTS
    ));
    assert!(error.is_invalid_definition());

    registry
        .upsert(definition("agent0").with_tools(["search"]))
        .await
        .unwrap();
    assert_eq!(registry.list().unwrap().len(), MAX_SUBAGENTS);
}

#[tokio::test]
async fn startup_keeps_a_definition_whose_tool_was_removed_or_now_needs_approval() {
    let fixture = Fixture::new().await;
    let registry = fixture.registry().await;
    registry
        .upsert(definition("reviewer").with_tools(["search"]))
        .await
        .unwrap();
    drop(registry);

    // Changing a tool is not refused because a subagent names it; the subagent loses the tool
    // when it runs instead.
    fixture
        .tools
        .update(ToolRegistration::new(
            "search",
            "Search",
            TOOL_WORKER,
            "run",
        ))
        .await
        .unwrap();
    let reopened = fixture.registry().await;
    assert_eq!(reopened.list().unwrap()[0].tools, vec!["search".to_owned()]);

    fixture.tools.remove("search").unwrap();
    let reopened = fixture.registry().await;
    assert_eq!(reopened.list().unwrap()[0].tools, vec!["search".to_owned()]);
}

#[tokio::test]
async fn startup_rejects_a_definition_whose_model_worker_is_not_a_chat_worker() {
    let fixture = Fixture::new().await;
    fixture
        .registry()
        .await
        .upsert(definition("reviewer"))
        .await
        .unwrap();

    fixture
        .workers
        .answer(CHAT_WORKER, ChatWorkerError::NotChatWorker);
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::NotChatWorker { .. })
    ));
}

#[tokio::test]
async fn startup_rejects_invalid_files() {
    let fixture = Fixture::new().await;
    let entry = json!({
        "name": "reviewer",
        "description": "Reviews",
        "llmWorkerId": CHAT_WORKER,
        "instruction": "Review."
    });

    write_file(
        &fixture.file(),
        json!({"version": 1, "subagents": [entry, entry]}),
    );
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::DuplicateName { .. })
    ));

    write_file(&fixture.file(), json!({"version": 2, "subagents": []}));
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::File(
            RegistryFileError::UnsupportedVersion { version: 2 }
        ))
    ));

    let mut unknown_field = entry.clone();
    unknown_field["requiresApproval"] = json!(false);
    write_file(
        &fixture.file(),
        json!({"version": 1, "subagents": [unknown_field]}),
    );
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::File(RegistryFileError::Json(_)))
    ));

    let mut invalid = entry.clone();
    invalid["instruction"] = json!("");
    write_file(
        &fixture.file(),
        json!({"version": 1, "subagents": [invalid]}),
    );
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::InvalidDefinition { .. })
    ));

    let too_many = (0..=MAX_SUBAGENTS)
        .map(|index| {
            let mut entry = entry.clone();
            entry["name"] = json!(format!("agent{index}"));
            entry
        })
        .collect::<Vec<_>>();
    write_file(
        &fixture.file(),
        json!({"version": 1, "subagents": too_many}),
    );
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::TooManySubagents { .. })
    ));

    fs::write(fixture.file(), vec![b' '; MAX_REGISTRY_FILE_BYTES + 1]).unwrap();
    assert!(matches!(
        fixture.open().await,
        Err(SubagentRegistryError::File(
            RegistryFileError::FileTooLarge { .. }
        ))
    ));
}

#[tokio::test]
async fn startup_allows_more_turns_than_the_current_limit_since_runs_are_capped_by_it() {
    let fixture = Fixture::new().await;
    write_file(
        &fixture.file(),
        json!({"version": 1, "subagents": [{
            "name": "reviewer",
            "description": "Reviews",
            "llmWorkerId": CHAT_WORKER,
            "instruction": "Review.",
            "maxTurns": MAX_TURNS + 10
        }]}),
    );
    let registry = fixture.registry().await;
    assert_eq!(
        registry.list().unwrap()[0].max_turns,
        Some(MAX_TURNS as u32 + 10)
    );
}

/// Starts an upsert of `name` that stops in its worker check, and waits until it does.
async fn paused_upsert(
    fixture: &Fixture,
    registry: &Arc<SubagentRegistry>,
    name: &str,
) -> (
    Arc<CheckPause>,
    tokio::task::JoinHandle<Result<(), SubagentRegistryError>>,
) {
    let pause = fixture.workers.pause_next_check();
    let upsert = tokio::spawn({
        let registry = registry.clone();
        let definition = definition(name);
        async move { registry.upsert(definition).await }
    });
    tokio::time::timeout(Duration::from_secs(2), pause.started.notified())
        .await
        .unwrap();
    (pause, upsert)
}

#[tokio::test]
async fn a_change_to_another_definition_while_a_worker_is_checked_does_not_refuse_the_upsert() {
    let fixture = Fixture::new().await;
    let registry = Arc::new(fixture.registry().await);
    registry.upsert(definition("removed")).await.unwrap();

    let (pause, slow) = paused_upsert(&fixture, &registry, "slow").await;
    registry.upsert(definition("fast")).await.unwrap();
    registry.remove("removed").unwrap();
    pause.release.add_permits(1);

    slow.await.unwrap().unwrap();
    assert_eq!(
        registry.list().unwrap(),
        vec![definition("fast"), definition("slow")]
    );
    drop(registry);
    assert_eq!(
        fixture.registry().await.list().unwrap(),
        vec![definition("fast"), definition("slow")]
    );
}

#[tokio::test]
async fn the_number_of_definitions_is_checked_again_after_the_worker_check() {
    let fixture = Fixture::new().await;
    let registry = Arc::new(fixture.registry().await);
    fill(&registry, MAX_SUBAGENTS - 1).await;

    let (pause, slow) = paused_upsert(&fixture, &registry, "slow").await;
    registry.upsert(definition("fast")).await.unwrap();
    pause.release.add_permits(1);

    assert!(matches!(
        slow.await.unwrap(),
        Err(SubagentRegistryError::TooManySubagents { .. })
    ));
    assert_eq!(registry.list().unwrap().len(), MAX_SUBAGENTS);
}
