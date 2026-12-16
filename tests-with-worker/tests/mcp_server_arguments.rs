//! An MCP_SERVER runner worker must send each tool argument with the type its inputSchema
//! declares: free-form objects as JSON objects, integers as numbers, and required fields even
//! with their default values.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use app::app::function::FunctionApp;
use app::app::function::stream_result::ResultStreamMode;
use futures::StreamExt;
use infra_utils::infra::test::TEST_RUNTIME;
use proto::jobworkerp::data::ResultStatus;
use serde_json::{Value, json};
use tests_with_worker::jobworkerp_server::InProcessJobworkerp;
use tests_with_worker::mock_mcp_server::{MockMcpServer, ReceivedCall};

const TOOL: &str = "echo_arguments";

/// The shape of a tool that runs another function with caller-defined arguments.
fn tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "arguments": {"type": "object", "description": "Any JSON object"},
            "timeoutSec": {"type": "integer"},
            "retries": {"type": "integer"},
            "dryRun": {"type": "boolean"},
            "label": {"type": "string"},
            "tags": {"type": "array", "items": {"type": "string"}},
            "headers": {"type": "object", "additionalProperties": {"type": "string"}}
        },
        "required": ["arguments", "timeoutSec", "dryRun", "label"]
    })
}

/// Calls the MCP worker as a JSON function call (the path of `FunctionService.Call`) and
/// returns the calls the MCP server received.
async fn call_with(arguments: Value) -> Result<Vec<ReceivedCall>> {
    let mcp_server = MockMcpServer::start(vec![(TOOL, tool_schema())]).await?;
    let jobworkerp = InProcessJobworkerp::start().await?;
    jobworkerp
        .create_mcp_server_worker("mcp_arguments_tool", &mcp_server.url())
        .await?;

    let results = jobworkerp
        .app
        .function_app
        .handle_worker_call_for_front(
            Arc::new(HashMap::new()),
            // A function with methods is named `<worker>___<method>`.
            &format!("mcp_arguments_tool___{TOOL}"),
            arguments,
            None,
            30,
            false,
            ResultStreamMode::Chunks,
        )
        .collect::<Vec<_>>()
        .await;
    jobworkerp.shutdown().await;

    let result = results.into_iter().next().context("a function result")??;
    anyhow::ensure!(
        result.status == Some(ResultStatus::Success as i32),
        "the MCP tool call failed: {result:?}"
    );
    Ok(mcp_server.received())
}

#[test]
fn free_form_objects_and_integers_arrive_with_their_declared_types() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let written = json!({
            "arguments": {"command": "ls", "args": ["-l"], "timeoutSec": 30, "ratio": 0.5},
            "timeoutSec": 30,
            "retries": 2,
            "dryRun": true,
            "label": "list",
            "tags": ["a", "b"],
            "headers": {"x-request-id": "abc"}
        });

        let received = call_with(written.clone()).await?;

        assert_eq!(received, vec![(TOOL.to_owned(), written)]);
        Ok(())
    })
}

#[test]
fn required_defaults_are_sent_and_unset_optional_fields_are_not() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let written = json!({
            "arguments": {},
            "timeoutSec": 0,
            "dryRun": false,
            "label": ""
        });

        let received = call_with(written.clone()).await?;

        assert_eq!(received, vec![(TOOL.to_owned(), written)]);
        Ok(())
    })
}
