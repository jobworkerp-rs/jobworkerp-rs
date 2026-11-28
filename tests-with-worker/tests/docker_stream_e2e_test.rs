//! End-to-end checks of the DOCKER `run_stream` method with a real worker:
//! as a function call and as a workflow `run.container` with `useStreaming`.
//!
//! Requires Redis and a Docker daemon with the busybox image available.
//! Run with:
//! `TEST_REDIS_URL=redis://127.0.0.1:16389 UV_VENV_CLEAR=1 cargo test -p tests-with-worker --test docker_stream_e2e_test -- --ignored --test-threads=1`

use anyhow::{Context, Result, ensure};
use app::app::function::FunctionApp;
use app_wrapper::workflow::definition::workflow::{
    ContainerConfiguration, ProcessReturnType, RunContainer, RunTaskConfiguration,
};
use infra_utils::infra::test::TEST_RUNTIME;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc};
use tests_with_worker::{run_streaming_task, start_test_worker};
use tokio::time::{Duration, timeout};

const IMAGE: &str = "busybox:latest";
const SCRIPT: &str = "printf a; sleep 0.3; echo b >&2; printf c";

#[test]
#[ignore = "Requires Docker daemon"]
fn docker_run_stream_as_a_function_returns_the_whole_output() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let handle = start_test_worker(app.clone()).await?;
        let result = async {
            let arguments = json!({
                "settings": {},
                "arguments": {"image": IMAGE, "cmd": ["sh", "-c", SCRIPT]}
            });
            // run_stream is streaming-only, so the tool call runs it as an
            // internal stream and collects the output.
            let value = timeout(
                Duration::from_secs(120),
                app.function_app.call_function_for_llm(
                    Arc::new(HashMap::new()),
                    "DOCKER___run_stream",
                    arguments.as_object().cloned(),
                    60,
                ),
            )
            .await
            .context("tool call timed out")??;
            let exit = value
                .get("exit")
                .with_context(|| format!("no exit: {value}"))?;
            ensure!(exit["stdout"] == json!("ac"), "result: {value}");
            ensure!(exit["stderr"] == json!("b\n"), "result: {value}");
            ensure!(exit["exitCode"] == json!(0), "result: {value}");
            Ok(())
        }
        .await;
        handle.shutdown().await;
        result
    })
}

#[test]
#[ignore = "Requires Docker daemon"]
fn workflow_run_container_streams_with_run_stream() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let handle = start_test_worker(app.clone()).await?;
        let result = async {
            let output = run_streaming_container(&app, ProcessReturnType::All).await?;
            // Exit code 0 is readable, and the output is the whole stream.
            ensure!(
                output == json!({"code": 0, "stdout": "ac", "stderr": "b\n"}),
                "output: {output}"
            );
            let output = run_streaming_container(&app, ProcessReturnType::Code).await?;
            ensure!(output == json!(0), "output: {output}");
            Ok(())
        }
        .await;
        handle.shutdown().await;
        result
    })
}

async fn run_streaming_container(
    app: &Arc<app::module::AppModule>,
    return_: ProcessReturnType,
) -> Result<Value> {
    let run = RunTaskConfiguration::Container(RunContainer {
        await_: true,
        return_,
        container: ContainerConfiguration {
            image: IMAGE.to_string(),
            command: vec!["sh".to_string(), "-c".to_string(), SCRIPT.to_string()],
            entrypoint: Vec::new(),
            env: HashMap::new(),
            success_exit_codes: Vec::new(),
            timeout_sec: None,
            treat_nonzero_as_error: None,
            user: None,
            working_dir: None,
        },
    });
    run_streaming_task(app, run, "docker_streaming_task", Duration::from_secs(120)).await
}

/// Runs `cat` through `run_with_client` as EnqueueWithClientStream does, in
/// both runner types. The input arrives after a pause longer than the job
/// timeout, which bounds the gap between outputs of other streaming methods
/// but must not cut off a session waiting for input.
#[test]
#[ignore = "Requires Docker daemon"]
fn docker_run_with_client_echoes_client_input_through_the_worker() -> Result<()> {
    use futures::StreamExt;
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
    use jobworkerp_runner::jobworkerp::runner::{
        DockerArgs, DockerRunnerSettings, DockerStreamResult, docker_stream_result,
    };
    use prost::Message;
    use proto::jobworkerp::data::{
        ResponseType, RunnerId, RunnerType, WorkerData, result_output_item::Item,
    };

    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        let handle = start_test_worker(app.clone()).await?;
        let result = async {
            for use_static in [false, true] {
                let settings = DockerRunnerSettings {
                    from_image: use_static.then(|| IMAGE.to_string()),
                    ..Default::default()
                };
                let worker_id = app
                    .worker_app
                    .create(&WorkerData {
                        name: format!(
                            "docker_run_with_client_{use_static}_{}",
                            app.job_app.generate_job_id()?.value
                        ),
                        runner_id: Some(RunnerId {
                            value: RunnerType::Docker as i64,
                        }),
                        runner_settings: ProstMessageCodec::serialize_message(&settings)?,
                        use_static,
                        response_type: ResponseType::Direct as i32,
                        ..Default::default()
                    })
                    .await?;
                let worker = app
                    .worker_app
                    .find(&worker_id)
                    .await?
                    .context("worker not found")?;
                let job_id = app.job_app.generate_job_id()?;
                let args = ProstMessageCodec::serialize_message(&DockerArgs {
                    image: Some(IMAGE.to_string()),
                    cmd: vec!["cat".to_string()],
                    ..Default::default()
                })?;
                let (_, result) = app
                    .job_app
                    .enqueue_job_with_client_stream(
                        Arc::new(HashMap::new()),
                        worker,
                        args,
                        None,
                        0,
                        0,
                        1000,
                        job_id,
                        Some("run_with_client".to_string()),
                        None,
                    )
                    .await?;
                let (result, stream) = result.into_parts();
                tokio::spawn(result);
                let stream = stream.context("a Direct streaming job returns its stream")?;

                tokio::time::sleep(Duration::from_millis(1500)).await;
                app.feed_publisher
                    .publish_feed(&job_id, b"hello\n".to_vec(), false)
                    .await?;
                app.feed_publisher
                    .publish_feed(&job_id, Vec::new(), true)
                    .await?;

                let items: Vec<_> = timeout(Duration::from_secs(120), stream.collect())
                    .await
                    .context("session did not end")?;
                let mut text = String::new();
                let mut end_error = None;
                for item in items {
                    match item.item {
                        Some(Item::Data(bytes)) => {
                            if let Some(docker_stream_result::Result::Output(output)) =
                                DockerStreamResult::decode(bytes.as_slice())?.result
                            {
                                text.push_str(&String::from_utf8_lossy(&output.data));
                            }
                        }
                        Some(Item::End(trailer)) => end_error = Some(trailer.error),
                        _ => {}
                    }
                }
                ensure!(text.contains("hello"), "use_static={use_static}: {text:?}");
                ensure!(
                    end_error == Some(None),
                    "use_static={use_static}: the session must end normally: {end_error:?}"
                );
            }
            Ok(())
        }
        .await;
        handle.shutdown().await;
        result
    })
}
