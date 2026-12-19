use super::{ChatError, ChatMessage, ChatRequest, ModelOptions, RegisteredTool, Role, ToolCall};
use crate::tool_registry::{
    INVALID_FIXED_ARGUMENTS, INVALID_TOOL_TIMEOUT, valid_fixed_arguments, valid_tool_timeout,
};
use serde_json::{Map, Value};
use std::collections::HashSet;

pub(super) fn sanitize_history(history: Vec<ChatMessage>) -> Result<Vec<ChatMessage>, ChatError> {
    history
        .into_iter()
        .filter(|message| message.role != Role::System)
        .map(|message| {
            if message.tool_execution_requests.is_some()
                || contains_execution_request(&message.content)
                || message
                    .tool_calls
                    .iter()
                    .any(|call| contains_execution_request(&call.arguments))
                || message
                    .tool_results
                    .iter()
                    .any(|result| contains_execution_request(&result.content))
            {
                return Err(ChatError::UnsafeHistory);
            }
            Ok(message)
        })
        .collect()
}

fn contains_execution_request(value: &Value) -> bool {
    match value {
        Value::Object(fields) => {
            fields.contains_key("tool_execution_requests")
                || fields.values().any(contains_execution_request)
        }
        Value::Array(values) => values.iter().any(contains_execution_request),
        _ => false,
    }
}

pub(super) fn validate_registered_tool(tool: &RegisteredTool) -> Result<(), ChatError> {
    if tool.name.trim().is_empty() || tool.description.trim().is_empty() {
        return Err(ChatError::InvalidToolDefinition(
            "tool name and description must be non-empty".to_owned(),
        ));
    }
    if tool.worker_id <= 0 || tool.method.trim().is_empty() {
        return Err(ChatError::InvalidToolDefinition(
            "tool target requires a positive Worker ID and method".to_owned(),
        ));
    }
    if tool.schema_revision.trim().is_empty() {
        return Err(ChatError::InvalidToolDefinition(
            "tool target requires a method schema revision".to_owned(),
        ));
    }
    if !tool.input_schema.is_object() {
        return Err(ChatError::InvalidToolDefinition(
            "tool input schema must be a JSON object".to_owned(),
        ));
    }
    if !valid_tool_timeout(tool.timeout_secs) {
        return Err(ChatError::InvalidToolDefinition(
            INVALID_TOOL_TIMEOUT.to_owned(),
        ));
    }
    if !valid_fixed_arguments(&tool.fixed_arguments) {
        return Err(ChatError::InvalidToolDefinition(
            INVALID_FIXED_ARGUMENTS.to_owned(),
        ));
    }
    if crate::input_schema::offers_fixed_arguments(&tool.input_schema, &tool.fixed_arguments) {
        return Err(ChatError::InvalidToolDefinition(
            "a fixed argument must not be offered to the model".to_owned(),
        ));
    }
    Ok(())
}

/// Rejects a blank ID too: the HTTP API refuses one in a history, so a turn holding it would
/// leave a history the client cannot send back.
pub(super) fn validate_call_id(call_id: &str) -> Result<(), ChatError> {
    if call_id.trim().is_empty() || call_id.len() > 128 {
        Err(ChatError::InvalidCallId)
    } else {
        Ok(())
    }
}

pub(super) fn validate_tool_call_list(calls: &[ToolCall]) -> Result<(), ChatError> {
    let mut ids = HashSet::new();
    for call in calls {
        validate_call_id(&call.call_id)?;
        if call.name.trim().is_empty() {
            return Err(ChatError::InvalidModelToolCalls(
                "tool name must be non-empty".to_owned(),
            ));
        }
        if !ids.insert(call.call_id.as_str()) {
            return Err(ChatError::InvalidModelToolCalls(
                "duplicate call_id in one model response".to_owned(),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_exact_arguments(arguments: &Value, allowed: &[&str]) -> Result<(), String> {
    let object = argument_object(arguments, allowed)?;
    for required in allowed {
        if !object.contains_key(*required) {
            return Err(format!("missing required argument `{required}`"));
        }
    }
    Ok(())
}

/// The arguments of an internal tool, holding no field outside `allowed`.
pub(super) fn argument_object<'a>(
    arguments: &'a Value,
    allowed: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| "tool arguments must be a JSON object".to_owned())?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err("tool arguments contain unsupported fields".to_owned());
    }
    Ok(object)
}

pub(super) fn validate_model_request(request: &ChatRequest) -> Result<(), ChatError> {
    validate_model_parameters(request.llm_worker_id, &request.options)
}

pub(super) fn validate_model_parameters(
    worker_id: i64,
    options: &ModelOptions,
) -> Result<(), ChatError> {
    if worker_id <= 0 {
        return Err(ChatError::InvalidModelSelection);
    }
    if options
        .temperature
        .is_some_and(|temperature| !(0.0..=2.0).contains(&temperature))
        || options
            .top_p
            .is_some_and(|top_p| !(0.0..=1.0).contains(&top_p))
        || options.max_tokens.is_some_and(|max_tokens| max_tokens == 0)
    {
        return Err(ChatError::InvalidModelOptions);
    }
    Ok(())
}
