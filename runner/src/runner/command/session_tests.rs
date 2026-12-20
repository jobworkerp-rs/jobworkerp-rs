//! `run_with_client` sessions against real processes on a pseudo terminal.
//! Terminal output carries the echo of the input and "\r\n" line ends, so the
//! checks look for the expected text instead of matching it exactly.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use futures::stream::BoxStream;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use jobworkerp_base::error::JobWorkerError;
use prost::Message;
use proto::jobworkerp::data::{
    ResultOutputItem, StreamErrorCode, Trailer, result_output_item::Item,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::CommandRunnerImpl;
use crate::jobworkerp::runner::{
    CommandRunnerSettings, CommandSessionArgs, CommandStreamExit, CommandStreamResult,
    command_stream_result,
};
use crate::runner::cancellation::CancelMonitoring;
use crate::runner::cancellation_helper::CancelMonitoringHelper;
use crate::runner::terminal_session::METHOD_RUN_WITH_CLIENT;
use crate::runner::test_common::mock::MockCancellationManager;
use crate::runner::{FeedData, RunnerSpec, RunnerTrait};

const USING: Option<&str> = Some(METHOD_RUN_WITH_CLIENT);
pub(super) const WAIT: Duration = Duration::from_secs(10);

pub(super) fn session(command: &str, args: &[&str]) -> CommandSessionArgs {
    CommandSessionArgs {
        command: command.to_string(),
        args: args.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    }
}

fn feed(data: &[u8], is_final: bool) -> FeedData {
    FeedData {
        data: data.to_vec(),
        is_final,
    }
}

pub(super) async fn start(
    runner: &mut CommandRunnerImpl,
    args: &CommandSessionArgs,
) -> (mpsc::Sender<FeedData>, BoxStream<'static, ResultOutputItem>) {
    let sender = runner
        .setup_client_stream_channel(USING)
        .expect("run_with_client takes client input");
    let stream = runner
        .run_stream(
            &ProstMessageCodec::serialize_message(args).unwrap(),
            HashMap::new(),
            USING,
        )
        .await
        .expect("session starts");
    (sender, stream)
}

/// What a finished session streamed.
pub(super) struct Finished {
    output: Vec<u8>,
    exit: Option<CommandStreamExit>,
    end: Trailer,
}

impl Finished {
    pub(super) fn text(&self) -> String {
        String::from_utf8_lossy(&self.output).into_owned()
    }

    fn error_code(&self) -> Option<i32> {
        self.end.error.as_ref().map(|e| e.code)
    }
}

fn decode(bytes: &[u8]) -> command_stream_result::Result {
    CommandStreamResult::decode(bytes).unwrap().result.unwrap()
}

/// Reads output until it contains `needle`, returning everything read.
async fn read_until(stream: &mut BoxStream<'static, ResultOutputItem>, needle: &str) -> String {
    let mut output = Vec::new();
    tokio::time::timeout(WAIT, async {
        while !String::from_utf8_lossy(&output).contains(needle) {
            match stream.next().await.map(|item| item.item) {
                Some(Some(Item::Data(bytes))) => {
                    if let command_stream_result::Result::Output(chunk) = decode(&bytes) {
                        output.extend_from_slice(&chunk.data);
                    }
                }
                other => panic!(
                    "stream ended before {needle:?}: {other:?}, output {:?}",
                    String::from_utf8_lossy(&output)
                ),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "{needle:?} did not arrive: {:?}",
            String::from_utf8_lossy(&output)
        )
    });
    String::from_utf8_lossy(&output).into_owned()
}

pub(super) async fn finish(stream: BoxStream<'static, ResultOutputItem>) -> Finished {
    let items: Vec<ResultOutputItem> = tokio::time::timeout(WAIT, stream.collect())
        .await
        .expect("session ends");
    let mut finished = Finished {
        output: Vec::new(),
        exit: None,
        end: Trailer::default(),
    };
    let mut ends = 0;
    for item in items {
        match item.item {
            Some(Item::Data(bytes)) => match decode(&bytes) {
                command_stream_result::Result::Output(chunk) => {
                    finished.output.extend_from_slice(&chunk.data)
                }
                command_stream_result::Result::Exit(exit) => finished.exit = Some(exit),
            },
            Some(Item::End(trailer)) => {
                finished.end = trailer;
                ends += 1;
            }
            other => panic!("unexpected item {other:?}"),
        }
    }
    assert_eq!(ends, 1, "exactly one End");
    finished
}

/// `run` args of a `sh -c` script.
pub(super) fn shell(script: &str) -> Vec<u8> {
    ProstMessageCodec::serialize_message(&crate::jobworkerp::runner::CommandArgs {
        command: "sh".to_string(),
        args: vec!["-c".to_string(), script.to_string()],
        ..Default::default()
    })
    .unwrap()
}

pub(super) fn runner_with_token() -> (CommandRunnerImpl, CancellationToken) {
    let token = CancellationToken::new();
    let helper = CancelMonitoringHelper::new(Box::new(MockCancellationManager::new_with_token(
        token.clone(),
    )));
    (CommandRunnerImpl::new_with_cancel_monitoring(helper), token)
}

/// Shorter waits than the production ones, for tests that wait them out.
fn short_timings() -> super::session::SessionTimings {
    super::session::SessionTimings {
        drain_limit: Duration::from_millis(300),
        stop_grace: Duration::from_millis(200),
    }
}

pub(super) async fn read_pid(path: &Path) -> i32 {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("pid file is written")
}

/// Whether `pid` is still running. A zombie has already exited: an orphan is
/// reaped by PID 1, which in a container without an init (such as a CI job)
/// never happens, so it is not counted as running.
pub(super) fn alive(pid: i32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            // The state follows the command name, which is in parentheses.
            let (_, rest) = stat.rsplit_once(')')?;
            rest.trim_start().chars().next()
        })
        .is_some_and(|state| state != 'Z')
}

pub(super) async fn assert_stopped(pid: i32) {
    let stopped = tokio::time::timeout(WAIT, async {
        while alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    if stopped.is_err() {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
        panic!("process {pid} of the session is still running");
    }
}

/// Asserts that the session ends as cancelled and `pid` is stopped.
async fn assert_cancelled(stream: BoxStream<'static, ResultOutputItem>, pid: i32) {
    let finished = finish(stream).await;
    assert_eq!(
        finished.error_code(),
        Some(StreamErrorCode::Cancelled as i32)
    );
    assert_stopped(pid).await;
}

fn assert_invalid(error: anyhow::Error, needle: &str) {
    assert!(
        matches!(
            error.downcast_ref::<JobWorkerError>(),
            Some(JobWorkerError::InvalidParameter(m)) if m.contains(needle)
        ),
        "{error:#}"
    );
}

#[tokio::test]
async fn feeds_reach_the_process_in_order_and_the_final_feed_ends_it() {
    let mut runner = CommandRunnerImpl::new();
    let (sender, stream) = start(&mut runner, &session("cat", &[])).await;
    sender.send(feed(b"hello\n", false)).await.unwrap();
    sender.send(feed(b"world\n", false)).await.unwrap();
    sender.send(feed(b"", true)).await.unwrap();
    let finished = finish(stream).await;
    let text = finished.text();
    let (hello, world) = (text.rfind("hello").unwrap(), text.rfind("world").unwrap());
    assert!(hello < world, "{text:?}");
    assert_eq!(finished.exit.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(finished.error_code(), None);
}

#[tokio::test]
async fn a_shell_keeps_its_state_between_feeds() {
    let mut runner = CommandRunnerImpl::new();
    let (sender, stream) = start(&mut runner, &session("sh", &[])).await;
    sender.send(feed(b"cd /tmp\n", false)).await.unwrap();
    sender
        .send(feed(b"echo \"dir=$(pwd)\"\n", false))
        .await
        .unwrap();
    sender.send(feed(b"exit\n", true)).await.unwrap();
    let finished = finish(stream).await;
    // The echo of the input shows the unexpanded command, so only the shell's
    // output contains the directory; prompts differ between shells.
    let text = finished.text();
    assert!(text.contains("dir=/tmp"), "{text:?}");
    assert_eq!(finished.exit.as_ref().unwrap().exit_code, Some(0));
}

#[tokio::test]
async fn a_prompt_without_newline_arrives_while_the_process_waits_for_input() {
    let mut runner = CommandRunnerImpl::new();
    let args = session(
        "sh",
        &["-c", "printf 'prompt> '; read answer; echo got:$answer"],
    );
    let (sender, mut stream) = start(&mut runner, &args).await;
    read_until(&mut stream, "prompt> ").await;
    sender.send(feed(b"abc\n", true)).await.unwrap();
    let finished = finish(stream).await;
    assert!(finished.text().contains("got:abc"), "{:?}", finished.text());
}

#[tokio::test]
async fn the_process_runs_on_a_terminal_of_the_requested_size() {
    let mut runner = CommandRunnerImpl::new();
    let args = CommandSessionArgs {
        tty_rows: Some(40),
        tty_cols: Some(120),
        ..session("sh", &["-c", "tty; stty size"])
    };
    let (_sender, stream) = start(&mut runner, &args).await;
    let finished = finish(stream).await;
    let text = finished.text();
    assert!(text.contains("/dev/pts/"), "{text:?}");
    assert!(text.contains("40 120"), "{text:?}");
}

#[tokio::test]
async fn the_collected_result_holds_the_whole_output_including_an_unterminated_end() {
    let mut runner = CommandRunnerImpl::new();
    let args = session("sh", &["-c", "echo first; printf tail"]);
    let (_sender, stream) = start(&mut runner, &args).await;
    let (bytes, _) = runner.collect_stream(stream, USING).await.unwrap();
    let exit = match decode(&bytes) {
        command_stream_result::Result::Exit(exit) => exit,
        other => panic!("expected exit, got {other:?}"),
    };
    let stdout = exit.stdout.unwrap();
    assert!(stdout.starts_with("first\r\n"), "{stdout:?}");
    assert!(stdout.ends_with("tail"), "{stdout:?}");
    assert_eq!(exit.exit_code, Some(0));
}

#[tokio::test]
async fn memory_of_the_started_process_is_reported_when_requested() {
    let mut runner = CommandRunnerImpl::new();
    let args = CommandSessionArgs {
        with_memory_monitoring: true,
        ..session("sh", &["-c", "sleep 0.5"])
    };
    let (_sender, stream) = start(&mut runner, &args).await;
    let exit = finish(stream).await.exit.unwrap();
    assert!(
        exit.max_memory_usage_kb.is_some_and(|kb| kb > 0),
        "{exit:?}"
    );

    let (_sender, stream) = start(&mut runner, &session("true", &[])).await;
    assert_eq!(finish(stream).await.exit.unwrap().max_memory_usage_kb, None);
}

#[tokio::test]
async fn a_non_zero_exit_follows_treat_nonzero_as_error() {
    let mut runner = CommandRunnerImpl::new();
    for (treat_nonzero_as_error, expected) in [
        (true, Some(StreamErrorCode::ExecutionFailed as i32)),
        (false, None),
    ] {
        let args = CommandSessionArgs {
            treat_nonzero_as_error,
            ..session("sh", &["-c", "exit 3"])
        };
        let (_sender, stream) = start(&mut runner, &args).await;
        let finished = finish(stream).await;
        assert_eq!(finished.exit.as_ref().unwrap().exit_code, Some(3));
        assert_eq!(finished.error_code(), expected);
    }
}

#[tokio::test]
async fn a_missing_command_fails_to_start() {
    let mut runner = CommandRunnerImpl::new();
    runner.setup_client_stream_channel(USING).unwrap();
    let args = session("/nonexistent/command", &[]);
    let error = runner
        .run_stream(
            &ProstMessageCodec::serialize_message(&args).unwrap(),
            HashMap::new(),
            USING,
        )
        .await
        .err()
        .expect("a missing command cannot start");
    assert!(
        format!("{error:#}").contains("/nonexistent/command"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_session_without_client_input_is_rejected() {
    let mut runner = CommandRunnerImpl::new();
    let args = ProstMessageCodec::serialize_message(&session("cat", &[])).unwrap();
    let error = runner
        .run_stream(&args, HashMap::new(), USING)
        .await
        .err()
        .expect("no feed was registered");
    assert_invalid(error, "EnqueueWithClientStream");

    // Returning the runner to the pool drops a feed registered for a job that
    // never ran. Pooled runners carry the cancellation helper.
    let (mut runner, _token) = runner_with_token();
    runner.setup_client_stream_channel(USING).unwrap();
    runner.reset_for_pooling().await.unwrap();
    let error = runner
        .run_stream(&args, HashMap::new(), USING)
        .await
        .err()
        .expect("the feed belongs to the previous job");
    assert_invalid(error, "EnqueueWithClientStream");

    runner.setup_client_stream_channel(USING).unwrap();
    runner.cleanup_cancellation_monitoring().await.unwrap();
    let error = runner
        .run_stream(&args, HashMap::new(), USING)
        .await
        .err()
        .expect("the feed belongs to the previous job");
    assert_invalid(error, "EnqueueWithClientStream");
}

#[tokio::test]
async fn cancelling_stops_the_session_including_background_children() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    let script = format!("sleep 300 & echo $! > {}; cat", pidfile.display());
    let (_sender, stream) = start(&mut runner, &session("sh", &["-c", &script])).await;
    let pid = read_pid(&pidfile).await;
    token.cancel();
    assert_cancelled(stream, pid).await;
}

/// Starts an interactive shell with a background job, which job control puts
/// in its own process group, and returns the job's pid.
async fn interactive_shell_with_background_job(
    runner: &mut CommandRunnerImpl,
    pidfile: &Path,
) -> (
    mpsc::Sender<FeedData>,
    BoxStream<'static, ResultOutputItem>,
    i32,
) {
    let (sender, stream) = start(runner, &session("sh", &["-i"])).await;
    let line = format!("sleep 300 &\necho $! > {}\n", pidfile.display());
    sender.send(feed(line.as_bytes(), false)).await.unwrap();
    let pid = read_pid(pidfile).await;
    (sender, stream, pid)
}

#[tokio::test]
async fn dropping_the_stream_stops_background_jobs_of_an_interactive_shell() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = CommandRunnerImpl::new();
    let (_sender, stream, pid) =
        interactive_shell_with_background_job(&mut runner, &dir.path().join("pid")).await;
    drop(stream);
    assert_stopped(pid).await;
}

#[tokio::test]
async fn cancelling_stops_background_jobs_of_an_interactive_shell() {
    let dir = tempfile::tempdir().unwrap();
    let (runner, token) = runner_with_token();
    let mut runner = runner.with_session_timings(short_timings());
    let (_sender, stream, pid) =
        interactive_shell_with_background_job(&mut runner, &dir.path().join("pid")).await;
    token.cancel();
    assert_cancelled(stream, pid).await;
}

#[tokio::test]
async fn background_jobs_end_with_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = CommandRunnerImpl::new();
    let (sender, stream, pid) =
        interactive_shell_with_background_job(&mut runner, &dir.path().join("pid")).await;
    sender.send(feed(b"", true)).await.unwrap();
    let finished = finish(stream).await;
    assert!(finished.exit.is_some());
    assert_stopped(pid).await;
}

#[tokio::test]
async fn the_session_stops_at_its_time_limit() {
    let mut runner = CommandRunnerImpl::new();
    let args = CommandSessionArgs {
        stream_timeout_ms: Some(100),
        ..session("cat", &[])
    };
    let (_sender, stream) = start(&mut runner, &args).await;
    let finished = finish(stream).await;
    assert_eq!(finished.error_code(), Some(StreamErrorCode::Timeout as i32));

    // The worker default applies when the job sets no limit.
    let settings = CommandRunnerSettings {
        default_stream_timeout_ms: Some(100),
        ..Default::default()
    };
    runner
        .load(ProstMessageCodec::serialize_message(&settings).unwrap())
        .await
        .unwrap();
    let (_sender, stream) = start(&mut runner, &session("cat", &[])).await;
    let finished = finish(stream).await;
    assert_eq!(finished.error_code(), Some(StreamErrorCode::Timeout as i32));
}

#[tokio::test]
async fn empty_settings_of_existing_workers_load_without_a_limit() {
    let mut runner = CommandRunnerImpl::new();
    runner.load(vec![]).await.unwrap();
    assert_eq!(runner.default_stream_timeout_ms, None);
}

#[tokio::test]
async fn a_final_feed_alone_ends_the_process() {
    let mut runner = CommandRunnerImpl::new();
    let (sender, stream) = start(&mut runner, &session("cat", &[])).await;
    sender.send(feed(b"", true)).await.unwrap();
    let finished = finish(stream).await;
    assert_eq!(finished.exit.as_ref().unwrap().exit_code, Some(0));
    assert_eq!(finished.error_code(), None);
}

#[tokio::test]
async fn raw_bytes_reach_the_process_unchanged_in_raw_mode() {
    let mut runner = CommandRunnerImpl::new();
    // Raw mode passes every byte through; the final EOT is not an EOF there,
    // so the process reads a fixed number of bytes.
    let args = session(
        "sh",
        &["-c", "stty raw -echo; echo ready; head -c 6 | od -An -tx1"],
    );
    let (sender, mut stream) = start(&mut runner, &args).await;
    read_until(&mut stream, "ready").await;
    // A NUL, an invalid UTF-8 byte and a multi-byte character split across feeds.
    sender.send(feed(&[0x00, 0xff, 0xe3], false)).await.unwrap();
    sender.send(feed(&[0x81, 0x82, 0x41], true)).await.unwrap();
    let finished = finish(stream).await;
    assert!(
        finished.text().contains("00 ff e3 81 82 41"),
        "{:?}",
        finished.text()
    );
}

#[tokio::test]
async fn a_line_longer_than_the_terminal_line_limit_is_truncated() {
    let mut runner = CommandRunnerImpl::new();
    let args = session("sh", &["-c", "stty -echo; echo ready; wc -c"]);
    let (sender, mut stream) = start(&mut runner, &args).await;
    read_until(&mut stream, "ready").await;
    let mut line = vec![b'a'; 5000];
    line.push(b'\n');
    sender.send(feed(&line, true)).await.unwrap();
    let finished = finish(stream).await;
    // The canonical mode keeps 4095 bytes of a line plus its newline.
    assert!(finished.text().contains("4096"), "{:?}", finished.text());
}

#[tokio::test]
async fn hooks_are_enabled_only_for_run_with_client() {
    let mut runner = CommandRunnerImpl::new();
    for using in [None, Some(""), Some("run"), Some("unknown")] {
        assert!(!runner.supports_client_stream(using), "{using:?}");
        assert!(!runner.skip_stream_idle_timeout(using), "{using:?}");
        assert!(
            runner.setup_client_stream_channel(using).is_none(),
            "{using:?}"
        );
    }
    assert!(runner.supports_client_stream(USING));
    assert!(runner.skip_stream_idle_timeout(USING));
    assert!(runner.setup_client_stream_channel(USING).is_some());
}

#[tokio::test]
async fn run_accepts_only_the_run_method() {
    let mut runner = CommandRunnerImpl::new();
    let args = ProstMessageCodec::serialize_message(&crate::jobworkerp::runner::CommandArgs {
        command: "true".to_string(),
        ..Default::default()
    })
    .unwrap();
    for using in [None, Some(""), Some("run")] {
        let (result, _) = runner.run(&args, HashMap::new(), using).await;
        assert!(result.is_ok(), "{using:?}: {result:?}");
    }
    for using in [USING, Some("unknown")] {
        let (result, _) = runner.run(&args, HashMap::new(), using).await;
        assert!(
            matches!(
                result
                    .as_ref()
                    .map_err(|e| e.downcast_ref::<JobWorkerError>()),
                Err(Some(JobWorkerError::InvalidParameter(_)))
            ),
            "{using:?}: {result:?}"
        );
    }
    let error = runner
        .run_stream(&args, HashMap::new(), Some("unknown"))
        .await
        .err()
        .expect("unknown methods are rejected");
    assert_invalid(error, "unknown COMMAND method");
    assert!(
        runner
            .run_stream(&args, HashMap::new(), Some(""))
            .await
            .is_ok()
    );
}

/// A leader and a background child that both ignore SIGTERM and SIGHUP, so
/// only SIGKILL stops them; the child's pid is written to `pidfile`.
fn sigterm_ignoring_session(pidfile: &Path) -> CommandSessionArgs {
    let script = format!(
        "trap '' TERM HUP; (while :; do sleep 0.1; done) & echo $! > {}; while :; do sleep 0.1; done",
        pidfile.display()
    );
    session("sh", &["-c", &script])
}

#[tokio::test]
async fn cancelling_kills_processes_that_ignore_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (runner, token) = runner_with_token();
    let mut runner = runner.with_session_timings(short_timings());
    let (_sender, stream) = start(&mut runner, &sigterm_ignoring_session(&pidfile)).await;
    let pid = read_pid(&pidfile).await;
    token.cancel();
    assert_cancelled(stream, pid).await;
}

#[tokio::test]
async fn dropping_the_stream_while_it_stops_still_kills_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    let (_sender, mut stream) = start(&mut runner, &sigterm_ignoring_session(&pidfile)).await;
    let pid = read_pid(&pidfile).await;
    token.cancel();
    // The stream starts stopping the session and waits out the SIGTERM grace
    // period; the consumer goes away in the middle of it.
    let consumer = tokio::spawn(async move {
        stream.next().await;
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    consumer.abort();
    let _ = consumer.await;
    assert_stopped(pid).await;
}

/// A session whose leader exits at once and leaves a child that keeps
/// printing more often than the quiet period that ends the drain.
fn noisy_child_after_exit(pidfile: &Path, stream_timeout_ms: Option<u64>) -> CommandSessionArgs {
    let script = format!(
        "(trap '' HUP; while :; do echo noise; sleep 0.05; done) & echo $! > {}; sleep 0.2",
        pidfile.display()
    );
    CommandSessionArgs {
        stream_timeout_ms,
        ..session("sh", &["-c", &script])
    }
}

#[tokio::test]
async fn output_after_the_leader_exits_does_not_keep_the_session_open() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut runner = CommandRunnerImpl::new().with_session_timings(short_timings());
    let (_sender, stream) = start(&mut runner, &noisy_child_after_exit(&pidfile, None)).await;
    let pid = read_pid(&pidfile).await;
    let finished = finish(stream).await;
    assert_eq!(finished.exit.as_ref().unwrap().exit_code, Some(0));
    assert!(finished.text().contains("noise"), "{:?}", finished.text());
    assert_stopped(pid).await;
}

#[tokio::test]
async fn the_time_limit_applies_while_output_after_the_leader_exits_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut runner = CommandRunnerImpl::new();
    // Ends within the drain, which would last up to its 2s limit.
    let args = noisy_child_after_exit(&pidfile, Some(600));
    let (_sender, stream) = start(&mut runner, &args).await;
    let pid = read_pid(&pidfile).await;
    let started = std::time::Instant::now();
    let finished = finish(stream).await;
    assert_eq!(finished.error_code(), Some(StreamErrorCode::Timeout as i32));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert_stopped(pid).await;
}

#[tokio::test]
async fn cancelling_while_input_is_blocked_stops_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    // The process never reads its input, so the terminal's input buffer fills
    // up and writing the feed blocks.
    let script = format!("echo $$ > {}; exec sleep 300", pidfile.display());
    let (sender, stream) = start(&mut runner, &session("sh", &["-c", &script])).await;
    let pid = read_pid(&pidfile).await;
    let line = [vec![b'x'; 1023], vec![b'\n']].concat();
    let feeder = tokio::spawn(async move {
        for _ in 0..1000 {
            if sender.send(feed(&line, false)).await.is_err() {
                break;
            }
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!feeder.is_finished(), "the feed must be blocked by now");
    token.cancel();
    assert_cancelled(stream, pid).await;
    // The session dropped its input, so the blocked sender is released.
    tokio::time::timeout(WAIT, feeder)
        .await
        .expect("the sender is released")
        .unwrap();
}
