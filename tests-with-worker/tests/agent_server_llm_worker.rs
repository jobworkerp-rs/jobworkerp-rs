//! The Agent Server against a real jobworkerp: its model is an LLM runner worker whose GenAI
//! client talks to a scripted OpenAI-compatible provider, and its tools are ordinary workers.

use std::collections::HashMap;
use std::path::Path;

use agent_server::config::AgentServerConfig;
use agent_server::server::{build_application, connect_jobworkerp_rpc};
use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use infra_utils::infra::test::TEST_RUNTIME;
use proto::jobworkerp::data::{JobId, ResultStatus};
use serde_json::{Value, json};
use tests_with_worker::jobworkerp_server::InProcessJobworkerp;
use tests_with_worker::mock_llm_provider::{
    MOCK_GENAI_MODEL, MockLlmProvider, ScriptedReply, ScriptedToolCall,
};
use tests_with_worker::mock_mcp_server::{MockMcpServer, MockTool, ToolBehavior};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:8181";

struct Harness {
    jobworkerp: InProcessJobworkerp,
    provider: MockLlmProvider,
    app: Router,
    llm_worker_id: i64,
    _directory: tempfile::TempDir,
}

impl Harness {
    async fn start(replies: Vec<ScriptedReply>) -> Result<Self> {
        Self::start_with_settings(replies, &[]).await
    }

    /// `settings` are extra Agent Server environment variables.
    async fn start_with_settings(
        replies: Vec<ScriptedReply>,
        settings: &[(&str, &str)],
    ) -> Result<Self> {
        let jobworkerp = InProcessJobworkerp::start().await?;
        let provider = MockLlmProvider::start(replies).await?;
        let llm_worker_id = jobworkerp
            .create_genai_llm_worker("agent_e2e_llm", MOCK_GENAI_MODEL, provider.base_url())
            .await?
            .value;
        let directory = tempfile::tempdir()?;
        let app = agent_server_app(&jobworkerp.endpoint(), directory.path(), settings).await?;
        Ok(Self {
            jobworkerp,
            provider,
            app,
            llm_worker_id,
            _directory: directory,
        })
    }

    async fn send(&self, method: &str, uri: &str, body: Value) -> Result<(StatusCode, Vec<u8>)> {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", HOST)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))?;
        let response = self.app.clone().oneshot(request).await?;
        let status = response.status();
        let body = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            to_bytes(response.into_body(), 4 * 1024 * 1024),
        )
        .await
        .context("the Agent Server response did not finish")??;
        Ok((status, body.to_vec()))
    }

    async fn send_json(&self, method: &str, uri: &str, body: Value) -> Result<(StatusCode, Value)> {
        let (status, body) = self.send(method, uri, body).await?;
        Ok((status, serde_json::from_slice(&body)?))
    }

    fn chat_request(&self, text: &str) -> Value {
        json!({
            "llmWorkerId": self.llm_worker_id,
            "messages": [{"role": "USER", "content": {"text": text}}]
        })
    }

    /// Registers a Direct COMMAND worker as an approval-gated tool.
    async fn register_command_tool(&self, tool_name: &str) -> Result<()> {
        let worker_id = self
            .jobworkerp
            .create_command_worker("agent_e2e_command")
            .await?
            .value;
        self.register_tool(tool_name, worker_id, "run").await
    }

    /// Registers a worker's `method` as an approval-gated tool.
    async fn register_tool(&self, tool_name: &str, worker_id: i64, method: &str) -> Result<()> {
        self.register_tool_with(tool_name, worker_id, method, json!({}))
            .await
    }

    /// Like `register_tool`, with more fields of the tool definition (`timeoutSecs`, ...).
    async fn register_tool_with(
        &self,
        tool_name: &str,
        worker_id: i64,
        method: &str,
        fields: Value,
    ) -> Result<()> {
        let (status, body) = self
            .send_json(
                "PUT",
                &format!("/v1/tools/{tool_name}"),
                tool_definition(worker_id, method, fields)?,
            )
            .await?;
        anyhow::ensure!(status == StatusCode::OK, "tool registration failed: {body}");
        Ok(())
    }

    /// Approves the only pending call of a chat and returns the resume response.
    async fn approve_pending(&self, pending: &Value) -> Result<(StatusCode, Value)> {
        let chat_id = pending["chatId"].as_str().context("chat ID")?;
        self.send_json(
            "POST",
            &format!("/v1/chats/{chat_id}/resume"),
            approval_of(pending),
        )
        .await
    }

    async fn shutdown(self) {
        self.jobworkerp.shutdown().await;
    }
}

async fn agent_server_app(
    endpoint: &str,
    directory: &Path,
    settings: &[(&str, &str)],
) -> Result<Router> {
    let skills_root = directory.join("skills");
    std::fs::create_dir_all(&skills_root)?;
    let mut environment = HashMap::from([
        ("AGENT_SERVER_ADDR".to_owned(), "127.0.0.1:0".to_owned()),
        ("AGENT_SERVER_GRPC_ENDPOINT".to_owned(), endpoint.to_owned()),
        (
            "AGENT_SERVER_AUTH_MODE".to_owned(),
            "local-no-token".to_owned(),
        ),
        (
            "AGENT_SERVER_SKILLS_ROOTS".to_owned(),
            skills_root.display().to_string(),
        ),
        (
            "AGENT_SERVER_TOOL_REGISTRY_PATH".to_owned(),
            directory.join("tools.json").display().to_string(),
        ),
    ]);
    environment.extend(
        settings
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned())),
    );
    let config = AgentServerConfig::parse(&environment)?;
    let rpc = connect_jobworkerp_rpc(endpoint.to_owned(), None).await?;
    let (_, app) = build_application(config, rpc).await?;
    Ok(app)
}

/// An approval-gated tool definition for `PUT /v1/tools/{name}`, with `fields` added or replaced.
fn tool_definition(worker_id: i64, method: &str, fields: Value) -> Result<Value> {
    let mut definition = json!({
        "description": "Runs a worker on the test host",
        "workerId": worker_id,
        "method": method,
        "requiresApproval": true
    });
    for (name, value) in fields.as_object().context("tool definition fields")? {
        definition[name] = value.clone();
    }
    Ok(definition)
}

/// The resume request approving the only pending call of a chat.
fn approval_of(pending: &Value) -> Value {
    json!({
        "resumeCapability": pending["resumeCapability"],
        "decisions": [{
            "callId": pending["pendingCalls"][0]["callId"],
            "decision": "approve"
        }]
    })
}

/// `(event name, event payload)` for each SSE frame.
fn sse_events(body: &[u8]) -> Vec<(String, Value)> {
    String::from_utf8_lossy(body)
        .split("\n\n")
        .filter_map(|frame| {
            let name = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?;
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            let envelope: Value = serde_json::from_str(data).ok()?;
            Some((name.to_owned(), envelope["event"].clone()))
        })
        .collect()
}

fn last_assistant_text(response: &Value) -> Option<&str> {
    response["messages"]
        .as_array()?
        .iter()
        .rev()
        .find(|message| message["role"] == "ASSISTANT")?["content"]["text"]
        .as_str()
}

/// The `jobId` of a call's result in a chat response's history.
fn tool_result_job_id<'a>(response: &'a Value, call_id: &str) -> Option<&'a str> {
    response["messages"]
        .as_array()?
        .iter()
        .filter_map(|message| message["content"]["toolResults"].as_array())
        .flatten()
        .find(|result| result["callId"] == call_id)?["jobId"]
        .as_str()
}

fn event_names(events: &[(String, Value)]) -> Vec<&str> {
    events.iter().map(|(name, _)| name.as_str()).collect()
}

fn tool_message_text(request: &Value) -> Option<&str> {
    request["messages"]
        .as_array()?
        .iter()
        .find(|message| message["role"] == "tool")?["content"]
        .as_str()
}

#[test]
fn nonstream_chat_completes_through_an_llm_worker() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![ScriptedReply::Text {
            content: "Hello world".to_owned(),
            reasoning: Some("SECRET_REASONING".to_owned()),
        }])
        .await?;

        let (status, response) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("say hello"))
            .await?;

        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["status"], "completed", "{response}");
        assert_eq!(last_assistant_text(&response), Some("Hello world"));
        assert!(!response.to_string().contains("SECRET_REASONING"));
        let requests = harness.provider.requests();
        assert_eq!(requests.len(), 1);
        assert_ne!(requests[0]["stream"], json!(true), "{}", requests[0]);
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn stream_chat_delivers_live_text_and_the_final_answer() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![ScriptedReply::Text {
            content: "Hello streaming world".to_owned(),
            reasoning: Some("SECRET_REASONING".to_owned()),
        }])
        .await?;

        let (status, body) = harness
            .send(
                "POST",
                "/v1/chats/stream",
                harness.chat_request("say hello"),
            )
            .await?;

        assert_eq!(status, StatusCode::OK);
        let events = sse_events(&body);
        let names = event_names(&events);
        assert_eq!(names.first(), Some(&"started"), "{names:?}");
        assert_eq!(names.last(), Some(&"completed"), "{names:?}");
        let streamed: String = events
            .iter()
            .filter(|(name, _)| name == "text_delta")
            .filter_map(|(_, event)| event["text"].as_str())
            .collect();
        assert_eq!(streamed, "Hello streaming world");
        assert!(!String::from_utf8_lossy(&body).contains("SECRET_REASONING"));
        let requests = harness.provider.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["stream"], json!(true));
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn approved_tool_call_runs_the_worker_and_returns_its_result_to_the_model() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-echo-1",
                "echo_tool",
                json!({"command": "echo", "args": ["hello-from-tool"]}),
            ),
            ScriptedReply::text("The command printed hello-from-tool."),
        ])
        .await?;
        harness.register_command_tool("echo_tool").await?;

        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run echo"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["status"], "approval_required", "{pending}");
        assert_eq!(pending["pendingCalls"][0]["callId"], "call-echo-1");
        let chat_id = pending["chatId"].as_str().context("chat ID")?;
        let resume_capability = pending["resumeCapability"]
            .as_str()
            .context("resume capability")?;

        let (status, completed) = harness
            .send_json(
                "POST",
                &format!("/v1/chats/{chat_id}/resume"),
                json!({
                    "resumeCapability": resume_capability,
                    "decisions": [{"callId": "call-echo-1", "decision": "approve"}]
                }),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(completed["status"], "completed", "{completed}");
        assert_eq!(
            last_assistant_text(&completed),
            Some("The command printed hello-from-tool.")
        );

        let requests = harness.provider.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(tool_result.contains("hello-from-tool"), "{tool_result}");
        // The caller can follow the job; the model never sees its ID.
        let job_id = tool_result_job_id(&completed, "call-echo-1").context("job ID")?;
        assert!(job_id.parse::<i64>()? > 0, "{job_id}");
        assert!(!requests[1].to_string().contains(job_id), "{}", requests[1]);
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn tool_registration_refused_by_jobworkerp_returns_the_reason() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![]).await?;
        let worker_id = harness
            .jobworkerp
            .create_command_worker("agent_e2e_refused_tool")
            .await?
            .value;
        // How the registry checks a definition is covered without jobworkerp; this checks how
        // jobworkerp's own answers for a missing Worker or method are reported.
        for (definition, reason) in [
            (
                tool_definition(worker_id + 1_000_000, "run", json!({}))?,
                "was not found",
            ),
            (
                tool_definition(worker_id, "no_such_method", json!({}))?,
                "method \"no_such_method\" was not found",
            ),
        ] {
            let (status, refused) = harness
                .send_json("PUT", "/v1/tools/refused_tool", definition)
                .await?;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
            assert_eq!(refused["error"]["code"], "invalid_tool", "{refused}");
            let message = refused["error"]["message"].as_str().context("message")?;
            assert!(message.contains(reason), "{message}");
        }

        let (status, listed) = harness.send_json("GET", "/v1/tools", json!({})).await?;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["tools"], json!([]), "{listed}");
        let (status, missing) = harness
            .send_json("DELETE", "/v1/tools/refused_tool", json!({}))
            .await?;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        assert_eq!(missing["error"]["code"], "tool_not_found", "{missing}");
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn rejected_tool_call_does_not_run_the_worker() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-echo-2",
                "echo_tool",
                json!({"command": "echo", "args": ["must-not-run"]}),
            ),
            ScriptedReply::text("The command was not run."),
        ])
        .await?;
        harness.register_command_tool("echo_tool").await?;

        let (_, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run echo"))
            .await?;
        let chat_id = pending["chatId"].as_str().context("chat ID")?;
        let (status, completed) = harness
            .send_json(
                "POST",
                &format!("/v1/chats/{chat_id}/resume"),
                json!({
                    "resumeCapability": pending["resumeCapability"],
                    "decisions": [{"callId": "call-echo-2", "decision": "reject"}]
                }),
            )
            .await?;

        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(completed["status"], "completed", "{completed}");
        let requests = harness.provider.requests();
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(!tool_result.contains("must-not-run"), "{tool_result}");
        assert!(
            tool_result.contains("approval was rejected"),
            "{tool_result}"
        );
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn streamed_tool_call_stops_for_approval_and_resumes() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![
            ScriptedReply::ToolCalls {
                preface: Some("Let me run that.".to_owned()),
                calls: vec![ScriptedToolCall {
                    id: "call-echo-3".to_owned(),
                    name: "echo_tool".to_owned(),
                    arguments: json!({"command": "echo", "args": ["streamed-tool"]}),
                }],
            },
            ScriptedReply::text("Done."),
        ])
        .await?;
        harness.register_command_tool("echo_tool").await?;

        let (status, body) = harness
            .send("POST", "/v1/chats/stream", harness.chat_request("run echo"))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let events = sse_events(&body);
        let (name, approval) = events.last().context("a terminal event")?;
        assert_eq!(name, "approval_required", "{events:?}");
        assert_eq!(approval["pending_calls"][0]["callId"], "call-echo-3");
        let chat_id = String::from_utf8_lossy(&body)
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .and_then(|data| serde_json::from_str::<Value>(data).ok())
            .and_then(|envelope| envelope["chatId"].as_str().map(ToOwned::to_owned))
            .context("chat ID")?;

        let (status, completed) = harness
            .send_json(
                "POST",
                &format!("/v1/chats/{chat_id}/resume"),
                json!({
                    "resumeCapability": approval["resume_capability"],
                    "decisions": [{"callId": "call-echo-3", "decision": "approve"}]
                }),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(last_assistant_text(&completed), Some("Done."));
        let requests = harness.provider.requests();
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(tool_result.contains("streamed-tool"), "{tool_result}");
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn approved_mcp_tool_call_receives_objects_and_integers_as_the_model_wrote_them() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // A tool running another function with caller-defined arguments.
        let mcp_server = MockMcpServer::start(vec![(
            "execute",
            json!({
                "type": "object",
                "properties": {
                    "arguments": {"type": "object"},
                    "timeoutSec": {"type": "integer"}
                },
                "required": ["arguments", "timeoutSec"]
            }),
        )])
        .await?;
        let tool_arguments = json!({
            "arguments": {"command": "ls", "args": ["-l"], "limit": 3},
            "timeoutSec": 30
        });
        let harness = Harness::start(vec![
            ScriptedReply::tool_call("call-mcp-1", "mcp_execute", tool_arguments.clone()),
            ScriptedReply::text("Executed."),
        ])
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_mcp_server_worker("agent_e2e_mcp", &mcp_server.url())
            .await?
            .value;
        harness
            .register_tool("mcp_execute", worker_id, "execute")
            .await?;

        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("execute ls"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["status"], "approval_required", "{pending}");
        let chat_id = pending["chatId"].as_str().context("chat ID")?;
        let (status, completed) = harness
            .send_json(
                "POST",
                &format!("/v1/chats/{chat_id}/resume"),
                json!({
                    "resumeCapability": pending["resumeCapability"],
                    "decisions": [{"callId": "call-mcp-1", "decision": "approve"}]
                }),
            )
            .await?;

        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(last_assistant_text(&completed), Some("Executed."));
        assert_eq!(
            mcp_server.received(),
            vec![("execute".to_owned(), tool_arguments)]
        );
        let requests = harness.provider.requests();
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(tool_result.contains("limit"), "{tool_result}");
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn mcp_tool_schema_reaches_the_model_and_its_errors_come_back_as_failed_results() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let input_schema = json!({
            "type": "object",
            "properties": {
                "server": {"type": "string", "description": "Registered server name"},
                "mode": {"type": "string", "enum": ["wait", "enqueue"]},
                "arguments": {"type": "object", "description": "Arguments of the function"}
            },
            "required": ["server", "mode"]
        });
        let mcp_server = MockMcpServer::start_with(vec![MockTool::new(
            "execute",
            input_schema.clone(),
            ToolBehavior::Error("server 'nowhere' is not registered".to_owned()),
        )])
        .await?;
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-mcp-error",
                "mcp_execute",
                json!({"server": "nowhere", "mode": "wait", "arguments": {}}),
            ),
            ScriptedReply::text("That server is not registered."),
        ])
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_mcp_server_worker("agent_e2e_mcp_error", &mcp_server.url())
            .await?
            .value;
        harness
            .register_tool("mcp_execute", worker_id, "execute")
            .await?;

        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run it"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");
        let requests = harness.provider.requests();
        let offered = requests[0]["tools"]
            .as_array()
            .context("tools offered to the model")?
            .iter()
            .find(|tool| tool["function"]["name"] == "mcp_execute")
            .context("the MCP tool is offered")?;
        assert_eq!(offered["function"]["parameters"], input_schema, "{offered}");

        let (status, completed) = harness.approve_pending(&pending).await?;

        assert_eq!(status, StatusCode::OK, "{completed}");
        let tool_result = completed["messages"]
            .as_array()
            .context("messages")?
            .iter()
            .find(|message| message["role"] == "TOOL")
            .context("tool message")?["content"]["toolResults"][0]
            .clone();
        assert_eq!(tool_result["isError"], true, "{tool_result}");
        assert!(
            tool_result.to_string().contains("is not registered"),
            "{tool_result}"
        );
        assert_eq!(mcp_server.received().len(), 1);
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn fixed_arguments_are_hidden_from_the_model_shown_to_the_approver_and_sent_to_the_mcp_tool()
-> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mcp_server = MockMcpServer::start(vec![(
            "run_command",
            json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string"},
                    "command": {"type": "string"}
                },
                "required": ["server", "command"]
            }),
        )])
        .await?;
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-fixed",
                "sandbox_command",
                json!({"command": "uptime"}),
            ),
            ScriptedReply::text("The sandbox is up."),
        ])
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_mcp_server_worker("agent_e2e_mcp_fixed", &mcp_server.url())
            .await?
            .value;
        harness
            .register_tool_with(
                "sandbox_command",
                worker_id,
                "run_command",
                json!({"fixedArguments": {"server": "sandbox"}}),
            )
            .await?;

        let (status, listed) = harness.send_json("GET", "/v1/tools", json!({})).await?;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(
            listed["tools"][0]["fixedArguments"],
            json!({"server": "sandbox"})
        );

        let (status, pending) = harness
            .send_json(
                "POST",
                "/v1/chats",
                harness.chat_request("check the sandbox"),
            )
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");
        let requests = harness.provider.requests();
        let offered = requests[0]["tools"]
            .as_array()
            .context("tools offered to the model")?
            .iter()
            .find(|tool| tool["function"]["name"] == "sandbox_command")
            .context("the tool is offered")?;
        assert_eq!(
            offered["function"]["parameters"]["properties"],
            json!({"command": {"type": "string"}}),
            "{offered}"
        );
        assert_eq!(
            pending["pendingCalls"][0]["arguments"],
            json!({"server": "sandbox", "command": "uptime"}),
            "{pending}"
        );

        let (status, completed) = harness.approve_pending(&pending).await?;

        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(
            mcp_server.received(),
            vec![(
                "run_command".to_owned(),
                json!({"server": "sandbox", "command": "uptime"})
            )]
        );
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn time_limit_leaves_the_mcp_tool_job_running_and_returns_its_job_id() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let mcp_server = MockMcpServer::start_with(vec![MockTool::new(
            "long_task",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
            ToolBehavior::Gated(release.clone()),
        )])
        .await?;
        let harness = Harness::start_with_settings(
            vec![ScriptedReply::tool_call(
                "call-long",
                "mcp_long_task",
                json!({"name": "backup"}),
            )],
            &[("AGENT_SERVER_CHAT_TIME_LIMIT_SECS", "2")],
        )
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_mcp_server_worker("agent_e2e_mcp_long", &mcp_server.url())
            .await?
            .value;
        harness
            .register_tool("mcp_long_task", worker_id, "long_task")
            .await?;
        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run the backup"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");

        // The resume gets a fresh time limit, which the MCP call outlasts.
        let (status, limited) = harness.approve_pending(&pending).await?;

        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{limited}");
        assert_eq!(limited["error"]["code"], "time_limit_exceeded");
        assert_eq!(limited["chatId"], pending["chatId"]);
        let unfinished = &limited["unfinishedCalls"][0];
        assert_eq!(unfinished["callId"], "call-long", "{limited}");
        assert_eq!(unfinished["name"], "mcp_long_task");
        let job_id = unfinished["jobId"].as_str().context("job ID text")?;
        assert!(job_id.parse::<i64>().is_ok_and(|id| id > 0), "{job_id}");
        assert_eq!(mcp_server.received().len(), 1);
        assert!(mcp_server.completed().is_empty());

        // The job was not cancelled: once the tool may finish, the call runs to the end.
        release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while mcp_server.completed().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .context("the MCP call left running did not finish")?;
        assert_eq!(
            mcp_server.completed(),
            vec![("long_task".to_owned(), json!({"name": "backup"}))]
        );
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn a_tool_job_past_its_timeout_comes_back_as_a_failed_result_and_the_chat_goes_on() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let mcp_server = MockMcpServer::start_with(vec![MockTool::new(
            "long_task",
            json!({"type": "object", "properties": {"name": {"type": "string"}}}),
            ToolBehavior::Gated(release.clone()),
        )])
        .await?;
        let harness = Harness::start(vec![
            ScriptedReply::tool_call("call-timeout", "mcp_long_task", json!({"name": "backup"})),
            ScriptedReply::text("The backup took too long."),
        ])
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_mcp_server_worker("agent_e2e_mcp_timeout", &mcp_server.url())
            .await?
            .value;
        harness
            // Long enough for the runner to reach the MCP server before the job times out.
            .register_tool_with(
                "mcp_long_task",
                worker_id,
                "long_task",
                json!({"timeoutSecs": 3}),
            )
            .await?;
        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run the backup"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");

        let (status, completed) = harness.approve_pending(&pending).await?;

        assert_eq!(status, StatusCode::OK, "{completed}");
        assert_eq!(completed["status"], "completed", "{completed}");
        assert_eq!(
            last_assistant_text(&completed),
            Some("The backup took too long.")
        );
        let requests = harness.provider.requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(tool_result.contains("timeout"), "{tool_result}");
        assert_eq!(mcp_server.received().len(), 1);
        release.notify_one();
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn turn_limit_from_the_environment_stops_the_chat_with_its_own_code() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start_with_settings(
            vec![ScriptedReply::tool_call(
                "call-echo-limit",
                "echo_tool",
                json!({"command": "echo", "args": ["one-turn"]}),
            )],
            &[("AGENT_SERVER_MAX_MODEL_TURNS", "1")],
        )
        .await?;
        harness.register_command_tool("echo_tool").await?;
        let (status, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run echo"))
            .await?;
        assert_eq!(status, StatusCode::OK, "{pending}");
        assert_eq!(pending["status"], "approval_required", "{pending}");

        // The approved call runs, but the chat used its only turn to ask for it.
        let (status, limited) = harness.approve_pending(&pending).await?;

        assert_eq!(status, StatusCode::BAD_GATEWAY, "{limited}");
        assert_eq!(limited["error"]["code"], "turn_limit_exceeded");
        assert_eq!(limited["chatId"], pending["chatId"]);
        assert_eq!(harness.provider.requests().len(), 1);
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn provider_failure_is_not_disclosed_to_the_client() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![ScriptedReply::HttpError {
            status: 500,
            body: "provider-internal-secret".to_owned(),
        }])
        .await?;

        let (status, body) = harness
            .send("POST", "/v1/chats", harness.chat_request("hello"))
            .await?;

        assert_eq!(status, StatusCode::BAD_GATEWAY);
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("backend_error"), "{body}");
        assert!(!body.contains("provider-internal-secret"), "{body}");
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn a_tool_job_is_reported_before_its_result_and_its_stored_result_is_found_by_that_id() -> Result<()>
{
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-echo-started",
                "echo_tool",
                json!({"command": "echo", "args": ["started-job"]}),
            ),
            ScriptedReply::text("Done."),
        ])
        .await?;
        let worker_id = harness
            .jobworkerp
            .create_command_worker_storing_results("agent_e2e_stored_command")
            .await?
            .value;
        harness
            .register_tool_with(
                "echo_tool",
                worker_id,
                "run",
                json!({"requiresApproval": false}),
            )
            .await?;

        let (status, body) = harness
            .send("POST", "/v1/chats/stream", harness.chat_request("run echo"))
            .await?;
        assert_eq!(status, StatusCode::OK);
        let events = sse_events(&body);
        let names = event_names(&events);
        let started = names
            .iter()
            .position(|name| *name == "tool_started")
            .context("a tool_started event")?;
        let result = names
            .iter()
            .position(|name| *name == "tool_result")
            .context("a tool_result event")?;
        assert!(started < result, "{names:?}");
        assert_eq!(
            names.iter().filter(|name| **name == "tool_started").count(),
            1
        );
        let started = &events[started].1;
        assert_eq!(started["call_id"], "call-echo-started");
        assert_eq!(started["name"], "echo_tool");
        let job_id = started["job_id"].as_str().context("job ID")?;
        let job_id_value = job_id.parse::<i64>()?;
        assert!(job_id_value > 0, "{job_id}");
        let (terminal, completed) = events.last().context("a terminal event")?;
        assert_eq!(terminal, "completed", "{names:?}");
        assert_eq!(
            tool_result_job_id(&completed["response"], "call-echo-started"),
            Some(job_id)
        );

        // The worker stores its results, so the job's result can be read by the reported ID.
        let stored = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let results = harness
                    .jobworkerp
                    .app
                    .job_result_app
                    .find_job_result_list_by_job_id(&JobId {
                        value: job_id_value,
                    })
                    .await?;
                if let Some(result) = results.into_iter().next() {
                    return anyhow::Ok(result);
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .context("the job result was not stored")??;
        assert_eq!(
            stored.data.map(|data| data.status),
            Some(ResultStatus::Success as i32)
        );
        harness.shutdown().await;
        Ok(())
    })
}

#[test]
fn an_approval_resumed_on_the_stream_reports_the_job_it_starts() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let harness = Harness::start(vec![
            ScriptedReply::tool_call(
                "call-echo-resumed",
                "echo_tool",
                json!({"command": "echo", "args": ["resumed-job"]}),
            ),
            ScriptedReply::text("Done."),
        ])
        .await?;
        harness.register_command_tool("echo_tool").await?;
        let (_, pending) = harness
            .send_json("POST", "/v1/chats", harness.chat_request("run echo"))
            .await?;
        assert_eq!(pending["status"], "approval_required", "{pending}");
        let chat_id = pending["chatId"].as_str().context("chat ID")?;

        let (status, body) = harness
            .send(
                "POST",
                &format!("/v1/chats/{chat_id}/resume/stream"),
                approval_of(&pending),
            )
            .await?;
        assert_eq!(status, StatusCode::OK);
        let events = sse_events(&body);
        let names = event_names(&events);
        assert_eq!(
            &names[..3],
            ["started", "tool_started", "tool_result"],
            "{names:?}"
        );
        assert!(!names.contains(&"tool_call"), "{names:?}");
        assert_eq!(names.last(), Some(&"completed"), "{names:?}");
        let job_id = events[1].1["job_id"].as_str().context("job ID")?;
        assert_eq!(events[1].1["call_id"], "call-echo-resumed");
        assert!(job_id.parse::<i64>()? > 0, "{job_id}");
        assert_eq!(
            tool_result_job_id(&events[events.len() - 1].1["response"], "call-echo-resumed"),
            Some(job_id)
        );
        let requests = harness.provider.requests();
        let tool_result = tool_message_text(&requests[1]).context("tool message")?;
        assert!(tool_result.contains("resumed-job"), "{tool_result}");
        harness.shutdown().await;
        Ok(())
    })
}
