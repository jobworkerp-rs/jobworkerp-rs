//! End-to-end checks that callers needing one result receive the whole stream,
//! and that long streams stay cancellable, with a real worker.
//!
//! The COMMAND tests need Redis only. The SANDBOX tests additionally need
//! Linux/KVM, the microsandbox runtime and the alpine:3.21 image, so they are
//! ignored by default. Run them with:
//! `TEST_REDIS_URL=redis://127.0.0.1:16389 UV_VENV_CLEAR=1 cargo test -p tests-with-worker --test stream_collect_e2e_test -- --ignored --test-threads=1 --nocapture`

use anyhow::{Context, Result, ensure};
use app::app::function::FunctionApp;
use app_wrapper::workflow::definition::workflow::{self, RunJobWorker, RunTaskConfiguration};
use futures::StreamExt;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::jobworkerp::runner::CommandArgs;
use prost::Message;
use proto::jobworkerp::data::{
    ResponseType, RunnerId, StreamErrorCode, StreamingType, WorkerData, result_output_item,
};
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tests_with_worker::{
    SANDBOX_TEST_IMAGE, create_sandbox_test_worker, run_streaming_task, start_test_worker,
    start_test_worker_with_sandbox,
};
use tokio::time::{Duration, Instant, timeout};

/// Writes stdout and stderr in separate, delayed chunks so the stream has
/// several output items before the exit.
const SPLIT_OUTPUT_SCRIPT: &str = "printf a; sleep 0.3; printf b >&2; sleep 0.3; printf c";

fn sandbox_settings_json() -> Value {
    json!({
        "vm": {"image": SANDBOX_TEST_IMAGE, "cpus": 1, "memory_mib": 512, "root_disk_mib": 1024},
        "allowed_images": [SANDBOX_TEST_IMAGE]
    })
}

fn sandbox_tool_arguments() -> serde_json::Map<String, Value> {
    json!({
        "settings": sandbox_settings_json(),
        "arguments": {"command": "sh", "args": ["-c", SPLIT_OUTPUT_SCRIPT]}
    })
    .as_object()
    .cloned()
    .unwrap()
}

fn assert_collected_sandbox_exit(value: &Value) -> Result<()> {
    let exit = value
        .get("exit")
        .with_context(|| format!("collected SANDBOX result has no exit: {value}"))?;
    // proto3 JSON omits the default exit code 0.
    ensure!(
        exit.get("exitCode").is_none_or(|code| code == &json!(0)),
        "exit code: {value}"
    );
    ensure!(exit["stdout"] == json!("ac"), "stdout: {value}");
    ensure!(exit["stderr"] == json!("b"), "stderr: {value}");
    Ok(())
}

#[test]
fn command_tool_call_returns_every_streamed_line() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let handle = start_test_worker(app.clone()).await?;
        let result = async {
            let arguments = json!({
                "command": "sh",
                "args": ["-c", "echo one; sleep 0.3; echo two"]
            })
            .as_object()
            .cloned();
            let enqueued = timeout(
                Duration::from_secs(10),
                app.function_app.enqueue_function_for_llm(
                    Arc::new(HashMap::new()),
                    "COMMAND",
                    arguments,
                    30,
                ),
            )
            .await??;
            ensure!(
                enqueued.is_streaming,
                "COMMAND tool calls stream internally"
            );
            let value = timeout(
                Duration::from_secs(30),
                app.function_app.await_function_result(
                    enqueued.result_handle.context("missing result handle")?,
                    &enqueued.runner_name,
                    enqueued.using.as_deref(),
                ),
            )
            .await??;
            // Every streamed line is in the result (COMMAND streams each line
            // without its newline), not only the last one.
            ensure!(value["stdout"] == json!("onetwo"), "result: {value}");
            Ok(())
        }
        .await;
        handle.shutdown().await;
        result
    })
}

#[test]
#[ignore = "requires Redis, Linux/KVM, microsandbox runtime and alpine:3.21 image"]
fn sandbox_tool_calls_return_the_whole_output() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let handle = start_test_worker_with_sandbox(app.clone()).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let result = async {
            let meta = Arc::new(HashMap::new());

            // Non-streaming chat tool call and MCP call_tool (MCP_STREAMING=false)
            // accept the streaming-only SANDBOX run.
            let value = timeout(
                Duration::from_secs(180),
                app.function_app.call_function_for_llm(
                    meta.clone(),
                    "SANDBOX",
                    Some(sandbox_tool_arguments()),
                    120,
                ),
            )
            .await
            .context("non-streaming tool call timed out")??;
            assert_collected_sandbox_exit(&value).context("call_function_for_llm")?;

            // Streaming chat tool call (enqueue, then await).
            let enqueued = app
                .function_app
                .enqueue_function_for_llm(
                    meta.clone(),
                    "SANDBOX",
                    Some(sandbox_tool_arguments()),
                    120,
                )
                .await?;
            let value = timeout(
                Duration::from_secs(180),
                app.function_app.await_function_result(
                    enqueued.result_handle.context("missing result handle")?,
                    &enqueued.runner_name,
                    enqueued.using.as_deref(),
                ),
            )
            .await
            .context("streaming tool call timed out")??;
            assert_collected_sandbox_exit(&value).context("await_function_result")?;

            // MCP call_tool with MCP_STREAMING=true: the terminal item carries the
            // collected result as JSON text.
            let results: Vec<_> = timeout(
                Duration::from_secs(180),
                app.function_app
                    .call_function_for_llm_streaming(
                        meta.clone(),
                        "SANDBOX",
                        Some(sandbox_tool_arguments()),
                        120,
                    )
                    .collect::<Vec<_>>(),
            )
            .await
            .context("MCP streaming call timed out")?;
            let terminal = results
                .into_iter()
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .find(|result| result.last_info.is_some())
                .context("no terminal item")?;
            let value: Value = serde_json::from_str(&terminal.output)
                .with_context(|| format!("terminal output: {:?}", terminal.output))?;
            assert_collected_sandbox_exit(&value).context("call_function_for_llm_streaming")?;

            // A method that needs client input cannot run as a tool.
            let error = app
                .function_app
                .call_function_for_llm(
                    meta,
                    "SANDBOX___run_with_client",
                    Some(sandbox_tool_arguments()),
                    120,
                )
                .await
                .expect_err("run_with_client must be rejected");
            ensure!(
                error.to_string().contains("requires client stream input"),
                "{error:#}"
            );
            Ok(())
        }
        .await;
        handle.shutdown().await;
        result
    })
}

#[test]
#[ignore = "requires Redis, Linux/KVM, microsandbox runtime and alpine:3.21 image"]
fn sandbox_workflow_streaming_await_reads_the_whole_output() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let (worker_id, worker_name) = create_sandbox_test_worker(&app, "sandbox_wf").await?;
        let handle = start_test_worker_with_sandbox(app.clone()).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let result = async {
            let run = RunTaskConfiguration::Worker(workflow::RunWorker {
                await_: true,
                worker: RunJobWorker {
                    name: worker_name.clone(),
                    arguments: json!({"command": "sh", "args": ["-c", SPLIT_OUTPUT_SCRIPT]})
                        .as_object()
                        .cloned()
                        .unwrap(),
                    using: None,
                },
            });
            let output = run_streaming_task(
                &app,
                run,
                "sandbox_streaming_task",
                Duration::from_secs(180),
            )
            .await?;
            assert_collected_sandbox_exit(&output)
        }
        .await;
        let _ = app.worker_app.delete(&worker_id).await;
        handle.shutdown().await;
        result
    })
}

#[test]
#[ignore = "takes about 35 seconds: the stream must outlive JobData.timeout + 30s"]
fn long_stream_stays_cancellable_past_the_job_timeout() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: format!("long_stream_{}", app.job_app.generate_job_id()?.value),
                runner_id: Some(RunnerId { value: 1 }), // COMMAND
                response_type: ResponseType::Direct as i32,
                broadcast_results: true,
                ..Default::default()
            })
            .await?;
        let handle = start_test_worker(app.clone()).await?;
        tokio::time::sleep(Duration::from_millis(500)).await;

        let result = async {
            // JobData.timeout = 1s is the inter-chunk gap for streams. The job
            // must stay cancellable past JobData.timeout + 30s, so cancel at 34s.
            let args = CommandArgs {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    "i=0; while [ $i -lt 150 ]; do echo tick; sleep 0.3; i=$((i+1)); done".into(),
                ],
                ..Default::default()
            };
            let (job_id, _, stream) = app
                .job_app
                .enqueue_job(
                    Arc::new(HashMap::new()),
                    Some(&worker_id),
                    None,
                    args.encode_to_vec(),
                    None,
                    0,
                    0,
                    1000,
                    None,
                    StreamingType::Response,
                    None,
                    None,
                )
                .await?;
            let mut stream = stream.context("COMMAND must return a response stream")?;
            let started = Instant::now();
            let cancel_at = Duration::from_secs(34);
            let mut cancelled_requested = false;
            let end = loop {
                let item = timeout(Duration::from_secs(5), stream.next())
                    .await
                    .context("stream stalled")?
                    .context("stream ended without an End item")?;
                if !cancelled_requested && started.elapsed() >= cancel_at {
                    ensure!(
                        app.job_app.delete_job(&job_id).await?,
                        "cancel was not accepted"
                    );
                    cancelled_requested = true;
                }
                if let Some(result_output_item::Item::End(trailer)) = item.item {
                    break trailer;
                }
            };
            ensure!(
                cancelled_requested,
                "stream ended before the cancel at {cancel_at:?}"
            );
            let error = proto::stream_error::inspect_end(&end);
            ensure!(
                matches!(
                    error,
                    proto::stream_error::StreamErrorOutcome::Failed(ref e)
                        if e.code == StreamErrorCode::Cancelled as i32
                ),
                "expected a cancelled End after {:?}, got {error:?}",
                started.elapsed()
            );
            // The command would run 45s; ending well before proves the cancel stopped it.
            ensure!(
                started.elapsed() < Duration::from_secs(42),
                "cancel took effect too late: {:?}",
                started.elapsed()
            );
            Ok(())
        }
        .await;
        let _ = app.worker_app.delete(&worker_id).await;
        handle.shutdown().await;
        result
    })
}
