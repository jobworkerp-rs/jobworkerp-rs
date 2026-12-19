//! Admin-owned definitions of the subagents a chat may delegate to or consult.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::config::{MODEL_TURNS_UPPER_BOUND, within_chat_time_limits};
use crate::names::{INVALID_PUBLIC_NAME, RESERVED_TOOL_NAMES, valid_public_name};
use crate::registry_file::{self, RegistryFileError};
use crate::tool_registry::ToolRegistry;

const REGISTRY_FILE_VERSION: u32 = 1;

/// Every definition's name and description go into the description of the one tool that
/// delegates, so their number and size are bounded.
pub const MAX_SUBAGENTS: usize = 16;
pub const MAX_SUBAGENT_DESCRIPTION_BYTES: usize = 1024;
pub const MAX_SUBAGENT_INSTRUCTION_BYTES: usize = 16 * 1024;
pub const MAX_SUBAGENT_TOOLS: usize = 64;

/// A model the chat can hand a task to, with the tools it may use. Without tools the subagent is
/// only consulted: it answers from the task alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubagentDefinition {
    pub name: String,
    pub description: String,
    pub llm_worker_id: i64,
    /// Names in the ToolRegistry. Written only when set.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// The subagent's role, given to its model as the system instruction.
    pub instruction: String,
    /// How many model turns one run may take, up to the chat's turn limit when saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    /// How long one run may take, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

impl SubagentDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        llm_worker_id: i64,
        instruction: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            llm_worker_id,
            tools: Vec::new(),
            instruction: instruction.into(),
            max_turns: None,
            timeout_secs: None,
        }
    }

    pub fn with_tools(mut self, tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_max_turns(mut self, max_turns: u32) -> Self {
        self.max_turns = Some(max_turns);
        self
    }

    pub fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = Some(timeout_secs);
        self
    }

    /// Whether the subagent only answers, with no tools at all.
    pub fn is_consultation(&self) -> bool {
        self.tools.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatWorkerError {
    WorkerNotFound,
    /// The worker exists but cannot take LLM chat requests.
    NotChatWorker,
    Unavailable(String),
}

/// Checks that a worker can be the model of a subagent, without coupling the registry to a
/// transport.
#[async_trait]
pub trait ChatWorkerChecker: Send + Sync {
    async fn check_chat_worker(&self, worker_id: i64) -> Result<(), ChatWorkerError>;
}

#[derive(Debug)]
pub enum SubagentRegistryError {
    File(RegistryFileError),
    InvalidDefinition { name: String, reason: &'static str },
    DuplicateName { name: String },
    TooManySubagents { limit: usize },
    SubagentNotFound { name: String },
    MissingWorker { worker_id: i64 },
    NotChatWorker { worker_id: i64 },
    WorkerCheckFailed { worker_id: i64, message: String },
    MissingTool { name: String, tool: String },
    ToolRequiresApproval { name: String, tool: String },
    ToolRegistry(String),
    LockPoisoned,
}

impl fmt::Display for SubagentRegistryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File(error) => write!(formatter, "subagent registry: {error}"),
            Self::InvalidDefinition { name, reason } => {
                write!(formatter, "invalid subagent definition {name:?}: {reason}")
            }
            Self::DuplicateName { name } => {
                write!(formatter, "subagent name {name:?} appears more than once")
            }
            Self::TooManySubagents { limit } => {
                write!(formatter, "at most {limit} subagents can be registered")
            }
            Self::SubagentNotFound { name } => {
                write!(formatter, "subagent {name:?} is not registered")
            }
            Self::MissingWorker { worker_id } => {
                write!(formatter, "worker {worker_id} was not found")
            }
            Self::NotChatWorker { worker_id } => write!(
                formatter,
                "worker {worker_id} is not an LLM worker with the chat method"
            ),
            Self::WorkerCheckFailed { worker_id, message } => {
                write!(formatter, "failed to check worker {worker_id}: {message}")
            }
            Self::MissingTool { name, tool } => write!(
                formatter,
                "subagent {name:?}: tool {tool:?} is not registered"
            ),
            Self::ToolRequiresApproval { name, tool } => write!(
                formatter,
                "subagent {name:?}: tool {tool:?} requires approval, which a subagent cannot wait for"
            ),
            Self::ToolRegistry(message) => {
                write!(formatter, "failed to read the tool registry: {message}")
            }
            Self::LockPoisoned => formatter.write_str("subagent registry lock was poisoned"),
        }
    }
}

impl SubagentRegistryError {
    /// Whether the definition itself is wrong, so sending it again cannot succeed. Such a message
    /// names only what the administrator sent and may be returned to them. Every variant is
    /// listed so that a new one has to be classified.
    pub fn is_invalid_definition(&self) -> bool {
        match self {
            Self::InvalidDefinition { .. }
            | Self::TooManySubagents { .. }
            | Self::MissingWorker { .. }
            | Self::NotChatWorker { .. }
            | Self::MissingTool { .. }
            | Self::ToolRequiresApproval { .. } => true,
            Self::File(_)
            | Self::DuplicateName { .. }
            | Self::SubagentNotFound { .. }
            | Self::WorkerCheckFailed { .. }
            | Self::ToolRegistry(_)
            | Self::LockPoisoned => false,
        }
    }
}

impl StdError for SubagentRegistryError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::File(source) => Some(source),
            _ => None,
        }
    }
}

impl From<RegistryFileError> for SubagentRegistryError {
    fn from(error: RegistryFileError) -> Self {
        Self::File(error)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PersistedRegistry {
    version: u32,
    subagents: Vec<SubagentDefinition>,
}

impl registry_file::Versioned for PersistedRegistry {
    fn version(&self) -> u32 {
        self.version
    }
}

/// Persistent subagent definitions. Their tools are checked against the ToolRegistry when a
/// definition is saved; a tool changed afterwards is not refused because a subagent names it.
pub struct SubagentRegistry {
    path: PathBuf,
    workers: Arc<dyn ChatWorkerChecker>,
    tools: Arc<ToolRegistry>,
    max_turns: u32,
    entries: Mutex<BTreeMap<String, SubagentDefinition>>,
}

impl SubagentRegistry {
    /// Opens the JSON file and checks that every model worker can chat. `max_turns` is the chat's
    /// turn limit, which a definition saved from now on may not exceed.
    pub async fn open(
        path: impl AsRef<Path>,
        workers: Arc<dyn ChatWorkerChecker>,
        tools: Arc<ToolRegistry>,
        max_turns: usize,
    ) -> Result<Self, SubagentRegistryError> {
        let path = path.as_ref().to_path_buf();
        let definitions = read_registry_file(&path)?;
        if definitions.len() > MAX_SUBAGENTS {
            return Err(SubagentRegistryError::TooManySubagents {
                limit: MAX_SUBAGENTS,
            });
        }
        let mut entries = BTreeMap::new();
        for definition in definitions {
            // A definition saved under a higher turn limit stays: a run is capped by the chat's
            // limit anyway.
            validate_definition(&definition, MODEL_TURNS_UPPER_BOUND as u32)?;
            if entries.contains_key(&definition.name) {
                return Err(SubagentRegistryError::DuplicateName {
                    name: definition.name,
                });
            }
            entries.insert(definition.name.clone(), definition);
        }

        let worker_ids = entries
            .values()
            .map(|definition| definition.llm_worker_id)
            .collect::<BTreeSet<_>>();
        for worker_id in worker_ids {
            check_worker(workers.as_ref(), worker_id).await?;
        }
        // A tool changed after the definition was saved does not stop startup: changing a tool is
        // not refused for a subagent naming it either.
        let registered_tools = tool_approvals(&tools)?;
        for definition in entries.values() {
            if let Err(error) = check_tools(definition, &registered_tools) {
                tracing::warn!(%error, "a subagent names a tool it cannot use");
            }
        }

        Ok(Self {
            path,
            workers,
            tools,
            max_turns: u32::try_from(max_turns).unwrap_or(u32::MAX),
            entries: Mutex::new(entries),
        })
    }

    /// Adds a definition or replaces the one with the same name. A definition is checked on its
    /// own, so a change to another one while the worker is checked does not refuse it; of two
    /// upserts of one name, the later to finish stays.
    pub async fn upsert(
        &self,
        definition: SubagentDefinition,
    ) -> Result<(), SubagentRegistryError> {
        validate_definition(&definition, self.max_turns)?;
        check_tools(&definition, &tool_approvals(&self.tools)?)?;
        // Checked before the worker too, so a full registry answers without asking jobworkerp.
        check_room(&*self.lock_entries()?, &definition.name)?;

        check_worker(self.workers.as_ref(), definition.llm_worker_id).await?;

        let mut entries = self.lock_entries()?;
        check_room(&entries, &definition.name)?;
        let mut next = entries.clone();
        next.insert(definition.name.clone(), definition);
        self.commit(&mut entries, next)
    }

    pub fn remove(&self, name: &str) -> Result<(), SubagentRegistryError> {
        let mut entries = self.lock_entries()?;
        if !entries.contains_key(name) {
            return Err(SubagentRegistryError::SubagentNotFound {
                name: name.to_owned(),
            });
        }
        let mut next = entries.clone();
        next.remove(name);
        self.commit(&mut entries, next)
    }

    /// The current definitions in name order.
    pub fn list(&self) -> Result<Vec<SubagentDefinition>, SubagentRegistryError> {
        Ok(self.lock_entries()?.values().cloned().collect())
    }

    /// Writes the file first, so a failed write leaves the live set unchanged.
    fn commit(
        &self,
        entries: &mut BTreeMap<String, SubagentDefinition>,
        next: BTreeMap<String, SubagentDefinition>,
    ) -> Result<(), SubagentRegistryError> {
        let persisted = PersistedRegistry {
            version: REGISTRY_FILE_VERSION,
            subagents: next.values().cloned().collect(),
        };
        registry_file::write_json(&self.path, &persisted, "agent-server-subagent-registry")?;
        *entries = next;
        Ok(())
    }

    fn lock_entries(
        &self,
    ) -> Result<MutexGuard<'_, BTreeMap<String, SubagentDefinition>>, SubagentRegistryError> {
        self.entries
            .lock()
            .map_err(|_| SubagentRegistryError::LockPoisoned)
    }
}

/// Refuses `name` unless it replaces a definition or there is room for one more.
fn check_room(
    entries: &BTreeMap<String, SubagentDefinition>,
    name: &str,
) -> Result<(), SubagentRegistryError> {
    if !entries.contains_key(name) && entries.len() >= MAX_SUBAGENTS {
        return Err(SubagentRegistryError::TooManySubagents {
            limit: MAX_SUBAGENTS,
        });
    }
    Ok(())
}

fn read_registry_file(path: &Path) -> Result<Vec<SubagentDefinition>, SubagentRegistryError> {
    Ok(
        registry_file::read_json::<PersistedRegistry>(path, REGISTRY_FILE_VERSION)?
            .map(|persisted| persisted.subagents)
            .unwrap_or_default(),
    )
}

fn validate_definition(
    definition: &SubagentDefinition,
    max_turns: u32,
) -> Result<(), SubagentRegistryError> {
    let invalid = |reason| SubagentRegistryError::InvalidDefinition {
        name: definition.name.clone(),
        reason,
    };
    if !valid_public_name(&definition.name) {
        return Err(invalid(INVALID_PUBLIC_NAME));
    }
    let description = definition.description.trim();
    if description.is_empty() || definition.description.len() > MAX_SUBAGENT_DESCRIPTION_BYTES {
        return Err(invalid("the description must take 1 byte to 1 KiB"));
    }
    if definition.llm_worker_id <= 0 {
        return Err(invalid("the LLM worker ID must be positive"));
    }
    let instruction = definition.instruction.trim();
    if instruction.is_empty() || definition.instruction.len() > MAX_SUBAGENT_INSTRUCTION_BYTES {
        return Err(invalid("the instruction must take 1 byte to 16 KiB"));
    }
    if definition.tools.len() > MAX_SUBAGENT_TOOLS {
        return Err(invalid("a subagent may name at most 64 tools"));
    }
    let mut seen = HashSet::new();
    for tool in &definition.tools {
        if !valid_public_name(tool) || RESERVED_TOOL_NAMES.contains(&tool.as_str()) {
            return Err(invalid(
                "the tools must be names of registered tools, not of Agent Server's own tools",
            ));
        }
        if !seen.insert(tool.as_str()) {
            return Err(invalid("a tool may be named only once"));
        }
    }
    if definition
        .max_turns
        .is_some_and(|turns| !(1..=max_turns).contains(&turns))
    {
        return Err(invalid(
            "the turns must be between 1 and the chat's turn limit",
        ));
    }
    if definition
        .timeout_secs
        .is_some_and(|secs| !within_chat_time_limits(secs))
    {
        return Err(invalid("the timeout must be between 1 second and 24 hours"));
    }
    Ok(())
}

/// Each registered tool's name and whether it requires approval.
fn tool_approvals(tools: &ToolRegistry) -> Result<HashMap<String, bool>, SubagentRegistryError> {
    Ok(tools
        .list()
        .map_err(|error| SubagentRegistryError::ToolRegistry(error.to_string()))?
        .into_iter()
        .map(|tool| (tool.name, tool.requires_approval))
        .collect())
}

/// A subagent's tool calls cannot stop for approval: an approval resumes only the parent chat.
fn check_tools(
    definition: &SubagentDefinition,
    registered: &HashMap<String, bool>,
) -> Result<(), SubagentRegistryError> {
    for tool in &definition.tools {
        match registered.get(tool) {
            None => {
                return Err(SubagentRegistryError::MissingTool {
                    name: definition.name.clone(),
                    tool: tool.clone(),
                });
            }
            Some(true) => {
                return Err(SubagentRegistryError::ToolRequiresApproval {
                    name: definition.name.clone(),
                    tool: tool.clone(),
                });
            }
            Some(false) => {}
        }
    }
    Ok(())
}

async fn check_worker(
    workers: &dyn ChatWorkerChecker,
    worker_id: i64,
) -> Result<(), SubagentRegistryError> {
    workers
        .check_chat_worker(worker_id)
        .await
        .map_err(|error| match error {
            ChatWorkerError::WorkerNotFound => SubagentRegistryError::MissingWorker { worker_id },
            ChatWorkerError::NotChatWorker => SubagentRegistryError::NotChatWorker { worker_id },
            ChatWorkerError::Unavailable(message) => {
                SubagentRegistryError::WorkerCheckFailed { worker_id, message }
            }
        })
}
