use super::super::tracing::ollama_helper::OllamaTracingHelper;
use super::conversion::{ResolvedToolResult, ToolCallName, ToolConverter};
use crate::llm::ThinkTagHelper;
use crate::llm::generic_tracing_helper::{self, GenericLLMTracingHelper, StreamingTraceUpdate};
use crate::llm::reasoning::ollama_think_for;
use anyhow::Result;
use app::app::function::function_set::{FunctionSetApp, FunctionSetAppImpl};
use app::app::function::{FunctionApp, FunctionAppImpl};
use command_utils::trace::impls::GenericOtelClient;
use futures::StreamExt;
use futures::stream::BoxStream;
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::ChatRole;
use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::message_content::ToolExecutionRequest;
use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_result::message_content;
use jobworkerp_runner::jobworkerp::runner::llm::llm_runner_settings::OllamaRunnerSettings;
use jobworkerp_runner::jobworkerp::runner::llm::{
    self, LlmChatArgs, LlmChatResult, ToolCallRequest,
};
use ollama_rs::generation::chat::{ChatMessageFinalResponseData, ChatMessageResponse};
use ollama_rs::generation::parameters::{FormatType, JsonStructure, ThinkType};
use ollama_rs::generation::tools::{ToolCall as OllamaToolCall, ToolInfo};
use ollama_rs::{
    Ollama,
    generation::chat::{ChatMessage, MessageRole, request::ChatMessageRequest},
    generation::images::Image as OllamaImage,
    models::ModelOptions,
};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
// use tokio::sync::Mutex;

impl ToolCallName for OllamaToolCall {
    fn tool_name(&self) -> &str {
        &self.function.name
    }
}

// Maximum number of recursive tool call rounds before aborting
const MAX_TOOL_CALL_DEPTH: u32 = 10;

fn final_data_to_usage(
    model: &str,
    data: &ChatMessageFinalResponseData,
) -> llm::llm_chat_result::Usage {
    llm::llm_chat_result::Usage {
        model: model.to_string(),
        prompt_tokens: data.prompt_eval_count.try_into().ok(),
        completion_tokens: data.eval_count.try_into().ok(),
        total_prompt_time_sec: Some((data.prompt_eval_duration as f64 / 1_000_000_000.0) as f32),
        total_completion_time_sec: Some((data.eval_duration as f64 / 1_000_000_000.0) as f32),
    }
}

#[derive(Debug, Clone)]
pub struct OllamaChatService {
    pub function_app: Arc<FunctionAppImpl>,
    pub function_set_app: Arc<FunctionSetAppImpl>,
    pub ollama: Arc<Ollama>,
    pub model: String,
    pub system_prompt: Option<String>,
    pub otel_client: Option<Arc<GenericOtelClient>>,
}

impl OllamaTracingHelper for OllamaChatService {}

impl crate::llm::tracing::LLMTracingHelper for OllamaChatService {
    fn get_otel_client(&self) -> Option<&Arc<GenericOtelClient>> {
        self.otel_client.as_ref()
    }

    fn get_provider_name(&self) -> &str {
        "ollama"
    }

    fn get_default_model(&self) -> String {
        self.model.clone()
    }
}

impl super::super::generic_tracing_helper::GenericLLMTracingHelper for OllamaChatService {
    fn get_otel_client(&self) -> Option<&Arc<GenericOtelClient>> {
        self.otel_client.as_ref()
    }

    fn convert_messages_to_input(
        &self,
        messages: &[impl super::super::generic_tracing_helper::LLMMessage],
    ) -> serde_json::Value {
        use super::super::tracing::ollama_helper::OllamaTracingHelper;
        let ollama_messages: Vec<ChatMessage> = messages
            .iter()
            .map(|m| ChatMessage {
                role: match m.get_role() {
                    "user" => MessageRole::User,
                    "assistant" => MessageRole::Assistant,
                    "system" => MessageRole::System,
                    "tool" => MessageRole::Tool,
                    unknown_role => {
                        tracing::warn!(
                            "Unknown role string '{}', defaulting to User",
                            unknown_role
                        );
                        MessageRole::User
                    }
                },
                content: m.get_content().to_string(),
                tool_calls: vec![],
                images: Some(vec![]),
                thinking: None,
                tool_name: None,
                tool_call_id: None,
            })
            .collect();
        Self::convert_messages_to_input_ollama(&ollama_messages)
    }

    fn get_provider_name(&self) -> &str {
        "ollama"
    }
}

impl ThinkTagHelper for OllamaChatService {}

// TODO set from job.timeout
const DEFAULT_TIMEOUT_SEC: u32 = 300; // Default timeout for Ollama chat requests in seconds

/// Internal result type for chat operations
enum ChatInternalResult {
    /// Final response from LLM (no more tool calls)
    Final(Box<ChatMessageResponse>),
    /// Pending tool calls that need client approval (manual mode)
    PendingTools {
        tool_calls: Vec<ollama_rs::generation::tools::ToolCall>,
    },
}

impl OllamaChatService {
    /// The proto `call_id` is normally the id Ollama issued (see
    /// `call_id_for`); sending it back lets Ollama pair the call with its
    /// tool result.
    fn to_ollama_tool_call(call: &llm::llm_chat_args::message_content::ToolCall) -> OllamaToolCall {
        OllamaToolCall {
            id: (!call.call_id.is_empty()).then(|| call.call_id.clone()),
            function: ollama_rs::generation::tools::ToolCallFunction {
                name: call.fn_name.clone(),
                // Position within a response; Ollama does not read it from requests.
                index: None,
                arguments: ToolConverter::parse_tool_call_arguments(&call.fn_arguments),
            },
        }
    }

    /// Id Ollama assigned to the call; older servers and some models omit it.
    fn issued_id(call: &OllamaToolCall) -> Option<&str> {
        call.id.as_deref().filter(|id| !id.is_empty())
    }

    /// Prefer the id Ollama issued so the client's tool result can be linked
    /// back to the call.
    fn call_id_for(call: &OllamaToolCall) -> String {
        Self::issued_id(call).map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string)
    }

    fn tool_call_requests(calls: &[OllamaToolCall]) -> Vec<ToolCallRequest> {
        calls
            .iter()
            .map(|call| ToolCallRequest {
                call_id: Self::call_id_for(call),
                fn_name: call.function.name.clone(),
                fn_arguments: call.function.arguments.to_string(),
            })
            .collect()
    }

    /// Result of an auto-executed tool call, linked to the call the same way
    /// ollama-rs's own coordinator does.
    fn tool_result_message(call: &OllamaToolCall, content: String) -> ChatMessage {
        let message = ChatMessage::tool(content).with_tool_name(call.function.name.clone());
        match Self::issued_id(call) {
            Some(id) => message.with_tool_call_id(id),
            None => message,
        }
    }

    pub fn new(
        function_app: Arc<FunctionAppImpl>,
        function_set_app: Arc<FunctionSetAppImpl>,
        settings: OllamaRunnerSettings,
    ) -> Result<Self> {
        let ollama = Arc::new(Ollama::try_new(
            settings
                .base_url
                .unwrap_or_else(|| "http://localhost:11434".to_string()),
        )?);

        Ok(Self {
            function_app,
            function_set_app,
            ollama,
            model: settings.model,
            system_prompt: settings.system_prompt,
            otel_client: Some(Arc::new(GenericOtelClient::new("ollama.chat_service"))),
        })
    }

    pub fn with_otel_client(mut self, client: Arc<GenericOtelClient>) -> Self {
        self.otel_client = Some(client);
        self
    }

    fn create_chat_options(args: &LlmChatArgs) -> ModelOptions {
        let mut options = ModelOptions::default();
        if let Some(opts) = args.options.as_ref() {
            if let Some(max_tokens) = opts.max_tokens {
                options = options.num_predict(max_tokens);
            } else {
                options = options.num_predict(-2);
            }
            if let Some(temperature) = opts.temperature {
                options = options.temperature(temperature);
            }
            if let Some(top_p) = opts.top_p {
                options = options.top_p(top_p);
            }
            if let Some(repeat_penalty) = opts.repeat_penalty {
                options = options.repeat_penalty(repeat_penalty);
            }
            if let Some(repeat_last_n) = opts.repeat_last_n {
                options = options.repeat_last_n(repeat_last_n);
            }
            if let Some(seed) = opts.seed {
                options = options.seed(seed);
            }
        }
        options
    }

    fn role_to_enum(role: ChatRole) -> MessageRole {
        match role {
            ChatRole::System => MessageRole::System,
            ChatRole::User => MessageRole::User,
            ChatRole::Assistant => MessageRole::Assistant,
            ChatRole::Tool => MessageRole::Tool,
            _ => {
                tracing::warn!("Unknown ChatRole {:?}, defaulting to User", role);
                MessageRole::User
            }
        }
    }

    fn apply_system_prompt(messages: &mut Vec<ChatMessage>, configured_prompt: Option<&str>) {
        let Some(configured_prompt) = configured_prompt else {
            return;
        };
        let request_prompts = messages
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>();
        let merged_prompt = ToolConverter::merge_system_prompts(configured_prompt, request_prompts);
        messages.retain(|message| message.role != MessageRole::System);
        messages.insert(0, ChatMessage::new(MessageRole::System, merged_prompt));
    }

    async fn function_list(
        &self,
        args: &LlmChatArgs,
    ) -> Result<(Vec<ToolInfo>, std::collections::HashSet<String>)> {
        ToolConverter::validate_client_tools_exclusive(args)?;
        let mut auto_select_names = std::collections::HashSet::new();

        if let Some(function_options) = &args.function_options {
            if let Some(json) = function_options
                .client_tools_json
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                return Ok((
                    ToolConverter::parse_client_tools_json_ollama(json)?,
                    auto_select_names,
                ));
            }
            if function_options.use_function_calling {
                if let Some(set_name) = function_options.function_set_name.as_ref() {
                    tracing::debug!("Use functions by set: {}", set_name);
                    match self.function_set_app.find_functions_by_set(set_name).await {
                        Ok(functions) => {
                            tracing::debug!("Functions found: {}", functions.len());
                            let converted =
                                ToolConverter::convert_functions_to_ollama_tools(functions);
                            Ok((converted, auto_select_names))
                        }
                        Err(e) => {
                            tracing::error!("Error finding functions by set: {}", e);
                            Err(e)
                        }
                    }
                } else if function_options.auto_select_function_set.unwrap_or(false) {
                    // Auto-select mode: inject FunctionSet pseudo-tools
                    match self.function_set_app.find_function_set_all_list(None).await {
                        Ok(function_sets) => {
                            let mut selector_tools = Vec::new();
                            for fs in &function_sets {
                                if let Some(data) = &fs.data {
                                    let tool_summaries =
                                        self.get_tool_summaries_for_set(&data.name).await;
                                    if let Some(tool) =
                                        ToolConverter::convert_function_set_to_selector_tool(
                                            &data.name,
                                            &data.description,
                                            &tool_summaries,
                                        )
                                    {
                                        auto_select_names.insert(tool.name.to_string());
                                        selector_tools.push(tool);
                                    }
                                }
                            }
                            Ok((
                                ToolConverter::convert_function_set_selector_tools_to_ollama(
                                    &selector_tools,
                                ),
                                auto_select_names,
                            ))
                        }
                        Err(e) => {
                            tracing::error!("Error finding function sets for auto-select: {}", e);
                            Err(e)
                        }
                    }
                } else {
                    tracing::debug!(
                        "Use all functions from {}",
                        if function_options.use_runners_as_function()
                            && function_options.use_workers_as_function()
                        {
                            "all"
                        } else if function_options.use_workers_as_function() {
                            "workers"
                        } else if function_options.use_runners_as_function() {
                            "runners"
                        } else {
                            "none"
                        }
                    );
                    match self
                        .function_app
                        .find_functions(
                            !function_options.use_runners_as_function(),
                            !function_options.use_workers_as_function(),
                        )
                        .await
                    {
                        Ok(functions) => {
                            tracing::debug!("Functions found: {}", functions.len());
                            let converted =
                                ToolConverter::convert_functions_to_ollama_tools(functions);
                            tracing::debug!(
                                "Converted functions: {:?}",
                                converted
                                    .iter()
                                    .map(|f| f.function.name.as_str())
                                    .collect::<Vec<&str>>()
                            );
                            Ok((converted, auto_select_names))
                        }
                        Err(e) => {
                            tracing::error!("Error finding functions: {}", e);
                            Err(e)
                        }
                    }
                }
            } else {
                Ok((vec![], auto_select_names))
            }
        } else {
            Ok((vec![], auto_select_names))
        }
    }

    async fn get_tool_summaries_for_set(&self, set_name: &str) -> Vec<(String, String)> {
        match self.function_set_app.find_functions_by_set(set_name).await {
            Ok(specs) => ToolConverter::get_tool_summaries(&specs),
            Err(e) => {
                tracing::warn!("Failed to get tool summaries for set '{}': {}", set_name, e);
                vec![]
            }
        }
    }

    /// Expand resolved tool results into ollama-rs `ChatMessage`s. Each
    /// result becomes its own message because an Ollama tool message carries
    /// exactly one result, linked to its call by `tool_call_id` and
    /// `tool_name`.
    fn expand_tool_results_into(
        out: &mut Vec<ChatMessage>,
        role: &MessageRole,
        results: &[ResolvedToolResult],
    ) {
        out.extend(results.iter().map(|r| {
            ChatMessage::new(role.clone(), r.display_content().into_owned())
                .with_tool_name(r.fn_name.clone())
                .with_tool_call_id(r.call_id.clone())
        }));
    }

    /// Ollama messages hold one text and a tool-call list, so ordered parts are
    /// flattened into both.
    fn flatten_parts(
        parts: &[llm::llm_chat_args::MessageContent],
    ) -> (String, Vec<OllamaToolCall>) {
        let mut text = String::new();
        let mut tool_calls = Vec::new();
        for part in parts {
            match part.content.as_ref() {
                Some(llm::llm_chat_args::message_content::Content::Text(value)) => {
                    text.push_str(value);
                }
                Some(llm::llm_chat_args::message_content::Content::ToolCalls(calls)) => {
                    tool_calls.extend(calls.calls.iter().map(Self::to_ollama_tool_call));
                }
                // validate_message_parts admits only text and tool calls in parts.
                _ => {}
            }
        }
        (text, tool_calls)
    }

    async fn convert_messages(args: &LlmChatArgs) -> Vec<ChatMessage> {
        use llm::llm_chat_args::chat_message::Body;

        let mut messages = Vec::with_capacity(args.messages.len());
        for (idx, m) in args.messages.iter().enumerate() {
            let role = Self::role_to_enum(m.role());

            // ToolResults expand 1:N (one proto message → one tool-role
            // ollama message per result); all other content variants are 1:1.
            if let Some(Body::Content(content)) = &m.body
                && let Some(llm::llm_chat_args::message_content::Content::ToolResults(tr)) =
                    &content.content
            {
                if let Some(resolved) =
                    ToolConverter::resolve_validated_tool_results(&args.messages[..idx], tr)
                {
                    Self::expand_tool_results_into(&mut messages, &role, &resolved);
                }
                continue;
            }

            let (content, images, tool_calls) = match &m.body {
                Some(Body::Parts(parts)) => {
                    let (text, calls) = Self::flatten_parts(&parts.items);
                    (text, vec![], calls)
                }
                Some(Body::Content(content)) => match &content.content {
                    Some(llm::llm_chat_args::message_content::Content::Text(t)) => {
                        (t.clone(), vec![], vec![])
                    }
                    Some(llm::llm_chat_args::message_content::Content::Image(image)) => {
                        match Self::convert_proto_image_to_ollama(image).await {
                            Some(ollama_image) => (String::new(), vec![ollama_image], vec![]),
                            None => {
                                tracing::warn!("Failed to convert image, skipping");
                                (String::new(), vec![], vec![])
                            }
                        }
                    }
                    Some(llm::llm_chat_args::message_content::Content::ToolCalls(tc)) => {
                        let calls = tc.calls.iter().map(Self::to_ollama_tool_call).collect();
                        (String::new(), vec![], calls)
                    }
                    _ => (String::new(), vec![], vec![]),
                },
                None => (String::new(), vec![], vec![]),
            };
            messages.push(ChatMessage {
                role,
                content,
                tool_calls,
                images: if images.is_empty() {
                    None
                } else {
                    Some(images)
                },
                thinking: None,
                tool_name: None,
                tool_call_id: None,
            });
        }
        messages
    }

    /// Convert proto Image to ollama_rs Image (base64 string)
    async fn convert_proto_image_to_ollama(
        image: &llm::llm_chat_args::message_content::Image,
    ) -> Option<OllamaImage> {
        let source = image.source.as_ref()?;
        if !source.base64.is_empty() {
            return Some(OllamaImage::from_base64(&source.base64));
        }
        if !source.url.is_empty() {
            // Ollama only accepts base64, so fetch the image from URL and encode
            // TODO adhoc reqwest get(set timeout, )
            match reqwest::get(&source.url).await {
                Ok(response) => match response.bytes().await {
                    Ok(bytes) => {
                        use base64::Engine;
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        Some(OllamaImage::from_base64(b64))
                    }
                    Err(e) => {
                        tracing::error!(
                            "Failed to read image bytes from URL {}: {}",
                            source.url,
                            e
                        );
                        None
                    }
                },
                Err(e) => {
                    tracing::error!("Failed to fetch image from URL {}: {}", source.url, e);
                    None
                }
            }
        } else {
            tracing::warn!("Image has no base64 or URL source");
            None
        }
    }

    pub async fn request_chat(
        &self,
        args: LlmChatArgs,
        cx: opentelemetry::Context,
        metadata: HashMap<String, String>,
    ) -> Result<LlmChatResult> {
        let metadata = Arc::new(metadata);

        ToolConverter::validate_chat_args(&args)?;

        // Check for tool execution requests in messages (manual mode)
        if let Some(tool_exec_requests) = ToolConverter::extract_tool_execution_requests(&args) {
            return self
                .handle_tool_execution(args, tool_exec_requests, cx, metadata)
                .await;
        }

        // Determine if auto-calling is enabled (default: false = manual mode)
        let is_auto_calling = ToolConverter::effective_is_auto_calling(&args);

        let options = Self::create_chat_options(&args);
        let model = args.model.clone().unwrap_or_else(|| self.model.clone());
        let mut messages = Self::convert_messages(&args).await;
        Self::apply_system_prompt(&mut messages, self.system_prompt.as_deref());

        let (tools_vec, auto_select_names) = self.function_list(&args).await?;
        let is_auto_select = !auto_select_names.is_empty();
        let original_args = if is_auto_select {
            Some(args.clone())
        } else {
            None
        };
        let tools = Arc::new(tools_vec);
        let messages = Arc::new(Mutex::new(messages));
        let think = ollama_think_for(args.options.as_ref())?;

        // For auto-select, force manual mode for the 1st call to intercept the tool call
        let effective_auto_calling = !is_auto_select && is_auto_calling;

        let res = Self::request_chat_internal_with_tracing(
            Arc::new(self.clone()),
            model,
            options,
            messages,
            tools,
            Some(cx.clone()),
            metadata.clone(),
            args.json_schema,
            effective_auto_calling,
            think,
            0,
        )
        .await?;

        // Handle the result based on whether it contains pending tool calls
        match res {
            ChatInternalResult::Final(response) => {
                // Use ollama-rs thinking field if available, otherwise fall back to tag parsing
                let (content_text, reasoning) =
                    if let Some(thinking) = response.message.thinking.clone() {
                        // ollama-rs provides thinking separately
                        (response.message.content.clone(), Some(thinking))
                    } else {
                        // Fall back to manual tag parsing for older versions
                        Self::divide_think_tag(response.message.content.clone())
                    };

                Ok(LlmChatResult {
                    content: Some(llm::llm_chat_result::MessageContent {
                        content: Some(message_content::Content::Text(content_text)),
                    }),
                    reasoning_content: reasoning,
                    done: true,
                    usage: response
                        .final_data
                        .as_ref()
                        .map(|d| final_data_to_usage(&response.model, d)),
                    pending_tool_calls: None,
                    requires_tool_execution: None,
                    tool_execution_results: vec![],
                    tool_execution_started: None,
                })
            }
            ChatInternalResult::PendingTools { tool_calls } => {
                if is_auto_select {
                    let result = ToolConverter::evaluate_auto_select(
                        &tool_calls,
                        &auto_select_names,
                        original_args
                            .expect("original_args must be Some when is_auto_select is true"),
                        "",
                    )?;
                    return Box::pin(self.request_chat(
                        result.second_args,
                        cx,
                        (*metadata).clone(),
                    ))
                    .await;
                }

                // Return tool calls for client approval (manual mode)
                Ok(ToolConverter::pending_tool_calls_result(
                    Self::tool_call_requests(&tool_calls),
                ))
            }
        }
    }

    /// Handle tool execution requests from client (manual mode)
    async fn handle_tool_execution(
        &self,
        mut args: LlmChatArgs,
        requests: Vec<ToolExecutionRequest>,
        cx: opentelemetry::Context,
        metadata: Arc<HashMap<String, String>>,
    ) -> Result<LlmChatResult> {
        // Execute each requested tool
        for req in &requests {
            if ToolConverter::skip_selector_tool_execution(req, &mut args.messages) {
                continue;
            }

            let arguments: Option<serde_json::Map<String, serde_json::Value>> =
                serde_json::from_str(&req.fn_arguments).ok();

            // Execute tool via call_function_for_llm:
            //   1. Find RunnerWithSchema by fn_name
            //   2. Encode arguments based on Runner definition
            //   3. Create Worker and enqueue job
            //   4. Get job execution result
            let result = self
                .function_app
                .call_function_for_llm(
                    metadata.clone(),
                    &req.fn_name,
                    arguments,
                    DEFAULT_TIMEOUT_SEC,
                )
                .await;

            let tool_result = match result {
                Ok(value) => value.to_string(),
                Err(e) => format!("Error: {}", e),
            };

            // Replace tool_execution_requests TOOL message with text result
            ToolConverter::replace_tool_execution_with_result(
                &mut args.messages,
                &req.call_id,
                &tool_result,
            );
        }

        // Continue chat with updated messages (tool results added)
        Box::pin(self.request_chat(args, cx, (*metadata).clone())).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn request_chat_internal_with_tracing(
        self: Arc<Self>,
        model: String,
        options: ModelOptions,
        messages: Arc<Mutex<Vec<ChatMessage>>>,
        tools: Arc<Vec<ToolInfo>>,
        parent_context: Option<opentelemetry::Context>,
        metadata: Arc<HashMap<String, String>>,
        json_schema: Option<String>,
        is_auto_calling: bool,
        think: Option<ThinkType>,
        tool_call_depth: u32,
    ) -> Result<ChatInternalResult> {
        if tool_call_depth >= MAX_TOOL_CALL_DEPTH {
            return Err(anyhow::anyhow!(
                "Maximum tool call depth ({MAX_TOOL_CALL_DEPTH}) exceeded. Aborting to prevent infinite recursion."
            ));
        }
        let mut req = ChatMessageRequest::new(model.clone(), messages.lock().await.clone());
        req = req.options(options.clone());
        if let Some(t) = think.clone() {
            req = req.think(t);
        }

        let mut schema_applied = false;
        if let Some(ref schema_str) = json_schema {
            match serde_json::from_str(schema_str) {
                Ok(schema) => {
                    let format =
                        FormatType::StructuredJson(Box::new(JsonStructure::new_for_schema(schema)));
                    req = req.format(format);
                    schema_applied = true;
                    tracing::debug!("Applied JSON schema format: {}", schema_str);
                }
                Err(e) => {
                    tracing::warn!("Invalid JSON schema, ignoring format: {}", e);
                }
            }
        }

        if tools.is_empty() {
            tracing::debug!("No tools found");
        } else {
            tracing::debug!("Tools found: {:#?}", &tools);
            req = req.tools((*tools).clone());
        }

        let ollama_clone = self.ollama.clone();
        let json_schema_clone = json_schema.clone();
        let model_clone = model.clone();
        let tools_clone = tools.clone();

        // closure of Execute chat API call
        let chat_api_action = async move {
            tracing::debug!(
                "Sending Ollama chat request: model={}, tools_count={}, schema_applied={}",
                model_clone,
                tools_clone.len(),
                schema_applied
            );
            let result = ollama_clone.send_chat_messages(req).await.map_err(|e| {
                // Detailed error analysis for Reqwest errors
                let error_details = if e.to_string().contains("Connection refused") {
                    "Ollama server connection refused. Check if Ollama is running and accessible."
                } else if e.to_string().contains("timeout") {
                    "Ollama request timeout. Consider increasing timeout or checking server load."
                } else if e.to_string().contains("invalid JSON schema") {
                    "Invalid JSON schema format. Check if the schema is compatible with Ollama."
                } else {
                    "Unknown Ollama API error"
                };

                let schema_info = if let Some(ref schema_str) = json_schema_clone {
                    format!("schema_size: {}", schema_str.len())
                } else {
                    "no_schema".to_string()
                };

                let context_info = format!(
                    "model: {}, tools: {}, {}",
                    model_clone,
                    tools_clone.len(),
                    schema_info
                );

                tracing::error!(
                    "Ollama chat API error - {}: {:?} [{}]",
                    error_details,
                    e,
                    context_info
                );
                JobWorkerError::OtherError(format!(
                    "Chat API error: {error_details} ({e:?}) [{context_info}]"
                ))
            });

            match &result {
                Ok(_) => tracing::debug!("Ollama chat request successful"),
                Err(e) => tracing::error!("Ollama chat request failed: {:?}", e),
            }

            result
        };

        // Execute chat API call using generic_tracing_helper approach
        let (res, current_context) = if GenericLLMTracingHelper::get_otel_client(&*self).is_some() {
            let messages_locked = messages.lock().await;
            let input_messages = Self::convert_messages_to_input_ollama(&messages_locked);
            let model_parameters = Self::convert_model_options_to_parameters_ollama(&options);

            let span_attributes = self.create_chat_completion_span_attributes(
                &model,
                input_messages,
                Some(&model_parameters),
                &tools,
                &metadata,
            );

            let parent_ctx = parent_context.unwrap_or_else(opentelemetry::Context::current);

            // Execute chat API call with generic tracing
            GenericLLMTracingHelper::with_chat_response_tracing(
                &*self,
                &metadata,
                Some(parent_ctx),
                span_attributes,
                chat_api_action,
            )
            .await?
        } else {
            let result = chat_api_action.await?;
            let context = parent_context.unwrap_or_else(opentelemetry::Context::current);
            (result, context)
        };

        tracing::debug!("Ollama chat response: {:#?}", &res);

        if res.message.tool_calls.is_empty() {
            tracing::debug!("No tool calls in response");
            Ok(ChatInternalResult::Final(Box::new(res)))
        } else {
            tracing::debug!("Tool calls in response: {:#?}", &res.message.tool_calls);

            // Check if auto-calling is enabled
            if !is_auto_calling {
                // Manual mode: return tool calls for client approval
                tracing::debug!("Manual mode: returning tool calls for client approval");
                return Ok(ChatInternalResult::PendingTools {
                    tool_calls: res.message.tool_calls.clone(),
                });
            }

            // Auto mode: process tool calls automatically
            // Filter out selector pseudo-tools to prevent infinite loops —
            // LLM may hallucinate selector tool calls from conversation history
            let tool_calls = ToolConverter::filter_selector_tools(res.message.tool_calls.clone());

            // If only selector tools were called, treat as text response or error
            if tool_calls.is_empty() {
                tracing::warn!(
                    "All tool calls were selector pseudo-tools, treating as final response"
                );
                return Ok(ChatInternalResult::Final(Box::new(res)));
            }

            // Add assistant message with filtered tool calls to conversation history
            let mut filtered_message = res.message.clone();
            filtered_message.tool_calls = tool_calls.clone();
            messages.lock().await.push(filtered_message);

            // Process tool calls and get updated context for each tool call
            let mut updated_context = current_context;
            if GenericLLMTracingHelper::get_otel_client(&*self).is_some() {
                // Process tool calls with tracing using current context as parent
                updated_context = self
                    .process_tool_calls_with_tracing(
                        messages.clone(),
                        &tool_calls,
                        Some(updated_context),
                        metadata.clone(),
                    )
                    .await?;
            } else {
                self.process_tool_calls_without_tracing(
                    messages.clone(),
                    &tool_calls,
                    metadata.clone(),
                )
                .await?;
                // Keep current context unchanged when not tracing
                // updated_context = current_context;
            }

            // Recursive call with updated context from tool execution
            tracing::debug!(
                "Recursing into request_chat_internal_with_tracing after tool execution"
            );
            Box::pin(self.request_chat_internal_with_tracing(
                model,
                options,
                messages,
                tools,
                Some(updated_context),
                metadata,
                None, // json_schema is not used in recursive calls to avoid conflicts
                is_auto_calling,
                think,
                tool_call_depth + 1,
            ))
            .await
        }
    }

    async fn process_tool_calls_with_tracing(
        &self,
        messages: Arc<Mutex<Vec<ChatMessage>>>,
        tool_calls: &[ollama_rs::generation::tools::ToolCall],
        parent_context: Option<opentelemetry::Context>,
        metadata: Arc<HashMap<String, String>>,
    ) -> Result<opentelemetry::Context> {
        if parent_context.is_none() && GenericLLMTracingHelper::get_otel_client(self).is_some() {
            tracing::warn!("No parent context provided for tool calls, using current context");
        }
        let mut current_context = parent_context.unwrap_or_else(opentelemetry::Context::current);

        for call in tool_calls.iter() {
            tracing::debug!("Tool call: {:?}", call.function);
            tracing::debug!("Tool arguments: {:?}", call.function.arguments);
            tracing::debug!(
                "Tool arguments as object: {:?}",
                call.function.arguments.as_object()
            );

            // Clone necessary data to avoid lifetime issues
            let function_name = call.function.name.clone();
            let arguments = call.function.arguments.clone();
            let function_app = self.function_app.clone();

            let metadata_clone = metadata.clone();
            let tool_action = async move {
                // Handle empty or null arguments by providing an empty object
                let arguments_obj = arguments.as_object().cloned().unwrap_or_else(|| {
                    tracing::debug!("Tool call has null arguments, using empty object");
                    serde_json::Map::new()
                });

                // Execute tool and convert any error to a string result for LLM to handle
                let result = function_app
                    .call_function_for_llm(
                        metadata_clone,
                        &function_name,
                        Some(arguments_obj),
                        DEFAULT_TIMEOUT_SEC,
                    )
                    .await;

                let tool_result = match result {
                    Ok(success_result) => success_result,
                    Err(error) => serde_json::Value::String(format!(
                        "Error executing tool '{function_name}': {error}"
                    )),
                };

                Ok(tool_result) // Always return Ok so processing continues
            };

            // Execute individual tool call as child span and get updated context
            let tool_attributes = self.create_tool_call_span_from_call(call, &metadata);

            // Execute tool call with response tracing and get both result and updated context
            let (tool_result, updated_context) = OllamaTracingHelper::with_tool_response_tracing(
                self,
                &metadata,
                current_context,
                tool_attributes,
                call,
                tool_action,
            )
            .await?;

            tracing::debug!("Tool response: {}", &tool_result);
            messages
                .lock()
                .await
                .push(Self::tool_result_message(call, tool_result.to_string()));

            // Update context for next tool call
            current_context = updated_context;
        }
        Ok(current_context)
    }

    async fn process_tool_calls_without_tracing(
        &self,
        messages: Arc<Mutex<Vec<ChatMessage>>>,
        tool_calls: &[ollama_rs::generation::tools::ToolCall],
        metadata: Arc<HashMap<String, String>>,
    ) -> Result<()> {
        for call in tool_calls {
            tracing::debug!("Tool call: {:?}", call.function);
            tracing::debug!("Tool arguments: {:?}", call.function.arguments);
            tracing::debug!(
                "Tool arguments as object: {:?}",
                call.function.arguments.as_object()
            );

            // Handle empty or null arguments by providing an empty object
            let arguments_obj = call
                .function
                .arguments
                .as_object()
                .cloned()
                .unwrap_or_else(|| {
                    tracing::debug!("Tool call has null arguments, using empty object");
                    serde_json::Map::new()
                });

            // Execute tool and convert any error to a string result for LLM to handle
            let result = self
                .function_app
                .call_function_for_llm(
                    metadata.clone(),
                    call.function.name.as_str(),
                    Some(arguments_obj),
                    DEFAULT_TIMEOUT_SEC,
                )
                .await;

            let tool_result = match result {
                Ok(success_result) => {
                    tracing::debug!("Tool execution succeeded: {}", &success_result);
                    success_result
                }
                Err(error) => {
                    tracing::info!(
                        "Tool execution failed for: {}, error: {}",
                        call.function.name,
                        error
                    );
                    serde_json::Value::String(format!(
                        "Error executing tool '{}': {}",
                        call.function.name, error
                    ))
                }
            };

            tracing::debug!("Tool response: {}", &tool_result);
            messages
                .lock()
                .await
                .push(Self::tool_result_message(call, tool_result.to_string()));
        }
        Ok(())
    }

    /// Streaming chat with tool call support (manual mode with ToolExecutionRequests)
    ///
    /// Flow:
    /// 1. First request: LLM may return pending_tool_calls
    /// 2. Client sends ToolExecutionRequests to execute tools
    /// 3. Server executes tools, yields results, then continues LLM conversation
    pub async fn request_stream_chat(
        self: Arc<Self>,
        args: LlmChatArgs,
        metadata: HashMap<String, String>,
        parent_context: Option<opentelemetry::Context>,
    ) -> Result<BoxStream<'static, LlmChatResult>> {
        ToolConverter::validate_chat_args(&args)?;

        // Check for tool execution requests first (highest priority, manual mode continuation)
        let metadata_arc = Arc::new(metadata);
        if let Some(tool_exec_requests) = ToolConverter::extract_tool_execution_requests(&args) {
            return self
                .handle_tool_execution_stream(
                    args,
                    tool_exec_requests,
                    metadata_arc,
                    parent_context,
                )
                .await;
        }

        let is_auto_select = args
            .function_options
            .as_ref()
            .is_some_and(|fo| fo.auto_select_function_set.unwrap_or(false));

        // auto_select_function_set: Phase 1 (non-streaming) selects FunctionSet, Phase 2 streams
        if is_auto_select {
            let (tools_vec, auto_select_names) = self.function_list(&args).await?;
            if auto_select_names.is_empty() {
                tracing::warn!(
                    "auto_select_function_set is true but no selector tools available, falling back to normal streaming"
                );
                return self
                    .create_streaming_chat(args, metadata_arc, parent_context)
                    .await;
            }
            let original_args = args.clone();

            let options = Self::create_chat_options(&args);
            let model = args.model.clone().unwrap_or_else(|| self.model.clone());
            let mut converted_messages = Self::convert_messages(&args).await;
            Self::apply_system_prompt(&mut converted_messages, self.system_prompt.as_deref());
            let messages = Arc::new(Mutex::new(converted_messages));

            let tools = Arc::new(tools_vec);
            let think = ollama_think_for(args.options.as_ref())?;
            let res = Self::request_chat_internal_with_tracing(
                self.clone(),
                model,
                options,
                messages,
                tools,
                parent_context.clone(),
                metadata_arc.clone(),
                args.json_schema.clone(),
                false, // manual mode to intercept selector tool call
                think,
                0,
            )
            .await?;

            match res {
                ChatInternalResult::PendingTools { tool_calls } => {
                    let result = ToolConverter::evaluate_auto_select(
                        &tool_calls,
                        &auto_select_names,
                        original_args,
                        " (stream)",
                    )?;
                    return Box::pin(self.request_stream_chat(
                        result.second_args,
                        (*metadata_arc).clone(),
                        parent_context,
                    ))
                    .await;
                }
                ChatInternalResult::Final(response) => {
                    // LLM responded with text instead of calling a selector tool
                    // (e.g. casual conversation). Return the text as a stream.
                    tracing::debug!(
                        "Auto-select (stream): LLM responded with text instead of tool call, returning as stream"
                    );
                    let (content_text, reasoning) =
                        if let Some(thinking) = response.message.thinking.clone() {
                            (response.message.content.clone(), Some(thinking))
                        } else {
                            Self::divide_think_tag(response.message.content.clone())
                        };
                    let usage = response
                        .final_data
                        .as_ref()
                        .map(|d| final_data_to_usage(&response.model, d));
                    let stream = async_stream::stream! {
                        yield LlmChatResult {
                            content: Some(llm::llm_chat_result::MessageContent {
                                content: Some(message_content::Content::Text(content_text)),
                            }),
                            reasoning_content: reasoning,
                            done: true,
                            usage,
                            pending_tool_calls: None,
                            requires_tool_execution: None,
                            tool_execution_results: vec![],
                            tool_execution_started: None,
                        };
                    };
                    return Ok(Box::pin(stream));
                }
            }
        }

        // Normal streaming flow (first request or no tool execution)
        self.create_streaming_chat(args, metadata_arc, parent_context)
            .await
    }

    /// Wrapper method for non-Arc callers (backward compatibility)
    pub async fn request_stream_chat_ref(
        &self,
        args: LlmChatArgs,
        metadata: HashMap<String, String>,
        parent_context: Option<opentelemetry::Context>,
    ) -> Result<BoxStream<'static, LlmChatResult>> {
        // Clone self into Arc for internal use
        let self_arc = Arc::new(self.clone());
        self_arc
            .request_stream_chat(args, metadata, parent_context)
            .await
    }

    /// Handle tool execution requests and continue LLM conversation in streaming mode
    async fn handle_tool_execution_stream(
        self: Arc<Self>,
        args: LlmChatArgs,
        requests: Vec<ToolExecutionRequest>,
        metadata: Arc<HashMap<String, String>>,
        parent_context: Option<opentelemetry::Context>,
    ) -> Result<BoxStream<'static, LlmChatResult>> {
        use jobworkerp_runner::jobworkerp::runner::llm::{
            ToolExecutionResult, ToolExecutionStarted,
        };

        let self_clone = self.clone();
        let args_clone = args.clone();
        let requests_clone = requests.clone();
        let metadata_clone = metadata.clone();
        let parent_context_clone = parent_context.clone();

        let stream = async_stream::stream! {
            let mut updated_args = args_clone;
            let mut tool_results_cache: Vec<(String, String, bool)> = Vec::new();

            tracing::debug!("handle_tool_execution_stream: starting Phase 1 with {} tool requests", requests_clone.len());

            // Phase 1: Execute tools with 2-stage split (enqueue → yield started → await → yield result)
            for req in &requests_clone {
                if ToolConverter::skip_selector_tool_execution(req, &mut updated_args.messages) {
                    continue;
                }

                let arguments: Option<serde_json::Map<String, serde_json::Value>> =
                    serde_json::from_str(&req.fn_arguments).ok();

                tracing::debug!("Executing tool: {} with args: {:?}", req.fn_name, arguments);

                // Open a tool-call span (child of the streaming generation span) so wall-clock
                // duration is captured even though the tool runs inside the async stream.
                let arg_value = arguments
                    .as_ref()
                    .map(|m| serde_json::Value::Object(m.clone()))
                    .unwrap_or(serde_json::Value::Null);
                let tool_span = self_clone.open_tool_span(
                    &req.fn_name,
                    arg_value,
                    &metadata_clone,
                    parent_context_clone.clone(),
                );

                // Phase A: Enqueue and get job_id immediately
                let enqueued = self_clone
                    .function_app
                    .enqueue_function_for_llm(
                        metadata_clone.clone(),
                        &req.fn_name,
                        arguments,
                        DEFAULT_TIMEOUT_SEC,
                    )
                    .await;

                let (tool_result, success, job_id_opt) = match enqueued {
                    Ok(enq) => {
                        // Yield ToolExecutionStarted for streaming runners
                        if enq.is_streaming {
                            yield LlmChatResult {
                                tool_execution_started: Some(ToolExecutionStarted {
                                    call_id: req.call_id.clone(),
                                    fn_name: req.fn_name.clone(),
                                    job_id: enq.job_id.value,
                                    fn_arguments: req.fn_arguments.clone(),
                                }),
                                ..Default::default()
                            };
                        }

                        let job_id_val = enq.job_id.value;

                        // Phase B: Await result
                        let result = self_clone.function_app.await_enqueued_function(enq).await;

                        match result {
                            Ok(value) => (value.to_string(), true, Some(job_id_val)),
                            Err(e) => (format!("Error: {}", e), false, Some(job_id_val)),
                        }
                    }
                    Err(e) => {
                        tracing::error!("Failed to enqueue tool {}: {}", req.fn_name, e);
                        (format!("Error: {}", e), false, None)
                    }
                };

                tracing::debug!("Tool {} result: {}", req.fn_name, tool_result);

                generic_tracing_helper::finish_tool_span(tool_span, &tool_result, success);

                // Cache result for Phase 2
                tool_results_cache.push((req.call_id.clone(), tool_result.clone(), success));

                // Yield tool execution result with job_id
                yield LlmChatResult {
                    tool_execution_results: vec![ToolExecutionResult {
                        call_id: req.call_id.clone(),
                        fn_name: req.fn_name.clone(),
                        result: tool_result.clone(),
                        error: if success { None } else { Some(tool_result.clone()) },
                        success,
                        job_id: job_id_opt,
                    }],
                    ..Default::default()
                };
            }

            // Phase 2: Update args with cached tool results
            tracing::debug!("handle_tool_execution_stream: Phase 2 — updating args with {} tool results", tool_results_cache.len());
            for (call_id, tool_result, _success) in &tool_results_cache {
                ToolConverter::replace_tool_execution_with_result(
                    &mut updated_args.messages,
                    call_id,
                    tool_result,
                );
            }

            // Phase 3: Continue with LLM streaming using updated args
            tracing::debug!("handle_tool_execution_stream: Phase 3 — creating continuation stream");
            match self_clone.clone().create_streaming_chat(updated_args, metadata_clone.clone(), parent_context.clone()).await {
                Ok(mut continuation_stream) => {
                    tracing::debug!("handle_tool_execution_stream: Phase 3 — continuation stream created, forwarding chunks");
                    let mut chunk_count = 0u64;
                    while let Some(chunk) = continuation_stream.next().await {
                        chunk_count += 1;
                        yield chunk;
                    }
                    tracing::debug!("handle_tool_execution_stream: Phase 3 — forwarded {} chunks", chunk_count);
                }
                Err(e) => {
                    tracing::error!("handle_tool_execution_stream: Phase 3 — failed to create continuation stream: {}", e);
                }
            }
        };

        Ok(Box::pin(stream))
    }

    /// Create the base streaming chat (without tool execution request handling)
    async fn create_streaming_chat(
        self: Arc<Self>,
        args: LlmChatArgs,
        metadata: Arc<HashMap<String, String>>,
        parent_context: Option<opentelemetry::Context>,
    ) -> Result<BoxStream<'static, LlmChatResult>> {
        let (tools, _auto_select_names) = self.function_list(&args).await?;
        let filter_selector_tools = args
            .function_options
            .as_ref()
            .is_some_and(|options| options.auto_select_function_set.unwrap_or(false));

        let options = Self::create_chat_options(&args);
        let model_name = args.model.clone().unwrap_or_else(|| self.model.clone());
        let mut messages = Self::convert_messages(&args).await;
        Self::apply_system_prompt(&mut messages, self.system_prompt.as_deref());

        // Build span attributes for the streaming generation BEFORE consuming `messages`
        // and `options` into the ollama request. The wrapper helper is a no-op when no
        // otel client is configured, so this is safe in test/non-otel environments.
        let span_attributes = if GenericLLMTracingHelper::get_otel_client(&*self).is_some() {
            let input_messages = Self::convert_messages_to_input_ollama(&messages);
            let model_parameters = Self::convert_model_options_to_parameters_ollama(&options);
            Some(self.create_chat_completion_span_attributes(
                &model_name,
                input_messages,
                Some(&model_parameters),
                &tools,
                metadata.as_ref(),
            ))
        } else {
            None
        };

        let mut req = ChatMessageRequest::new(model_name.clone(), messages);
        req = req.options(options);
        if let Some(t) = ollama_think_for(args.options.as_ref())? {
            req = req.think(t);
        }

        // Add tools to request if available
        if !tools.is_empty() {
            req = req.tools(tools);
        }

        let ollama = self.ollama.clone();

        // Use async_stream for stateful stream processing
        let stream = async_stream::stream! {
            let mut accumulated_tool_calls: Vec<OllamaToolCall> = Vec::new();

            // Create base stream with tools
            let base_stream_result = ollama
                .send_chat_messages_stream(req)
                .await;

            match base_stream_result {
                Ok(mut base_stream) => {
                    let mut last_model = String::new();
                    let mut last_final_data = None;
                    let mut saw_terminal_chunk = false;
                    while let Some(result) = base_stream.next().await {
                        match result {
                            Ok(chunk) => {
                                saw_terminal_chunk |= chunk.done;
                                // Accumulate tool calls
                                if !chunk.message.tool_calls.is_empty() {
                                    accumulated_tool_calls.extend(chunk.message.tool_calls.clone());
                                }

                                // Capture model name and final_data from last chunk
                                last_model = chunk.model.clone();
                                if chunk.final_data.is_some() {
                                    last_final_data = chunk.final_data.clone();
                                }

                                // Yield text content as it arrives
                                if !chunk.message.content.is_empty() {
                                    yield LlmChatResult {
                                        content: Some(llm::llm_chat_result::MessageContent {
                                            content: Some(message_content::Content::Text(
                                                chunk.message.content.clone(),
                                            )),
                                        }),
                                        reasoning_content: None,
                                        done: false,
                                        usage: None,
                                        pending_tool_calls: None,
                                        requires_tool_execution: None,
                                        tool_execution_results: vec![],
                                        tool_execution_started: None,
                                    };
                                }
                            }
                            Err(e) => {
                                tracing::error!("Error in stream chat: {:?}", e);
                                return;
                            }
                        }
                    }

                    if !saw_terminal_chunk {
                        tracing::error!("Ollama chat stream ended before the terminal chunk");
                        return;
                    }

                    // After stream ends, process any accumulated tool calls
                    if filter_selector_tools {
                        ToolConverter::retain_non_selector_tools(&mut accumulated_tool_calls);
                    }
                    if !accumulated_tool_calls.is_empty() {
                        // Convert to pending tool calls format
                        yield ToolConverter::pending_tool_calls_result(
                            Self::tool_call_requests(&accumulated_tool_calls),
                        );
                    }

                    // Yield final done signal with usage from last chunk
                    yield LlmChatResult {
                        content: None,
                        reasoning_content: None,
                        done: true,
                        usage: last_final_data
                            .as_ref()
                            .map(|d| final_data_to_usage(&last_model, d)),
                        pending_tool_calls: None,
                        requires_tool_execution: None,
                        tool_execution_results: vec![],
                        tool_execution_started: None,
                    };
                }
                Err(e) => {
                    tracing::error!("Failed to create stream: {}", e);
                }
            }
        };

        // Wrap the underlying stream with the generation span. The closure accumulates
        // streamed content and emits a Final update when the terminal `done=true` chunk
        // arrives so usage/output can be recorded on the span.
        let traced_stream = if let Some(span_attrs) = span_attributes {
            let mut accumulated_text = String::with_capacity(4096);
            GenericLLMTracingHelper::with_streaming_response_tracing(
                &*self,
                parent_context,
                span_attrs,
                stream,
                move |chunk: &LlmChatResult| {
                    if let Some(content) = chunk.content.as_ref()
                        && let Some(message_content::Content::Text(text)) = content.content.as_ref()
                    {
                        accumulated_text.push_str(text);
                    }
                    if chunk.done {
                        let usage = chunk.usage.as_ref().and_then(|u| {
                            generic_tracing_helper::streaming_usage_map(
                                u.prompt_tokens,
                                u.completion_tokens,
                            )
                        });
                        let output = serde_json::json!({
                            "role": "assistant",
                            "content": accumulated_text,
                        });
                        StreamingTraceUpdate::Final { output, usage }
                    } else {
                        StreamingTraceUpdate::None
                    }
                },
            )
        } else {
            Box::pin(stream)
        };

        Ok(traced_stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_utils::infra::test::TEST_RUNTIME;
    use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::message_content::{
        ToolResult as ProtoToolResult, ToolResults as ProtoToolResults,
    };
    use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::{
        ChatMessage, MessageContent, message_content,
    };
    use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::{
        MessageParts, chat_message::Body as ChatMessageBody,
    };

    #[test]
    fn parts_preserve_assistant_text_and_tool_calls_together() {
        use jobworkerp_runner::jobworkerp::runner::llm::LlmChatArgs;
        use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::{
            ChatRole,
            message_content::{ToolCall, ToolCalls},
        };
        let args = LlmChatArgs {
            messages: vec![ChatMessage {
                role: ChatRole::Assistant as i32,
                body: Some(ChatMessageBody::Parts(MessageParts {
                    items: vec![
                        MessageContent {
                            content: Some(message_content::Content::Text("thinking".into())),
                        },
                        MessageContent {
                            content: Some(message_content::Content::ToolCalls(ToolCalls {
                                calls: vec![ToolCall {
                                    call_id: "call-1".into(),
                                    fn_name: "lookup".into(),
                                    fn_arguments: "{}".into(),
                                }],
                            })),
                        },
                    ],
                })),
            }],
            ..Default::default()
        };
        let converted = TEST_RUNTIME.block_on(OllamaChatService::convert_messages(&args));
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].content, "thinking");
        assert_eq!(converted[0].tool_calls.len(), 1);
        assert_eq!(converted[0].tool_calls[0].function.name, "lookup");
    }

    fn resolved(call_id: &str, fn_name: &str, content: &str, is_error: bool) -> ResolvedToolResult {
        ResolvedToolResult {
            call_id: call_id.to_string(),
            fn_name: fn_name.to_string(),
            content: content.to_string(),
            is_error,
        }
    }

    fn ollama_tool_call(id: Option<&str>, name: &str) -> OllamaToolCall {
        OllamaToolCall {
            id: id.map(str::to_string),
            function: ollama_rs::generation::tools::ToolCallFunction {
                name: name.to_string(),
                index: None,
                arguments: serde_json::json!({}),
            },
        }
    }

    fn text_message(role: ChatRole, text: &str) -> ChatMessage {
        ChatMessage {
            role: role as i32,
            body: Some(ChatMessageBody::Content(MessageContent {
                content: Some(message_content::Content::Text(text.to_string())),
            })),
        }
    }

    fn assistant_tool_call_message(call_id: &str, fn_name: &str) -> ChatMessage {
        use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::message_content::{
            ToolCall, ToolCalls,
        };
        ChatMessage {
            role: ChatRole::Assistant as i32,
            body: Some(ChatMessageBody::Content(MessageContent {
                content: Some(message_content::Content::ToolCalls(ToolCalls {
                    calls: vec![ToolCall {
                        call_id: call_id.to_string(),
                        fn_name: fn_name.to_string(),
                        fn_arguments: "{}".to_string(),
                    }],
                })),
            })),
        }
    }

    fn proto_tool_result_message(call_id: &str, fn_name: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: ChatRole::Tool as i32,
            body: Some(ChatMessageBody::Content(MessageContent {
                content: Some(message_content::Content::ToolResults(ProtoToolResults {
                    results: vec![ProtoToolResult {
                        call_id: call_id.to_string(),
                        fn_name: fn_name.to_string(),
                        content: content.to_string(),
                        is_error: false,
                    }],
                })),
            })),
        }
    }

    /// One-shot HTTP server standing in for Ollama. It answers the single
    /// request with `response_body` and hands back the request JSON so
    /// tests can assert on what was sent over the wire.
    async fn spawn_mock_ollama(
        content_type: &'static str,
        response_body: String,
    ) -> (
        std::net::SocketAddr,
        tokio::task::JoinHandle<serde_json::Value>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 4096];
            let (body_start, content_length) = loop {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "connection closed before the request headers ended");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map(|value| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    break (pos + 4, length);
                }
            };
            while buf.len() < body_start + content_length {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "connection closed before the request body ended");
                buf.extend_from_slice(&chunk[..n]);
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response_body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(response_body.as_bytes()).await.unwrap();
            serde_json::from_slice(&buf[body_start..body_start + content_length]).unwrap()
        });
        (address, server)
    }

    async fn mock_service(address: std::net::SocketAddr) -> OllamaChatService {
        let app_module = app::module::test::create_hybrid_test_app().await.unwrap();
        OllamaChatService::new(
            app_module.function_app,
            app_module.function_set_app,
            OllamaRunnerSettings {
                model: "test-model".to_string(),
                base_url: Some(format!("http://{address}")),
                system_prompt: None,
                pull_model: Some(false),
            },
        )
        .unwrap()
    }

    /// Ollama response carrying one tool call with an Ollama-issued id and
    /// one without, as older servers and some models omit it.
    fn tool_call_response_message() -> serde_json::Value {
        serde_json::json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [
                {"id": "call_abc", "function": {"index": 0, "name": "lookup", "arguments": {}}},
                {"function": {"name": "lookup_other", "arguments": {}}}
            ]
        })
    }

    fn assert_pending_call_ids(result: &LlmChatResult) {
        let pending = &result
            .pending_tool_calls
            .as_ref()
            .expect("tool calls should be pending in manual mode")
            .calls;
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].call_id, "call_abc");
        assert!(!pending[1].call_id.is_empty());
        assert_ne!(pending[1].call_id, "call_abc");

        let Some(llm::llm_chat_result::message_content::Content::ToolCalls(calls)) = result
            .content
            .as_ref()
            .and_then(|content| content.content.as_ref())
        else {
            panic!("tool calls should be returned as content: {result:?}");
        };
        let content_ids: Vec<&str> = calls.calls.iter().map(|c| c.call_id.as_str()).collect();
        let pending_ids: Vec<&str> = pending.iter().map(|c| c.call_id.as_str()).collect();
        assert_eq!(content_ids, pending_ids);
    }

    #[test]
    fn expand_tool_results_into_fans_out_per_result() {
        let results = vec![
            resolved("c1", "tool_a", "first", false),
            resolved("c2", "tool_b", "second-failed", true),
        ];
        let mut out = Vec::new();
        OllamaChatService::expand_tool_results_into(&mut out, &MessageRole::Tool, &results);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].role, MessageRole::Tool);
        assert_eq!(out[0].content, "first");
        assert_eq!(out[0].tool_name.as_deref(), Some("tool_a"));
        assert_eq!(out[0].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(out[1].role, MessageRole::Tool);
        // is_error=true → [ERROR] prefix
        assert_eq!(out[1].content, "[ERROR] second-failed");
        assert_eq!(out[1].tool_name.as_deref(), Some("tool_b"));
        assert_eq!(out[1].tool_call_id.as_deref(), Some("c2"));
    }

    #[test]
    fn expand_tool_results_into_preserves_order() {
        let results: Vec<_> = (0..4)
            .map(|i| resolved(&format!("c{i}"), &format!("t{i}"), &format!("r{i}"), false))
            .collect();
        let mut out = Vec::new();
        OllamaChatService::expand_tool_results_into(&mut out, &MessageRole::Tool, &results);
        assert_eq!(out.len(), 4);
        for (i, msg) in out.iter().enumerate() {
            assert_eq!(msg.content, format!("r{i}"));
            assert_eq!(msg.tool_call_id, Some(format!("c{i}")));
        }
    }

    #[test]
    fn expand_tool_results_into_empty_results_is_noop() {
        let mut out = Vec::new();
        OllamaChatService::expand_tool_results_into(&mut out, &MessageRole::Tool, &[]);
        assert!(out.is_empty());
    }

    #[test]
    fn convert_messages_links_tool_results_to_tool_calls() {
        let args = LlmChatArgs {
            messages: vec![
                text_message(ChatRole::User, "look it up"),
                assistant_tool_call_message("c1", "lookup"),
                // Empty fn_name is resolved from the preceding ToolCalls.
                proto_tool_result_message("c1", "", "42"),
            ],
            ..Default::default()
        };
        let converted = TEST_RUNTIME.block_on(OllamaChatService::convert_messages(&args));
        assert_eq!(converted.len(), 3);

        let call = &converted[1].tool_calls[0];
        assert_eq!(call.id.as_deref(), Some("c1"));
        assert_eq!(call.function.name, "lookup");
        assert_eq!(call.function.index, None);

        let tool = &converted[2];
        assert_eq!(tool.role, MessageRole::Tool);
        assert_eq!(tool.content, "42");
        assert_eq!(tool.tool_name.as_deref(), Some("lookup"));
        assert_eq!(tool.tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn convert_messages_prefers_explicit_tool_result_fn_name() {
        let args = LlmChatArgs {
            messages: vec![
                assistant_tool_call_message("c1", "lookup"),
                proto_tool_result_message("c1", "explicit_name", "42"),
            ],
            ..Default::default()
        };
        let converted = TEST_RUNTIME.block_on(OllamaChatService::convert_messages(&args));
        assert_eq!(converted[1].tool_name.as_deref(), Some("explicit_name"));
    }

    #[test]
    fn to_ollama_tool_call_omits_empty_call_id() {
        use jobworkerp_runner::jobworkerp::runner::llm::llm_chat_args::message_content::ToolCall;
        let call = OllamaChatService::to_ollama_tool_call(&ToolCall {
            call_id: String::new(),
            fn_name: "lookup".to_string(),
            fn_arguments: "{}".to_string(),
        });
        assert_eq!(call.id, None);
    }

    #[test]
    fn call_id_for_uses_ollama_issued_id() {
        let call = ollama_tool_call(Some("call_x"), "lookup");
        assert_eq!(OllamaChatService::call_id_for(&call), "call_x");
    }

    #[test]
    fn call_id_for_generates_unique_id_when_missing() {
        for call in [
            ollama_tool_call(None, "lookup"),
            ollama_tool_call(Some(""), "lookup"),
        ] {
            let first = OllamaChatService::call_id_for(&call);
            let second = OllamaChatService::call_id_for(&call);
            assert!(!first.is_empty());
            assert_ne!(first, second);
        }
    }

    #[test]
    fn tool_result_message_carries_tool_name_and_call_id() {
        let message = OllamaChatService::tool_result_message(
            &ollama_tool_call(Some("call_x"), "lookup"),
            "42".to_string(),
        );
        assert_eq!(message.role, MessageRole::Tool);
        assert_eq!(message.content, "42");
        assert_eq!(message.tool_name.as_deref(), Some("lookup"));
        assert_eq!(message.tool_call_id.as_deref(), Some("call_x"));

        let without_id = OllamaChatService::tool_result_message(
            &ollama_tool_call(None, "lookup"),
            "42".to_string(),
        );
        assert_eq!(without_id.tool_name.as_deref(), Some("lookup"));
        assert_eq!(without_id.tool_call_id, None);
    }

    #[test]
    fn request_chat_sends_tool_call_ids_and_names() {
        TEST_RUNTIME.block_on(async {
            let response = serde_json::json!({
                "model": "test-model",
                "created_at": "2024-01-01T00:00:00Z",
                "message": {"role": "assistant", "content": "the answer is 42"},
                "done": true
            });
            let (address, server) =
                spawn_mock_ollama("application/json", response.to_string()).await;
            let service = mock_service(address).await;
            let args = LlmChatArgs {
                messages: vec![
                    text_message(ChatRole::User, "look it up"),
                    assistant_tool_call_message("c1", "lookup"),
                    proto_tool_result_message("c1", "", "42"),
                ],
                ..Default::default()
            };

            service
                .request_chat(args, opentelemetry::Context::current(), HashMap::new())
                .await
                .unwrap();

            let request = server.await.unwrap();
            let messages = request["messages"].as_array().unwrap();
            let assistant = messages
                .iter()
                .find(|m| m["role"] == "assistant")
                .expect("assistant message should be sent");
            let call = &assistant["tool_calls"][0];
            assert_eq!(call["id"], "c1");
            assert_eq!(call["function"]["name"], "lookup");
            assert!(
                call["function"].get("index").is_none(),
                "index is response metadata and should not be sent: {call}"
            );
            let tool = messages
                .iter()
                .find(|m| m["role"] == "tool")
                .expect("tool message should be sent");
            assert_eq!(tool["tool_name"], "lookup");
            assert_eq!(tool["tool_call_id"], "c1");
            assert_eq!(tool["content"], "42");
        });
    }

    #[test]
    fn request_chat_manual_mode_returns_ollama_call_ids() {
        TEST_RUNTIME.block_on(async {
            let response = serde_json::json!({
                "model": "test-model",
                "created_at": "2024-01-01T00:00:00Z",
                "message": tool_call_response_message(),
                "done": true
            });
            let (address, server) =
                spawn_mock_ollama("application/json", response.to_string()).await;
            let service = mock_service(address).await;
            let args = LlmChatArgs {
                messages: vec![text_message(ChatRole::User, "look it up")],
                ..Default::default()
            };

            let result = service
                .request_chat(args, opentelemetry::Context::current(), HashMap::new())
                .await
                .unwrap();

            assert_pending_call_ids(&result);
            server.await.unwrap();
        });
    }

    #[test]
    fn request_stream_chat_manual_mode_returns_ollama_call_ids() {
        TEST_RUNTIME.block_on(async {
            let chunks = [
                serde_json::json!({
                    "model": "test-model",
                    "created_at": "2024-01-01T00:00:00Z",
                    "message": tool_call_response_message(),
                    "done": false
                }),
                serde_json::json!({
                    "model": "test-model",
                    "created_at": "2024-01-01T00:00:00Z",
                    "message": {"role": "assistant", "content": ""},
                    "done": true
                }),
            ];
            let body: String = chunks.iter().map(|c| format!("{c}\n")).collect();
            let (address, server) = spawn_mock_ollama("application/x-ndjson", body).await;
            let service = mock_service(address).await;
            let args = LlmChatArgs {
                messages: vec![text_message(ChatRole::User, "look it up")],
                ..Default::default()
            };

            let mut stream = Arc::new(service)
                .request_stream_chat(args, HashMap::new(), None)
                .await
                .unwrap();
            let mut pending = None;
            while let Some(chunk) = stream.next().await {
                if chunk.pending_tool_calls.is_some() {
                    pending = Some(chunk);
                }
            }

            assert_pending_call_ids(&pending.expect("pending tool calls should be streamed"));
            server.await.unwrap();
        });
    }

    #[test]
    fn ollama_stream_creation_error_does_not_emit_success_terminal() {
        TEST_RUNTIME.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let app_module = app::module::test::create_hybrid_test_app().await.unwrap();
        let service = OllamaChatService::new(
            app_module.function_app,
            app_module.function_set_app,
            OllamaRunnerSettings {
                model: "test-model".to_string(),
                base_url: Some(format!("http://{address}")),
                system_prompt: None,
                pull_model: Some(false),
            },
        )
        .unwrap();
        let args = LlmChatArgs {
            messages: vec![ChatMessage {
                role: ChatRole::User as i32,
                body: Some(ChatMessageBody::Content(MessageContent {
                    content: Some(message_content::Content::Text("hello".to_string())),
                })),

            }],
            ..Default::default()
        };

        let mut stream = Arc::new(service)
            .request_stream_chat(args, HashMap::new(), None)
            .await
            .unwrap();
        let mut saw_chunk = false;
        while let Some(chunk) = stream.next().await {
            saw_chunk = true;
            assert!(!chunk.done, "provider failures must not look successful");
        }

        assert!(
            !saw_chunk,
            "a stream creation failure should emit no chunks"
        );
        server.await.unwrap();
        });
    }

    #[test]
    fn ollama_stream_early_eof_does_not_emit_success_terminal() {
        TEST_RUNTIME.block_on(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            let _ = socket.read(&mut request).await.unwrap();
            let body = b"{\"model\":\"test-model\",\"created_at\":\"2024-01-01T00:00:00Z\",\"message\":{\"role\":\"assistant\",\"content\":\"partial\"},\"done\":false}\n";
            socket
                .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/x-ndjson\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(body).await.unwrap();
        });

        let app_module = app::module::test::create_hybrid_test_app().await.unwrap();
        let service = OllamaChatService::new(
            app_module.function_app,
            app_module.function_set_app,
            OllamaRunnerSettings {
                model: "test-model".to_owned(),
                base_url: Some(format!("http://{address}")),
                system_prompt: None,
                pull_model: Some(false),
            },
        )
        .unwrap();
        let args = LlmChatArgs {
            messages: vec![ChatMessage {
                role: ChatRole::User as i32,
                body: Some(ChatMessageBody::Content(MessageContent {
                    content: Some(message_content::Content::Text("hello".to_owned())),
                })),

            }],
            ..Default::default()
        };
        let mut stream = Arc::new(service)
            .request_stream_chat(args, HashMap::new(), None)
            .await
            .unwrap();
        let mut saw_partial = false;
        while let Some(chunk) = stream.next().await {
            assert!(
                !chunk.done,
                "EOF without Ollama done must not look successful"
            );
            saw_partial = true;
        }
        assert!(saw_partial, "the partial chunk should be observable");
        server.await.unwrap();
        });
    }
}
