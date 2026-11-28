//! Docker daemon tests for the `run_stream` method and for stopping processes
//! in both runner types.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use futures::stream::BoxStream;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use prost::Message;
use proto::jobworkerp::data::{
    JobData, JobId, ResultOutputItem, StreamErrorCode, WorkerId, result_output_item::Item,
};
use tokio_util::sync::CancellationToken;

use super::labels::{LABEL_JOB_ID, LABEL_MODE, LABEL_RUNNER, LABEL_WORKER_ID};
use super::*;
use crate::jobworkerp::runner::{DockerResult, DockerStreamResult, docker_stream_result};
use crate::runner::cancellation::CancelMonitoring;
use crate::runner::test_common::mock::MockCancellationManager;

const IMAGE: &str = "busybox:latest";

/// Cancellation helper whose token the test controls.
fn helper(token: &CancellationToken) -> CancelMonitoringHelper {
    CancelMonitoringHelper::new(Box::new(MockCancellationManager::new_with_token(
        token.clone(),
    )))
}

fn args(cmd: &[&str]) -> DockerArgs {
    DockerArgs {
        image: Some(IMAGE.to_string()),
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

/// A command that reports it started and then keeps running.
fn started_sleeper() -> DockerArgs {
    args(&["sh", "-c", "echo started; sleep 300"])
}

fn encode(args: &DockerArgs) -> Vec<u8> {
    ProstMessageCodec::serialize_message(args).unwrap()
}

async fn exec_runner(token: &CancellationToken) -> DockerExecRunner {
    let mut runner = DockerExecRunner::new_with_cancel_monitoring(helper(token));
    runner
        .load(
            ProstMessageCodec::serialize_message(&DockerRunnerSettings {
                from_image: Some(IMAGE.to_string()),
                ..Default::default()
            })
            .unwrap(),
        )
        .await
        .expect("load exec runner");
    runner
}

fn docker() -> Docker {
    connect_docker_with_timeout(DEFAULT_DOCKER_TIMEOUT_SEC).unwrap()
}

/// Start time of the container's main process; changes on every restart.
async fn started_at(container_id: &str) -> Option<String> {
    docker()
        .inspect_container(container_id, None)
        .await
        .ok()
        .and_then(|i| i.state)
        .and_then(|s| s.started_at)
}

/// Output of `ps` in the container, to see whether a process is still running.
async fn processes(runner: &mut DockerExecRunner) -> String {
    let token = CancellationToken::new();
    runner.cancel_helper = Some(helper(&token));
    let (result, _) = runner
        .run(&encode(&args(&["ps"])), HashMap::new(), None)
        .await;
    let result: DockerResult = ProstMessageCodec::deserialize_message(&result.unwrap()).unwrap();
    result.stdout.unwrap_or_default()
}

enum Received {
    Output {
        stream: String,
        data: Vec<u8>,
        at: Instant,
    },
    Exit {
        exit_code: Option<i32>,
        at: Instant,
    },
    End {
        error: Option<i32>,
    },
}

async fn next(stream: &mut BoxStream<'static, ResultOutputItem>) -> Option<Received> {
    let item = tokio::time::timeout(Duration::from_secs(60), stream.next())
        .await
        .expect("stream stalled")?;
    Some(match item.item {
        Some(Item::Data(bytes)) => match DockerStreamResult::decode(bytes.as_slice())
            .unwrap()
            .result
            .unwrap()
        {
            docker_stream_result::Result::Output(o) => Received::Output {
                stream: o.stream,
                data: o.data,
                at: Instant::now(),
            },
            docker_stream_result::Result::Exit(e) => Received::Exit {
                exit_code: e.exit_code,
                at: Instant::now(),
            },
        },
        Some(Item::End(trailer)) => Received::End {
            error: trailer.error.map(|e| e.code),
        },
        other => panic!("unexpected item {other:?}"),
    })
}

async fn drain(stream: &mut BoxStream<'static, ResultOutputItem>) -> Vec<Received> {
    let mut items = Vec::new();
    while let Some(item) = next(stream).await {
        items.push(item);
    }
    items
}

async fn start_stream(
    runner: &mut impl RunnerTrait,
    args: &DockerArgs,
) -> BoxStream<'static, ResultOutputItem> {
    runner
        .run_stream(&encode(args), HashMap::new(), Some(METHOD_RUN_STREAM))
        .await
        .expect("run_stream starts")
}

fn output_of(items: &[Received], name: &str) -> Vec<u8> {
    items
        .iter()
        .filter_map(|item| match item {
            Received::Output { stream, data, .. } if stream == name => Some(data.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

fn end_error(items: &[Received]) -> Option<i32> {
    match items.last() {
        Some(Received::End { error }) => *error,
        _ => panic!("stream did not end with End"),
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn output_is_streamed_before_the_process_exits_in_both_modes() {
    let token = CancellationToken::new();
    let script = args(&[
        "sh",
        "-c",
        "printf a; sleep 2; echo b >&2; printf '\\377\\000'",
    ]);
    let mut run_mode = DockerRunner::new_with_cancel_monitoring(helper(&token));
    let mut exec_mode = exec_runner(&token).await;
    for mode in [RUN_MODE, EXEC_MODE] {
        // Read right away, so the arrival times reflect when the output was written.
        let mut stream = if mode == RUN_MODE {
            start_stream(&mut run_mode, &script).await
        } else {
            start_stream(&mut exec_mode, &script).await
        };
        let items = drain(&mut stream).await;
        let first_output = items.iter().find_map(|item| match item {
            Received::Output { at, .. } => Some(*at),
            _ => None,
        });
        let exit = items.iter().find_map(|item| match item {
            Received::Exit { exit_code, at } => Some((*exit_code, *at)),
            _ => None,
        });
        let (exit_code, exit_at) = exit.expect("exit item");
        assert_eq!(exit_code, Some(0));
        // "a" has no newline and still arrives while the command sleeps.
        assert!(exit_at.duration_since(first_output.unwrap()) >= Duration::from_secs(1));
        // Raw bytes (non-UTF-8, NUL) are kept and stderr is separated.
        assert_eq!(output_of(&items, "stdout"), b"a\xff\x00");
        assert_eq!(output_of(&items, "stderr"), b"b\n");
        assert_eq!(end_error(&items), None);
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn collected_stream_matches_the_run_result() -> Result<()> {
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    let script = args(&["sh", "-c", "echo out1; echo err >&2; echo out2"]);
    let (run_result, _) = runner.run(&encode(&script), HashMap::new(), None).await;
    let run_result: DockerResult = ProstMessageCodec::deserialize_message(&run_result?)?;

    let stream = start_stream(&mut runner, &script).await;
    let (bytes, _) = runner
        .collect_stream(stream, Some(METHOD_RUN_STREAM))
        .await?;
    let docker_stream_result::Result::Exit(exit) = DockerStreamResult::decode(bytes.as_slice())?
        .result
        .unwrap()
    else {
        panic!("expected a collected exit");
    };
    assert_eq!(exit.stdout, run_result.stdout);
    assert_eq!(exit.stderr, run_result.stderr);
    assert_eq!(exit.exit_code, Some(0));
    Ok(())
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn nonzero_exit_reports_the_exit_and_fails_only_when_requested() {
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    for (treat_nonzero_as_error, expected) in [
        (false, None),
        (true, Some(StreamErrorCode::ExecutionFailed as i32)),
    ] {
        let mut script = args(&["sh", "-c", "exit 3"]);
        script.treat_nonzero_as_error = treat_nonzero_as_error;
        let items = drain(&mut start_stream(&mut runner, &script).await).await;
        assert!(items.iter().any(|item| matches!(
            item,
            Received::Exit {
                exit_code: Some(3),
                ..
            }
        )));
        assert_eq!(end_error(&items), expected);
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn run_mode_cancel_timeout_and_drop_remove_the_container() {
    let labels_of = |id: String| async move {
        docker()
            .inspect_container(&id, None)
            .await
            .ok()
            .and_then(|i| i.config)
            .and_then(|c| c.labels)
    };
    let sleeper = args(&["sleep", "300"]);

    // Cancellation
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    runner
        .setup_cancellation_monitoring(
            JobId { value: 42 },
            &JobData {
                worker_id: Some(WorkerId { value: 7 }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut stream = start_stream(&mut runner, &sleeper).await;
    let id = latest_container_with_label(LABEL_JOB_ID, "42")
        .await
        .expect("labeled container");
    let labels = labels_of(id.clone()).await.unwrap();
    assert_eq!(labels[LABEL_RUNNER], "DOCKER");
    assert_eq!(labels[LABEL_MODE], "run");
    assert_eq!(labels[LABEL_WORKER_ID], "7");
    token.cancel();
    let items = drain(&mut stream).await;
    assert_eq!(end_error(&items), Some(StreamErrorCode::Cancelled as i32));
    assert!(
        wait_removed(&id).await,
        "cancelled container must be removed"
    );

    // Overall time limit (from the worker default)
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    runner.default_stream_timeout_ms = Some(1000);
    let started = Instant::now();
    let items = drain(&mut start_stream(&mut runner, &sleeper).await).await;
    assert_eq!(end_error(&items), Some(StreamErrorCode::Timeout as i32));
    assert!(started.elapsed() < Duration::from_secs(30));

    // Dropping the stream, after the runner itself was dropped (non-static workers)
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    runner
        .setup_cancellation_monitoring(JobId { value: 43 }, &JobData::default())
        .await
        .unwrap();
    let mut stream = start_stream(&mut runner, &started_sleeper()).await;
    drop(runner);
    assert!(
        matches!(next(&mut stream).await, Some(Received::Output { .. })),
        "still running"
    );
    let id = latest_container_with_label(LABEL_JOB_ID, "43")
        .await
        .unwrap();
    drop(stream);
    assert!(
        wait_removed(&id).await,
        "dropped execution must remove its container"
    );
}

async fn latest_container_with_label(key: &str, value: &str) -> Option<String> {
    use bollard::query_parameters::ListContainersOptions;
    let filters = HashMap::from([("label".to_string(), vec![format!("{key}={value}")])]);
    docker()
        .list_containers(Some(ListContainersOptions {
            all: true,
            filters: Some(filters),
            ..Default::default()
        }))
        .await
        .ok()?
        .into_iter()
        .next()
        .and_then(|c| c.id)
}

async fn wait_removed(id: &str) -> bool {
    for _ in 0..50 {
        if docker().inspect_container(id, None).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    false
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn exec_mode_restarts_only_after_a_stopped_exec_and_keeps_files() {
    let token = CancellationToken::new();
    let mut runner = exec_runner(&token).await;
    let container_id = runner.instant_id.clone();
    let labels = docker()
        .inspect_container(&container_id, None)
        .await
        .unwrap()
        .config
        .unwrap()
        .labels
        .unwrap();
    assert_eq!(labels[LABEL_MODE], "exec");

    // Normal jobs, with the pool's request_cancellation between them, never restart.
    let first_start = started_at(&container_id).await;
    let (result, _) = runner
        .run(
            &encode(&args(&["sh", "-c", "echo kept > /tmp/f"])),
            HashMap::new(),
            None,
        )
        .await;
    result.unwrap();
    runner.request_cancellation().await.unwrap();
    runner.cancel_helper = Some(helper(&CancellationToken::new()));
    let _ = processes(&mut runner).await;
    assert_eq!(started_at(&container_id).await, first_start);

    // Cancel a streaming exec: the next job runs after a restart, files remain.
    let token = CancellationToken::new();
    runner.cancel_helper = Some(helper(&token));
    let mut stream = start_stream(&mut runner, &started_sleeper()).await;
    assert!(matches!(
        next(&mut stream).await,
        Some(Received::Output { .. })
    ));
    token.cancel();
    let items = drain(&mut stream).await;
    assert_eq!(end_error(&items), Some(StreamErrorCode::Cancelled as i32));
    let ps = processes(&mut runner).await;
    assert!(
        !ps.contains("sleep 300"),
        "cancelled exec must be stopped: {ps}"
    );
    assert_ne!(
        started_at(&container_id).await,
        first_start,
        "container restarted"
    );
    let cat = {
        let (result, _) = runner
            .run(&encode(&args(&["cat", "/tmp/f"])), HashMap::new(), None)
            .await;
        ProstMessageCodec::deserialize_message::<DockerResult>(&result.unwrap()).unwrap()
    };
    assert_eq!(
        cat.stdout.as_deref(),
        Some("kept\n"),
        "file system survives the restart"
    );
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn exec_mode_stops_an_undropped_stream_and_a_timed_out_run() {
    let mut runner = exec_runner(&CancellationToken::new()).await;
    let container_id = runner.instant_id.clone();

    // A stream left undropped (idle timeout) is stopped when the next job starts.
    let mut stale = start_stream(&mut runner, &started_sleeper()).await;
    assert!(matches!(
        next(&mut stale).await,
        Some(Received::Output { .. })
    ));
    let ps = processes(&mut runner).await;
    assert!(
        !ps.contains("sleep 300"),
        "stale exec must be stopped: {ps}"
    );
    let restarted = started_at(&container_id).await;
    // Dropping the stale stream later does not stop newer execs.
    drop(stale);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let _ = processes(&mut runner).await;
    assert_eq!(started_at(&container_id).await, restarted);

    // A run future dropped by the worker timeout is stopped as well.
    runner.cancel_helper = Some(helper(&CancellationToken::new()));
    let run_args = encode(&args(&["sleep", "300"]));
    let timed_out = tokio::time::timeout(
        Duration::from_secs(2),
        runner.run(&run_args, HashMap::new(), None),
    )
    .await;
    assert!(timed_out.is_err());
    runner.request_cancellation().await.unwrap();
    let ps = processes(&mut runner).await;
    assert!(
        !ps.contains("sleep 300"),
        "timed out exec must be stopped: {ps}"
    );
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn exec_mode_recreates_a_removed_container() {
    let mut runner = exec_runner(&CancellationToken::new()).await;
    let old_id = runner.instant_id.clone();
    // Make the next job restart, then remove the container behind the runner's back.
    let stream = start_stream(&mut runner, &started_sleeper()).await;
    drop(stream);
    tokio::time::sleep(Duration::from_millis(500)).await;
    remove_container_forced(&docker(), &old_id).await.unwrap();
    let ps = processes(&mut runner).await;
    assert!(
        ps.contains("PID"),
        "job runs in the recreated container: {ps}"
    );
    assert_ne!(runner.instant_id, old_id);
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn missing_image_fails_before_streaming_and_missing_command_exits() {
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    let mut missing_image = args(&["true"]);
    missing_image.image = Some("jobworkerp-missing-image:does-not-exist".to_string());
    assert!(
        runner
            .run_stream(
                &encode(&missing_image),
                HashMap::new(),
                Some(METHOD_RUN_STREAM)
            )
            .await
            .is_err()
    );

    let mut exec = exec_runner(&token).await;
    let items =
        drain(&mut start_stream(&mut exec, &args(&["jobworkerp-missing-command"])).await).await;
    assert!(
        items.iter().any(|item| matches!(
            item,
            Received::Exit {
                exit_code: Some(126 | 127),
                ..
            }
        )),
        "missing command exits with 126/127"
    );
}

/// Starts a `run_with_client` execution and returns its client input.
async fn start_session(
    runner: &mut (impl RunnerTrait + ?Sized),
    args: &DockerArgs,
) -> (
    tokio::sync::mpsc::Sender<FeedData>,
    BoxStream<'static, ResultOutputItem>,
) {
    let feed = runner
        .setup_client_stream_channel(Some(METHOD_RUN_WITH_CLIENT))
        .expect("run_with_client takes client input");
    let stream = runner
        .run_stream(&encode(args), HashMap::new(), Some(METHOD_RUN_WITH_CLIENT))
        .await
        .expect("run_with_client starts");
    (feed, stream)
}

async fn send(feed: &tokio::sync::mpsc::Sender<FeedData>, data: &[u8], is_final: bool) {
    feed.send(FeedData {
        data: data.to_vec(),
        is_final,
    })
    .await
    .expect("the session reads client input");
}

fn stdout_text(items: &[Received]) -> String {
    String::from_utf8_lossy(&output_of(items, "stdout")).into_owned()
}

fn exit_code(items: &[Received]) -> Option<i32> {
    items.iter().find_map(|item| match item {
        Received::Exit { exit_code, .. } => *exit_code,
        _ => None,
    })
}

/// Both runner types.
async fn session_runners() -> Vec<Box<dyn RunnerTrait>> {
    let token = CancellationToken::new();
    vec![
        Box::new(DockerRunner::new_with_cancel_monitoring(helper(&token))),
        Box::new(exec_runner(&token).await),
    ]
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn client_input_reaches_the_process_on_a_terminal_in_both_modes() {
    for mut runner in session_runners().await {
        let (feed, mut stream) = start_session(&mut *runner, &args(&["cat"])).await;
        send(&feed, b"hello\n", false).await;
        send(&feed, b"world\n", false).await;
        send(&feed, b"", true).await;
        let items = drain(&mut stream).await;
        let text = stdout_text(&items);
        assert!(
            text.contains("hello\r\n") && text.contains("world"),
            "{text:?}"
        );
        assert!(
            output_of(&items, "stderr").is_empty(),
            "a terminal merges stderr"
        );
        assert_eq!(exit_code(&items), Some(0));
        assert_eq!(end_error(&items), None);
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn a_shell_keeps_its_state_across_inputs_and_shows_prompts_in_both_modes() {
    for mut runner in session_runners().await {
        let (feed, mut stream) = start_session(&mut *runner, &args(&["sh"])).await;
        // The shell prompt has no newline and arrives while it waits for input.
        match next(&mut stream).await {
            Some(Received::Output { data, .. }) => {
                assert!(String::from_utf8_lossy(&data).contains('#'), "{data:?}")
            }
            _ => panic!("the prompt must arrive before any input"),
        }
        send(&feed, b"cd /tmp\n", false).await;
        send(&feed, b"pwd\n", false).await;
        send(&feed, b"", true).await;
        let items = drain(&mut stream).await;
        let text = stdout_text(&items);
        assert!(text.contains("\r\n/tmp\r\n"), "{text:?}");
        assert_eq!(end_error(&items), None);
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn the_terminal_size_is_set_in_both_modes() {
    for mut runner in session_runners().await {
        let mut sized = args(&["sh"]);
        sized.tty_rows = Some(40);
        sized.tty_cols = Some(120);
        let (feed, mut stream) = start_session(&mut *runner, &sized).await;
        send(&feed, b"stty size\n", true).await;
        let text = stdout_text(&drain(&mut stream).await);
        assert!(text.contains("40 120"), "{text:?}");
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn a_final_only_input_ends_the_process_and_raw_bytes_reach_stdin() {
    for mut runner in session_runners().await {
        let (feed, mut stream) = start_session(&mut *runner, &args(&["cat"])).await;
        send(&feed, b"", true).await;
        let items = drain(&mut stream).await;
        assert_eq!(
            items
                .iter()
                .filter(|item| matches!(item, Received::End { .. }))
                .count(),
            1
        );
        assert_eq!(exit_code(&items), Some(0));

        let (feed, mut stream) =
            start_session(&mut *runner, &args(&["sh", "-c", "od -An -tx1"])).await;
        send(&feed, &[0xff, 0x00, 0xe3, 0x81], false).await;
        send(&feed, &[0x82, b'\n'], true).await;
        let text = stdout_text(&drain(&mut stream).await);
        assert!(text.contains("ff 00 e3 81 82 0a"), "{text:?}");
    }
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn the_collected_session_holds_the_whole_terminal_output() -> Result<()> {
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&CancellationToken::new()));
    let (feed, stream) = start_session(&mut runner, &args(&["cat"])).await;
    send(&feed, b"one\n", false).await;
    send(&feed, b"two\n", true).await;
    let (bytes, _) = runner
        .collect_stream(stream, Some(METHOD_RUN_WITH_CLIENT))
        .await?;
    let docker_stream_result::Result::Exit(exit) = DockerStreamResult::decode(bytes.as_slice())?
        .result
        .unwrap()
    else {
        panic!("expected a collected exit");
    };
    let stdout = exit.stdout.unwrap_or_default();
    assert!(
        stdout.contains("one") && stdout.contains("two"),
        "{stdout:?}"
    );
    assert_eq!(exit.stderr.as_deref(), Some(""));
    assert_eq!(exit.exit_code, Some(0));
    Ok(())
}

#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn a_session_stops_on_cancel_timeout_and_drop() {
    // Run mode: each stop removes the container.
    let token = CancellationToken::new();
    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&token));
    runner
        .setup_cancellation_monitoring(JobId { value: 44 }, &JobData::default())
        .await
        .unwrap();
    let (_feed, mut stream) = start_session(&mut runner, &args(&["sh"])).await;
    let id = latest_container_with_label(LABEL_JOB_ID, "44")
        .await
        .expect("labeled container");
    token.cancel();
    let items = drain(&mut stream).await;
    assert_eq!(end_error(&items), Some(StreamErrorCode::Cancelled as i32));
    assert!(wait_removed(&id).await, "cancelled session must be removed");

    let mut runner = DockerRunner::new_with_cancel_monitoring(helper(&CancellationToken::new()));
    let mut limited = args(&["sh"]);
    limited.stream_timeout_ms = Some(1000);
    let (_feed, mut stream) = start_session(&mut runner, &limited).await;
    let items = drain(&mut stream).await;
    assert_eq!(end_error(&items), Some(StreamErrorCode::Timeout as i32));

    runner
        .setup_cancellation_monitoring(JobId { value: 45 }, &JobData::default())
        .await
        .unwrap();
    let (_feed, stream) = start_session(&mut runner, &args(&["sh"])).await;
    let id = latest_container_with_label(LABEL_JOB_ID, "45")
        .await
        .expect("labeled container");
    drop(stream);
    assert!(wait_removed(&id).await, "dropped session must be removed");

    // Exec mode: a dropped session's shell is stopped (the container is
    // restarted) before the next job.
    let mut runner = exec_runner(&CancellationToken::new()).await;
    let container_id = runner.instant_id.clone();
    let first_start = started_at(&container_id).await;
    let (_feed, mut stream) =
        start_session(&mut runner, &args(&["sh", "-c", "echo session; sleep 300"])).await;
    assert!(matches!(
        next(&mut stream).await,
        Some(Received::Output { .. })
    ));
    drop(stream);
    runner.cancel_helper = Some(helper(&CancellationToken::new()));
    let ps = processes(&mut runner).await;
    assert!(
        !ps.contains("sleep 300"),
        "dropped session must be stopped: {ps}"
    );
    assert_ne!(
        started_at(&container_id).await,
        first_start,
        "container restarted"
    );
}

/// The terminal size is only an initial setting: a command that exits before
/// the resize still reports its output and exit instead of failing the job.
#[tokio::test]
#[ignore = "Requires Docker daemon"]
async fn a_command_exiting_before_the_resize_still_succeeds_in_both_modes() {
    for mut runner in session_runners().await {
        let mut quick = args(&["echo", "hi"]);
        quick.tty_rows = Some(40);
        quick.tty_cols = Some(120);
        let (_feed, mut stream) = start_session(&mut *runner, &quick).await;
        let items = drain(&mut stream).await;
        let text = stdout_text(&items);
        assert!(text.contains("hi"), "{text:?}");
        assert_eq!(exit_code(&items), Some(0));
        assert_eq!(end_error(&items), None);
    }
}
