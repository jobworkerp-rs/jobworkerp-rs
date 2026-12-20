//! `run` and `run_stream` against real processes: a cancelled or dropped job
//! stops every process the command started, a finished one leaves them alone.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use futures::StreamExt;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};

use super::CommandRunnerImpl;
use super::session::SessionHandle;
use super::session_child::SessionChild;
use super::session_tests::{WAIT, alive, assert_stopped, read_pid, runner_with_token, shell};
use crate::jobworkerp::runner::CommandResult;
use crate::runner::RunnerTrait;
use crate::runner::cancellation::CancelMonitoring;

/// A shell that starts a grandchild, records its pid and waits for it.
fn waiting_for_grandchild(pidfile: &Path) -> Vec<u8> {
    shell(&format!(
        "sleep 300 & echo $! > {}; wait",
        pidfile.display()
    ))
}

#[tokio::test]
async fn cancelling_run_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    let args = waiting_for_grandchild(&pidfile);
    let run = tokio::spawn(async move { runner.run(&args, HashMap::new(), None).await });
    let pid = read_pid(&pidfile).await;
    token.cancel();
    let (result, _) = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    assert!(result.is_err(), "a cancelled run fails");
    assert_stopped(pid).await;
}

/// A job timeout drops the run and then requests cancellation.
#[tokio::test]
async fn a_timed_out_run_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, _token) = runner_with_token();
    let args = waiting_for_grandchild(&pidfile);
    let (pid, timed_out) = tokio::join!(
        read_pid(&pidfile),
        tokio::time::timeout(
            Duration::from_secs(1),
            runner.run(&args, HashMap::new(), None)
        ),
    );
    assert!(timed_out.is_err(), "the run is still waiting");
    runner.request_cancellation().await.unwrap();
    assert_stopped(pid).await;
}

/// The output is closed, so the run is waiting for the command to exit when
/// it is dropped.
#[tokio::test]
async fn dropping_run_while_it_waits_for_the_exit_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut runner = CommandRunnerImpl::new();
    let args = shell(&format!(
        "exec >/dev/null 2>&1; sleep 300 & echo $! > {}; wait",
        pidfile.display()
    ));
    let (pid, timed_out) = tokio::join!(
        read_pid(&pidfile),
        tokio::time::timeout(
            Duration::from_secs(1),
            runner.run(&args, HashMap::new(), None)
        ),
    );
    assert!(timed_out.is_err(), "the run is still waiting");
    assert_stopped(pid).await;
}

#[tokio::test]
async fn cancelling_run_stream_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    let stream = runner
        .run_stream(&waiting_for_grandchild(&pidfile), HashMap::new(), None)
        .await
        .unwrap();
    let drained = tokio::spawn(stream.collect::<Vec<_>>());
    let pid = read_pid(&pidfile).await;
    token.cancel();
    tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
    assert_stopped(pid).await;
}

/// The command has already exited, but its grandchild keeps the output open:
/// whether the command was waited for must not decide that everything stopped.
#[tokio::test]
async fn cancelling_after_the_command_exited_stops_the_grandchild_holding_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = runner_with_token();
    let args = shell(&format!("sleep 300 & echo $! > {}", pidfile.display()));
    let run = tokio::spawn(async move { runner.run(&args, HashMap::new(), None).await });
    let pid = read_pid(&pidfile).await;
    token.cancel();
    let (result, _) = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    assert!(result.is_err(), "a cancelled run fails");
    assert_stopped(pid).await;
}

/// A command that finishes may leave a daemon behind on purpose.
#[tokio::test]
async fn a_finished_run_leaves_detached_processes_running() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut runner = CommandRunnerImpl::new();
    let args = shell(&format!(
        "nohup sleep 300 >/dev/null 2>&1 & echo $! > {}",
        pidfile.display()
    ));
    let (result, _) = tokio::time::timeout(WAIT, runner.run(&args, HashMap::new(), None))
        .await
        .unwrap();
    result.unwrap();
    let pid = read_pid(&pidfile).await;
    let still_running = alive(pid);
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGKILL,
    );
    assert!(still_running, "the detached process was stopped");
}

/// Without a controlling terminal, opening /dev/tty fails at once instead of
/// stopping the command until the job times out.
#[tokio::test]
async fn opening_the_terminal_fails_instead_of_stopping_the_command() {
    let mut runner = CommandRunnerImpl::new();
    let args = shell("if (exec 3</dev/tty) 2>/dev/null; then echo opened; else echo failed; fi");
    let (result, _) = tokio::time::timeout(WAIT, runner.run(&args, HashMap::new(), None))
        .await
        .expect("the command does not wait for the terminal");
    let result = ProstMessageCodec::deserialize_message::<CommandResult>(&result.unwrap()).unwrap();
    assert_eq!(result.stdout.as_deref(), Some("failed"));
}

/// Waits until the stream has waited for its command, which frees the pid.
async fn wait_until_the_stream_reaped(runner: &CommandRunnerImpl) {
    tokio::time::timeout(WAIT, async {
        while !runner
            .stream_leader
            .read()
            .await
            .as_ref()
            .is_some_and(|leader| leader.leader_reaped())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the stream waits for the command");
}

/// Without a cancellation token the stream is stopped from outside, which
/// must still reach the grandchild after the command itself was waited for.
#[tokio::test]
async fn stopping_a_stream_from_outside_after_the_command_exited_stops_the_grandchild() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let mut runner = CommandRunnerImpl::new();
    let args = shell(&format!("sleep 300 & echo $! > {}", pidfile.display()));
    let stream = runner
        .run_stream(&args, HashMap::new(), None)
        .await
        .unwrap();
    let drained = tokio::spawn(stream.collect::<Vec<_>>());
    let pid = read_pid(&pidfile).await;
    wait_until_the_stream_reaped(&runner).await;
    runner.request_cancellation().await.unwrap();
    assert_stopped(pid).await;
    tokio::time::timeout(WAIT, drained).await.unwrap().unwrap();
}

/// Once the stream has waited for its command, the pid may belong to another
/// session; stopping from outside must not signal that session.
#[tokio::test]
async fn stopping_a_stream_from_outside_leaves_a_session_that_reused_the_pid() {
    let mut unrelated =
        SessionChild::spawn(tokio::process::Command::new("sleep").arg("300")).unwrap();
    let pid = unrelated.pid();

    let mut runner = CommandRunnerImpl::new();
    *runner.stream_leader.write().await = Some(SessionHandle::reaped(pid));
    runner.request_cancellation().await.unwrap();
    let still_running = alive(pid as i32);
    unrelated.kill().await;
    assert!(still_running, "a session that reused the pid was stopped");
}
