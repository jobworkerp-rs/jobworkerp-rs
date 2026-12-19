//! The parts of handing a task to a subagent that need no execution: the tool offered to the
//! model, the reading of its arguments, and what the subagent's model is given.

use super::validation::argument_object;
use super::{
    AGENT_SERVER_INSTRUCTION, ChatError, ChatMessage, Role, ToolCall, UnfinishedToolCall,
    function_tool,
};
use crate::names::DELEGATE_TASK_TOOL;
use crate::subagent_registry::SubagentDefinition;
use serde_json::{Value, json};

/// A `delegate_task` call's arguments after they were checked.
#[derive(Debug, PartialEq)]
pub(super) struct DelegateRequest {
    pub subagent: String,
    pub task: String,
    pub context: Option<String>,
}

pub(super) fn delegate_tool_definition(subagents: &[SubagentDefinition]) -> Value {
    let names: Vec<&str> = subagents
        .iter()
        .map(|subagent| subagent.name.as_str())
        .collect();
    let listing: String = subagents
        .iter()
        .map(|subagent| format!("\n- {}: {}", subagent.name, subagent.description))
        .collect();
    function_tool(
        DELEGATE_TASK_TOOL,
        &format!(
            "Hand a self-contained task to a subagent and receive its final answer as the tool \
             result. The subagent sees only the task and context given here, not this \
             conversation. Available subagents:{listing}"
        ),
        json!({
            "type": "object",
            "properties": {
                "subagent": {
                    "type": "string",
                    "enum": names,
                    "description": "Name of the subagent."
                },
                "task": {
                    "type": "string",
                    "description": "What the subagent should do, written so that it can be done without this conversation."
                },
                "context": {
                    "type": "string",
                    "description": "Facts from this conversation the subagent needs."
                }
            },
            "required": ["subagent", "task"],
            "additionalProperties": false
        }),
    )
}

pub(super) fn parse_delegate_arguments(arguments: &Value) -> Result<DelegateRequest, String> {
    let object = argument_object(arguments, &["subagent", "task", "context"])?;
    let text = |key: &str| match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("`{key}` must be a string")),
    };
    let subagent =
        text("subagent")?.ok_or_else(|| "missing required argument `subagent`".to_owned())?;
    let task = text("task")?.ok_or_else(|| "missing required argument `task`".to_owned())?;
    if task.trim().is_empty() {
        return Err("`task` must not be empty".to_owned());
    }
    Ok(DelegateRequest {
        subagent,
        task,
        context: text("context")?,
    })
}

/// What decides how a subagent runs. The description only helps the model choose, and the limits
/// are read when it runs, so neither makes an offered subagent stale.
pub(super) fn same_subagent(offered: &SubagentDefinition, current: &SubagentDefinition) -> bool {
    offered.llm_worker_id == current.llm_worker_id
        && offered.tools == current.tools
        && offered.instruction == current.instruction
}

/// A subagent with tools works like the chat itself and keeps Agent Server's instruction before
/// its role; a consulted one only answers, so its role is all it is told.
pub(super) fn subagent_history(
    definition: &SubagentDefinition,
    request: DelegateRequest,
) -> Vec<ChatMessage> {
    let system = if definition.is_consultation() {
        definition.instruction.clone()
    } else {
        format!("{AGENT_SERVER_INSTRUCTION}\n\n{}", definition.instruction)
    };
    let task = match request.context {
        Some(context) => format!("{}\n\nContext:\n{context}", request.task),
        None => request.task,
    };
    vec![
        ChatMessage::new(Role::System, Value::String(system)),
        ChatMessage::new(Role::User, Value::String(task)),
    ]
}

/// What a subagent's error does to the chat. A cancellation, the chat's own time limit, or the
/// output limit (the subagent's output is part of the chat's) stops the chat too; the caller knows
/// only the chat's calls, so jobs left running are reported under the call that started the
/// subagent. Anything else becomes the fixed text of a failed result, and the cause, which can
/// hold a provider's error text, goes to the log only.
pub(super) fn subagent_failure(
    definition: &SubagentDefinition,
    call: &ToolCall,
    error: ChatError,
    chat_deadline_passed: bool,
) -> Result<&'static str, ChatError> {
    let message = match &error {
        ChatError::Cancelled | ChatError::Cancellation(_) | ChatError::OutputLimitExceeded => {
            return Err(error);
        }
        ChatError::TimeLimitExceeded { unfinished_calls } if chat_deadline_passed => {
            return Err(ChatError::TimeLimitExceeded {
                unfinished_calls: unfinished_calls
                    .iter()
                    .map(|unfinished| UnfinishedToolCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        job_id: unfinished.job_id.clone(),
                    })
                    .collect(),
            });
        }
        ChatError::TurnLimitExceeded => "subagent reached its turn limit",
        ChatError::TimeLimitExceeded { .. } => "subagent reached its time limit",
        ChatError::Model(_) => "subagent model invocation failed",
        _ => "subagent failed",
    };
    let unfinished_jobs: Vec<&str> = match &error {
        ChatError::TimeLimitExceeded { unfinished_calls } => unfinished_calls
            .iter()
            .map(|unfinished| unfinished.job_id.as_str())
            .collect(),
        _ => Vec::new(),
    };
    tracing::warn!(
        subagent = %definition.name,
        call_id = %call.call_id,
        error = %error,
        ?unfinished_jobs,
        "subagent stopped before answering"
    );
    Ok(message)
}
