use std::sync::{Arc, Mutex};

use agent_server::chat::{
    ChatMessage, ModelInvocation, ModelInvoker, ModelJobObserver, ModelOptions, ModelResponse,
    Role, ToolCall, ToolResult,
};
use agent_server::grpc::{
    OutputChunk, OutputKind, ToolExecutionResult, ToolExecutor, ToolInvocation,
};
use agent_server::model::{GrpcModelInvoker, ModelTextDeltaCallback};
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};

#[derive(Default)]
struct FakeToolExecutor {
    invocations: Mutex<Vec<ToolInvocation>>,
    result: Mutex<Option<ToolExecutionResult>>,
}

impl FakeToolExecutor {
    fn with_result(result: ToolExecutionResult) -> Self {
        Self {
            invocations: Mutex::new(Vec::new()),
            result: Mutex::new(Some(result)),
        }
    }

    fn invocations(&self) -> Vec<ToolInvocation> {
        self.invocations.lock().unwrap().clone()
    }
}

#[async_trait]
impl ToolExecutor for FakeToolExecutor {
    async fn execute(&self, invocation: ToolInvocation) -> Result<ToolExecutionResult> {
        self.invocations.lock().unwrap().push(invocation);
        self.result
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| anyhow::anyhow!("fake result was already consumed"))
    }
}

#[derive(Default)]
struct RecordingObserver {
    job_ids: Mutex<Vec<i64>>,
}

#[async_trait]
impl ModelJobObserver for RecordingObserver {
    async fn job_started(&self, job_id: i64) -> Result<(), String> {
        self.job_ids.lock().unwrap().push(job_id);
        Ok(())
    }

    fn job_finished(&self, _job_id: i64) {}
}

/// Result of a non-streaming `chat` job, as decoded from LLMChatResult.
fn direct_result(worker_id: i64, result: Value) -> ToolExecutionResult {
    ToolExecutionResult {
        worker_id,
        using: "chat".to_owned(),
        job_id: 77,
        result: Some(result),
        raw_result: Some(Vec::new()),
        chunks: Vec::new(),
    }
}

/// Result of a streaming `chat` job: EnqueueForStream delivers only DATA chunks.
fn streamed_result(chunks: Vec<Value>) -> ToolExecutionResult {
    ToolExecutionResult {
        worker_id: 31,
        using: "chat".to_owned(),
        job_id: 79,
        result: None,
        raw_result: None,
        chunks: chunks
            .into_iter()
            .map(|json| OutputChunk {
                kind: OutputKind::Data,
                json: Some(json),
            })
            .collect(),
    }
}

fn recording_callback() -> (ModelTextDeltaCallback, Arc<Mutex<Vec<String>>>) {
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_by_callback = observed.clone();
    let callback: ModelTextDeltaCallback = Arc::new(move |text| {
        observed_by_callback.lock().unwrap().push(text.to_owned());
        Ok(())
    });
    (callback, observed)
}

async fn invoke_streamed(chunks: Vec<Value>) -> (Result<ModelResponse, String>, Vec<String>) {
    let model = GrpcModelInvoker::new(
        31,
        Arc::new(FakeToolExecutor::with_result(streamed_result(chunks))),
    );
    let (callback, observed) = recording_callback();
    let response = model
        .invoke_with_text_delta(
            invocation(vec![text_message(Role::User, "hello")]),
            callback,
        )
        .await;
    let observed = observed.lock().unwrap().clone();
    (response, observed)
}

async fn invoke_direct(result: Value) -> Result<ModelResponse, String> {
    let model = GrpcModelInvoker::new(
        31,
        Arc::new(FakeToolExecutor::with_result(direct_result(31, result))),
    );
    model
        .invoke(invocation(vec![text_message(Role::User, "hello")]))
        .await
}

fn pending_call(call_id: &str, term: &str) -> Value {
    json!({
        "callId": call_id,
        "fnName": "lookup",
        "fnArguments": format!(r#"{{"term":"{term}"}}"#)
    })
}

/// The manual-mode tool call result of the LLM runner; `done` is false and therefore omitted.
fn pending_calls_result(calls: Vec<Value>) -> Value {
    json!({
        "content": {"toolCalls": {"calls": calls.clone()}},
        "pendingToolCalls": {"calls": calls},
        "requiresToolExecution": true
    })
}

fn invocation(history: Vec<ChatMessage>) -> ModelInvocation {
    selected_invocation(history, 31, ModelOptions::default())
}

fn selected_invocation(
    history: Vec<ChatMessage>,
    llm_worker_id: i64,
    options: ModelOptions,
) -> ModelInvocation {
    ModelInvocation {
        llm_worker_id,
        options,
        history,
        client_tools_json:
            r#"[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}}]"#
                .to_owned(),
        is_auto_calling: false,
        function_set_name: None,
    }
}

fn text_message(role: Role, text: &str) -> ChatMessage {
    ChatMessage::new(role, Value::String(text.to_owned()))
}

#[tokio::test]
async fn persisted_image_url_is_rejected_before_model_job_is_enqueued() {
    let executor = Arc::new(FakeToolExecutor::with_result(direct_result(
        45,
        json!({"content": {"text": "unreachable"}, "done": true}),
    )));
    let model = GrpcModelInvoker::new(31, executor.clone());
    let image = ChatMessage::new(
        Role::User,
        json!({"image": {
            "contentType": "image/png",
            "source": {"url": "http://127.0.0.1/private"}
        }}),
    );
    let error = model
        .invoke(selected_invocation(
            vec![image],
            45,
            ModelOptions::default(),
        ))
        .await
        .unwrap_err();
    assert!(error.contains("URL image sources"));
    assert!(executor.invocations().is_empty());
}

#[tokio::test]
async fn request_uses_manual_chat_method_and_preserves_roles_images_and_tool_results() {
    let result = json!({"content": {"text": "completed"}, "done": true});
    let executor = Arc::new(FakeToolExecutor::with_result(direct_result(45, result)));
    let model = GrpcModelInvoker::new(31, executor.clone());
    let call = ToolCall {
        call_id: "call-original".to_owned(),
        name: "lookup".to_owned(),
        arguments: json!({"term": "copper"}),
    };
    let tool_result = ToolResult {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        content: json!({"matches": 3}),
        is_error: true,
        job_id: Some("7301".to_owned()),
    };
    let assistant = ChatMessage {
        role: Role::Assistant,
        content: Value::Null,
        tool_calls: vec![call],
        tool_results: Vec::new(),
        tool_execution_requests: None,
    };
    let tool_message = ChatMessage {
        role: Role::Tool,
        content: tool_result.content.clone(),
        tool_calls: Vec::new(),
        tool_results: vec![tool_result],
        tool_execution_requests: None,
    };
    let image_message = ChatMessage::new(
        Role::User,
        json!({
            "image": {
                "contentType": "image/png",
                "source": {"base64": "aGVsbG8="}
            }
        }),
    );
    let tools_json = invocation(Vec::new()).client_tools_json;
    let response = model
        .invoke(selected_invocation(
            vec![
                text_message(Role::System, "system instruction"),
                text_message(Role::User, "inspect this"),
                image_message,
                assistant,
                tool_message,
            ],
            45,
            ModelOptions {
                temperature: Some(0.35),
                top_p: Some(0.85),
                max_tokens: Some(240),
            },
        ))
        .await
        .unwrap();

    assert_eq!(
        response,
        ModelResponse {
            content: json!("completed"),
            tool_calls: Vec::new(),
        }
    );
    let requests = executor.invocations();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.worker_id, 45);
    assert_eq!(request.using.as_deref(), Some("chat"));
    assert!(!request.stream, "a call without live text must not stream");
    assert_eq!(
        request.arguments["functionOptions"]["useFunctionCalling"],
        true
    );
    assert_eq!(request.arguments["functionOptions"]["isAutoCalling"], false);
    assert_eq!(request.arguments["options"]["temperature"], json!(0.35f32));
    assert_eq!(request.arguments["options"]["topP"], json!(0.85f32));
    assert_eq!(request.arguments["options"]["maxTokens"], 240);
    assert_eq!(
        request.arguments["functionOptions"]["clientToolsJson"].as_str(),
        Some(tools_json.as_str())
    );
    assert!(
        request.arguments["functionOptions"]
            .get("functionSetName")
            .is_none()
    );
    assert!(
        request.arguments["functionOptions"]
            .get("autoSelectFunctionSet")
            .is_none()
    );

    let messages = request.arguments["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "SYSTEM");
    assert_eq!(messages[0]["content"]["text"], "system instruction");
    assert_eq!(messages[1]["role"], "USER");
    assert_eq!(messages[1]["content"]["text"], "inspect this");
    assert_eq!(messages[2]["content"]["image"]["contentType"], "image/png");
    assert_eq!(
        messages[2]["content"]["image"]["source"]["base64"],
        "aGVsbG8="
    );
    assert_eq!(messages[3]["role"], "ASSISTANT");
    assert_eq!(
        messages[3]["content"]["toolCalls"]["calls"][0]["callId"],
        "call-original"
    );
    assert_eq!(
        messages[3]["content"]["toolCalls"]["calls"][0]["fnName"],
        "lookup"
    );
    assert_eq!(
        messages[3]["content"]["toolCalls"]["calls"][0]["fnArguments"],
        r#"{"term":"copper"}"#
    );
    assert_eq!(messages[4]["role"], "TOOL");
    assert_eq!(
        messages[4]["content"]["toolResults"]["results"][0]["callId"],
        "call-original"
    );
    assert_eq!(
        messages[4]["content"]["toolResults"]["results"][0]["fnName"],
        "lookup"
    );
    assert_eq!(
        messages[4]["content"]["toolResults"]["results"][0]["content"],
        r#"{"matches":3}"#
    );
    assert_eq!(
        messages[4]["content"]["toolResults"]["results"][0]["isError"],
        true
    );
    // The job ID is for the caller, not the model.
    assert!(!messages[4].to_string().contains("7301"));
}

#[tokio::test]
async fn live_text_invocation_requests_a_streamed_chat_job() {
    let executor = Arc::new(FakeToolExecutor::with_result(streamed_result(vec![
        json!({"content": {"text": "hi"}, "done": true}),
    ])));
    let model = GrpcModelInvoker::new(31, executor.clone());
    let (callback, _) = recording_callback();
    model
        .invoke_with_text_delta(invocation(vec![text_message(Role::User, "hi")]), callback)
        .await
        .unwrap();

    let requests = executor.invocations();
    assert_eq!(requests[0].using.as_deref(), Some("chat"));
    assert!(requests[0].stream);
}

/// A model given no tools at all (a consulted subagent) must not get the server's FunctionSets
/// instead, which jobworkerp would use when function calling is on without client tools.
#[tokio::test]
async fn an_invocation_without_tools_turns_function_calling_off() {
    let executor = Arc::new(FakeToolExecutor::with_result(direct_result(
        31,
        json!({"content": {"text": "advice"}, "done": true}),
    )));
    let model = GrpcModelInvoker::new(31, executor.clone());
    let mut without_tools = invocation(vec![text_message(Role::User, "advise")]);
    without_tools.client_tools_json = "[]".to_owned();

    model.invoke(without_tools).await.unwrap();

    let requests = executor.invocations();
    assert_eq!(
        requests[0].arguments["functionOptions"],
        json!({"useFunctionCalling": false, "isAutoCalling": false})
    );
}

#[tokio::test]
async fn result_from_another_method_is_rejected() {
    let mut execution = direct_result(31, json!({"content": {"text": "x"}, "done": true}));
    execution.using = "run".to_owned();
    let model = GrpcModelInvoker::new(31, Arc::new(FakeToolExecutor::with_result(execution)));
    let error = model
        .invoke(invocation(vec![text_message(Role::User, "hello")]))
        .await
        .unwrap_err();
    assert!(error.contains("expected `chat`"), "{error}");
}

#[tokio::test]
async fn model_invoker_forwards_the_observer_to_its_tool_executor() {
    let executor = Arc::new(FakeToolExecutor::with_result(direct_result(
        31,
        json!({"content": {"text": "completed"}, "done": true}),
    )));
    let model = GrpcModelInvoker::new(31, executor);
    let observer = Arc::new(RecordingObserver::default());

    let response = model
        .invoke_with_observer(
            invocation(vec![text_message(Role::User, "hello")]),
            observer.clone(),
        )
        .await
        .unwrap();

    assert_eq!(response.content, json!("completed"));
    assert_eq!(observer.job_ids.lock().unwrap().as_slice(), [77]);
}

#[tokio::test]
async fn direct_text_result_drops_reasoning_content_and_usage() {
    let response = invoke_direct(json!({
        "content": {"text": "answer"},
        "reasoningContent": "private chain of thought",
        "done": true,
        "usage": {"model": "test-model", "promptTokens": 12, "completionTokens": 3}
    }))
    .await
    .unwrap();

    assert_eq!(
        response,
        ModelResponse {
            content: json!("answer"),
            tool_calls: Vec::new(),
        }
    );
}

#[tokio::test]
async fn direct_pending_tool_calls_are_accepted_without_done() {
    let response = invoke_direct(pending_calls_result(vec![pending_call("pending-1", "tin")]))
        .await
        .unwrap();

    assert_eq!(response.content, Value::Null);
    assert_eq!(
        response.tool_calls,
        vec![ToolCall {
            call_id: "pending-1".to_owned(),
            name: "lookup".to_owned(),
            arguments: json!({"term": "tin"}),
        }]
    );
}

#[tokio::test]
async fn direct_text_result_without_done_is_rejected_as_incomplete() {
    let error = invoke_direct(json!({"content": {"text": "partial"}}))
        .await
        .unwrap_err();
    assert!(error.contains("incomplete"), "{error}");
}

#[tokio::test]
async fn direct_result_with_empty_content_object_is_an_empty_answer() {
    // prost-reflect omits a default oneof value, so an empty text can arrive as `content: {}`.
    let response = invoke_direct(json!({"content": {}, "done": true}))
        .await
        .unwrap();
    assert_eq!(response.content, json!(""));
}

#[tokio::test]
async fn tool_call_envelopes_report_field_specific_errors_for_invalid_shapes() {
    let invalid_results = [
        (
            json!({"content": {"toolCalls": []}, "done": true}),
            "LLMChatResult toolCalls must be an object",
        ),
        (
            json!({"content": {"text": "answer"}, "pendingToolCalls": [], "done": true}),
            "LLMChatResult pendingToolCalls must be an object",
        ),
        (
            json!({"content": {"toolCalls": {"calls": [], "extra": true}}, "done": true}),
            "LLMChatResult toolCalls must contain only calls",
        ),
        (
            json!({"content": {"text": "answer"}, "pendingToolCalls": {"calls": [], "extra": true}, "done": true}),
            "LLMChatResult pendingToolCalls must contain only calls",
        ),
    ];

    for (result, expected_error) in invalid_results {
        let error = invoke_direct(result).await.unwrap_err();
        assert_eq!(
            error,
            format!("LLM Worker result is invalid: {expected_error} (model job 77)")
        );
    }
}

#[tokio::test]
async fn stream_terminal_snapshot_equal_to_the_deltas_is_not_duplicated() {
    // Shape of the GenAI runner: deltas, a reasoning-only chunk, then the full text with done.
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "Hello "}}),
        json!({"reasoningContent": "thinking"}),
        json!({"content": {"text": "world"}}),
        json!({
            "content": {"text": "Hello world"},
            "reasoningContent": "thinking",
            "done": true,
            "usage": {"model": "test-model", "completionTokens": 2}
        }),
    ])
    .await;

    assert_eq!(response.unwrap().content, json!("Hello world"));
    assert_eq!(deltas, ["Hello ", "world"]);
}

#[tokio::test]
async fn stream_terminal_text_that_differs_is_appended_as_the_last_delta() {
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "☕"}}),
        json!({"content": {"text": " is ready"}, "done": true}),
    ])
    .await;

    assert_eq!(response.unwrap().content, json!("☕ is ready"));
    assert_eq!(deltas, ["☕"]);
}

#[tokio::test]
async fn stream_done_without_content_uses_the_joined_deltas() {
    // Shape of the Ollama runner: the done chunk carries only usage.
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "Hello "}}),
        json!({"content": {"text": "world"}}),
        json!({"done": true, "usage": {"promptTokens": 4, "completionTokens": 2}}),
    ])
    .await;

    assert_eq!(response.unwrap().content, json!("Hello world"));
    assert_eq!(deltas, ["Hello ", "world"]);
}

#[tokio::test]
async fn stream_with_only_reasoning_and_done_is_an_empty_answer() {
    let (response, deltas) = invoke_streamed(vec![
        json!({"reasoningContent": "thinking only"}),
        json!({"done": true}),
    ])
    .await;

    assert_eq!(response.unwrap().content, json!(""));
    assert!(deltas.is_empty());
}

#[tokio::test]
async fn stream_tool_call_before_done_text_returns_only_the_tool_calls() {
    // GenAI streams commentary, then the tool call chunk (done=false), then the captured text.
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "Searching the catalog..."}}),
        pending_calls_result(vec![pending_call("search-next", "tea")]),
        json!({
            "content": {"text": "Searching the catalog..."},
            "reasoningContent": "need a lookup",
            "done": true
        }),
    ])
    .await;

    let response = response.unwrap();
    assert_eq!(response.content, Value::Null);
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.tool_calls[0].call_id, "search-next");
    assert_eq!(response.tool_calls[0].arguments, json!({"term": "tea"}));
    assert_eq!(deltas, ["Searching the catalog..."]);
}

#[tokio::test]
async fn stream_tool_call_followed_by_empty_done_returns_the_tool_calls() {
    let (response, deltas) = invoke_streamed(vec![
        pending_calls_result(vec![
            pending_call("p-1", "zinc"),
            pending_call("p-2", "tin"),
        ]),
        json!({"done": true}),
    ])
    .await;

    let response = response.unwrap();
    assert_eq!(response.content, Value::Null);
    assert_eq!(
        response
            .tool_calls
            .iter()
            .map(|call| call.call_id.as_str())
            .collect::<Vec<_>>(),
        ["p-1", "p-2"]
    );
    assert!(deltas.is_empty());
}

#[tokio::test]
async fn text_delta_and_job_lifecycle_observers_can_be_used_together() {
    let execution = streamed_result(vec![
        json!({"content": {"text": "answer"}}),
        json!({"content": {"text": "answer"}, "done": true}),
    ]);
    let model = GrpcModelInvoker::new(31, Arc::new(FakeToolExecutor::with_result(execution)));
    let lifecycle = Arc::new(RecordingObserver::default());
    let (callback, deltas) = recording_callback();

    let response = model
        .invoke_with_observer_and_text_delta(
            invocation(vec![text_message(Role::User, "answer")]),
            lifecycle.clone(),
            callback,
        )
        .await
        .unwrap();

    assert_eq!(response.content, json!("answer"));
    assert_eq!(lifecycle.job_ids.lock().unwrap().as_slice(), [79]);
    assert_eq!(deltas.lock().unwrap().as_slice(), ["answer"]);
}

#[tokio::test]
async fn stream_without_a_done_chunk_is_an_error() {
    let (response, _) = invoke_streamed(vec![json!({"content": {"text": "partial"}})]).await;
    let error = response.unwrap_err();
    assert!(error.contains("done=true"), "{error}");
}

#[tokio::test]
async fn stream_with_conflicting_terminal_texts_is_an_error() {
    let (response, _) = invoke_streamed(vec![
        json!({"content": {"text": "first"}, "done": true}),
        json!({"content": {"text": "second"}, "done": true}),
    ])
    .await;
    let error = response.unwrap_err();
    assert!(error.contains("terminal text"), "{error}");
}

#[tokio::test]
async fn stream_with_image_content_is_an_error() {
    let (response, _) = invoke_streamed(vec![json!({
        "content": {"image": {"contentType": "image/png", "source": {"base64": "aGVsbG8="}}},
        "done": true
    })])
    .await;
    let error = response.unwrap_err();
    assert!(error.contains("image"), "{error}");
}

#[tokio::test]
async fn stream_with_duplicate_tool_call_ids_across_chunks_is_an_error() {
    let (response, _) = invoke_streamed(vec![
        pending_calls_result(vec![pending_call("same", "a")]),
        pending_calls_result(vec![pending_call("same", "b")]),
        json!({"done": true}),
    ])
    .await;
    let error = response.unwrap_err();
    assert!(error.contains("duplicate tool call ID"), "{error}");
}

#[tokio::test]
async fn stream_final_collected_chunk_is_rejected() {
    let mut execution = streamed_result(vec![json!({"content": {"text": "a"}, "done": true})]);
    execution.chunks[0].kind = OutputKind::FinalCollected;
    let model = GrpcModelInvoker::new(31, Arc::new(FakeToolExecutor::with_result(execution)));
    let (callback, _) = recording_callback();
    let error = model
        .invoke_with_text_delta(invocation(vec![text_message(Role::User, "a")]), callback)
        .await
        .unwrap_err();
    assert!(error.contains("FinalCollected"), "{error}");
}

#[tokio::test]
async fn malformed_interim_chunk_fails_closed_before_any_delta() {
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "must not escape"}, "futureField": true}),
        json!({"content": {"text": "must not escape"}, "done": true}),
    ])
    .await;
    let error = response.unwrap_err();
    assert!(error.contains("unsupported field `futureField`"), "{error}");
    assert!(deltas.is_empty());
}

#[tokio::test]
async fn malformed_data_after_live_text_fails_without_completing_the_model_response() {
    let (response, deltas) = invoke_streamed(vec![
        json!({"content": {"text": "partial"}}),
        json!({"content": {"text": "must not complete"}, "futureField": true}),
        json!({"content": {"text": "partial"}, "done": true}),
    ])
    .await;

    let error = response.unwrap_err();
    assert!(error.contains("unsupported field `futureField`"), "{error}");
    assert_eq!(deltas, ["partial"]);
}

#[tokio::test]
async fn invalid_execution_directives_and_tool_arguments_fail_before_enqueue() {
    let executor = Arc::new(FakeToolExecutor::with_result(direct_result(
        31,
        json!({"content": {"text": "unused"}, "done": true}),
    )));
    let model = GrpcModelInvoker::new(31, executor.clone());

    let mut directive = text_message(Role::User, "hello");
    directive.tool_execution_requests = Some(json!([]));
    let error = model.invoke(invocation(vec![directive])).await.unwrap_err();
    assert!(error.contains("tool_execution_requests"));

    let malformed_call = ChatMessage {
        role: Role::Assistant,
        content: Value::Null,
        tool_calls: vec![ToolCall {
            call_id: "bad-args".to_owned(),
            name: "lookup".to_owned(),
            arguments: json!("not an argument object"),
        }],
        tool_results: Vec::new(),
        tool_execution_requests: None,
    };
    let error = model
        .invoke(invocation(vec![malformed_call]))
        .await
        .unwrap_err();
    assert!(error.contains("arguments must be a JSON object"));

    let unsupported = ChatMessage::new(Role::User, json!({"audio": "unsupported"}));
    let error = model
        .invoke(invocation(vec![unsupported]))
        .await
        .unwrap_err();
    assert!(error.contains("content is not supported"));

    let mut function_set = invocation(vec![text_message(Role::User, "hello")]);
    function_set.function_set_name = Some("must-not-run".to_owned());
    let error = model.invoke(function_set).await.unwrap_err();
    assert!(error.contains("FunctionSet selection is not supported"));
    assert!(executor.invocations().is_empty());
}

#[tokio::test]
async fn malformed_pending_arguments_are_errors() {
    let malformed = json!({
        "callId": "bad-pending",
        "fnName": "lookup",
        "fnArguments": "{broken"
    });
    let error = invoke_direct(pending_calls_result(vec![malformed]))
        .await
        .unwrap_err();
    assert!(error.contains("fnArguments"), "{error}");
}

#[tokio::test]
async fn non_string_reasoning_content_is_rejected() {
    let error = invoke_direct(json!({
        "content": {"text": "answer"},
        "reasoningContent": {"unexpected": true},
        "done": true
    }))
    .await
    .unwrap_err();
    assert!(error.contains("reasoningContent"), "{error}");
}
