//! The Agent Server as its own process, apart from the jobworkerp that runs its tools: when it is
//! killed in the middle of a tool job, the job still finishes and its stored result can be read
//! by the job ID the Agent Server reported.

use std::time::Duration;

use anyhow::{Context, Result};
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::{ServerProcess, workspace_binary};
use proto::jobworkerp::data::ResultStatus;
use serde_json::{Value, json};
use tests_with_worker::jobworkerp_server::InProcessJobworkerp;
use tests_with_worker::mock_llm_provider::{MOCK_GENAI_MODEL, MockLlmProvider, ScriptedReply};
use tests_with_worker::sse::sse_events;

/// Long enough to kill the Agent Server while the job runs.
const TOOL_COMMAND: &str = "sleep 3; echo finished";

/// Reads the SSE stream of `response` until its `tool_started` event and returns that event.
async fn tool_started(mut response: reqwest::Response) -> Result<Value> {
    let mut body = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await?
            .context("the stream ended before a tool_started event")?;
        body.extend_from_slice(&chunk);
        if let Some((_, event)) = sse_events(&body)
            .into_iter()
            .find(|(name, _)| name == "tool_started")
        {
            return Ok(event);
        }
    }
}

#[test]
fn a_tool_job_finishes_and_its_result_is_found_after_the_agent_server_is_killed() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let jobworkerp = InProcessJobworkerp::start().await?;
        let provider = MockLlmProvider::start(vec![
            ScriptedReply::tool_call(
                "call-slow",
                "slow_tool",
                json!({"command": "sh", "args": ["-c", TOOL_COMMAND]}),
            ),
            ScriptedReply::text("Done."),
        ])
        .await?;
        let llm_worker_id = jobworkerp
            .create_genai_llm_worker("agent_process_llm", MOCK_GENAI_MODEL, provider.base_url())
            .await?
            .value;
        let tool_worker_id = jobworkerp
            .create_command_worker_storing_results("agent_process_command")
            .await?
            .value;

        // The tool registry goes to the process's own temporary directory.
        let mut agent_server = ServerProcess::spawn_listening_at(
            &workspace_binary("agent-server"),
            "AGENT_SERVER_ADDR",
            &[
                ("AGENT_SERVER_GRPC_ENDPOINT", &jobworkerp.endpoint()),
                ("AGENT_SERVER_AUTH_MODE", "local-no-token"),
            ],
        );
        let client = reqwest::Client::new();
        let registered = client
            .put(format!("{}/v1/tools/slow_tool", agent_server.url()))
            .json(&json!({
                "description": "Runs a command on the test host",
                "workerId": tool_worker_id,
                "method": "run",
                "requiresApproval": false
            }))
            .send()
            .await?;
        anyhow::ensure!(
            registered.status().is_success(),
            "tool registration failed: {}",
            registered.text().await?
        );

        let stream = client
            .post(format!("{}/v1/chats/stream", agent_server.url()))
            .json(&json!({
                "llmWorkerId": llm_worker_id,
                "messages": [{"role": "USER", "content": {"text": "run the slow command"}}]
            }))
            .send()
            .await?
            .error_for_status()?;
        let started = tokio::time::timeout(Duration::from_secs(30), tool_started(stream))
            .await
            .context("no tool_started event")??;
        assert_eq!(started["call_id"], "call-slow", "{started}");
        let job_id: i64 = started["job_id"].as_str().context("job ID")?.parse()?;

        // Killed while the job runs: nothing is stored yet.
        assert!(jobworkerp.stored_results(job_id).await?.is_empty());
        agent_server.signal("KILL");
        let status = agent_server
            .wait_for_exit(Duration::from_secs(10))
            .context("the Agent Server did not stop")?;
        assert!(!status.success(), "{status:?}");

        let stored = jobworkerp
            .wait_for_stored_result(job_id, Duration::from_secs(30))
            .await?;
        assert_eq!(
            stored.data.map(|data| data.status),
            Some(ResultStatus::Success as i32)
        );
        jobworkerp.shutdown().await;
        Ok(())
    })
}
