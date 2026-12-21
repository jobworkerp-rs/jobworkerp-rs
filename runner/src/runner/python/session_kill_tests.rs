//! `run` against real Python processes: a cancelled, timed-out or dropped job
//! stops every process the script started, a finished one leaves them alone.

use std::collections::HashMap;
use std::path::Path;

use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use tokio_util::sync::CancellationToken;

use super::PythonCommandRunner;
use crate::jobworkerp::runner::{
    PythonCommandArgs, PythonCommandResult, PythonCommandRunnerSettings, python_command_args,
};
use crate::runner::RunnerTrait;
use crate::runner::cancellation::CancelMonitoring;
use crate::runner::cancellation_helper::CancelMonitoringHelper;
use crate::runner::process_session::testing::{WAIT, alive, assert_stopped, kill_now, read_pid};
use crate::runner::test_common::mock::MockCancellationManager;

async fn loaded_runner() -> (PythonCommandRunner, CancellationToken) {
    let token = CancellationToken::new();
    let helper = CancelMonitoringHelper::new(Box::new(MockCancellationManager::new_with_token(
        token.clone(),
    )));
    let mut runner = PythonCommandRunner::new_with_cancel_monitoring(helper);
    let settings = PythonCommandRunnerSettings {
        python_version: "3.12".to_string(),
        ..Default::default()
    };
    runner
        .load(ProstMessageCodec::serialize_message(&settings).unwrap())
        .await
        .unwrap();
    (runner, token)
}

/// Runs `args` until `started` resolves, then drops the run as a job timeout
/// does.
async fn drop_run_when<T>(
    runner: &mut PythonCommandRunner,
    args: &[u8],
    started: impl Future<Output = T>,
) -> T {
    tokio::select! {
        biased;
        value = started => value,
        _ = runner.run(args, HashMap::new(), None) => panic!("the run finished before it was dropped"),
    }
}

fn script(body: &str) -> Vec<u8> {
    ProstMessageCodec::serialize_message(&PythonCommandArgs {
        script: Some(python_command_args::Script::ScriptContent(body.to_string())),
        with_stderr: true,
        ..Default::default()
    })
    .unwrap()
}

/// Starts a grandchild (output not inherited, so the run does not wait on it
/// through the pipes) in the script's session, records its pid and waits for it.
fn waiting_for_grandchild(pidfile: &Path) -> Vec<u8> {
    script(&format!(
        r#"
import subprocess
p = subprocess.Popen(["sleep", "300"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
open({pidfile:?}, "w").write(str(p.pid))
p.wait()
"#,
        pidfile = pidfile.display().to_string()
    ))
}

/// Writes `marker` on SIGTERM and exits; records its own pid once the handler
/// is installed.
fn marking_sigterm(pidfile: &Path, marker: &Path) -> Vec<u8> {
    script(&format!(
        r#"
import os, signal, sys, time
def on_term(sig, frame):
    open({marker:?}, "w").write("term")
    sys.exit(0)
signal.signal(signal.SIGTERM, on_term)
open({pidfile:?}, "w").write(str(os.getpid()))
time.sleep(300)
"#,
        pidfile = pidfile.display().to_string(),
        marker = marker.display().to_string()
    ))
}

#[tokio::test]
async fn cancelling_run_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, token) = loaded_runner().await;
    let args = waiting_for_grandchild(&pidfile);
    let run = tokio::spawn(async move { runner.run(&args, HashMap::new(), None).await });
    let pid = read_pid(&pidfile).await;
    token.cancel();
    let (result, _) = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    assert!(result.is_err(), "a cancelled run fails");
    assert_stopped(pid).await;
}

/// A job timeout drops the run and then requests cancellation, which gives the
/// script its grace period.
#[tokio::test]
async fn a_timed_out_run_stops_the_script_gracefully_and_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let (grandchild_pidfile, script_pidfile, marker) = (
        dir.path().join("grandchild"),
        dir.path().join("script"),
        dir.path().join("marker"),
    );
    let (mut runner, _token) = loaded_runner().await;
    let args = script(&format!(
        r#"
import os, signal, subprocess, sys
def on_term(sig, frame):
    open({marker:?}, "w").write("term")
    sys.exit(0)
signal.signal(signal.SIGTERM, on_term)
p = subprocess.Popen(["sleep", "300"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
open({grandchild:?}, "w").write(str(p.pid))
open({script_pid:?}, "w").write(str(os.getpid()))
p.wait()
"#,
        marker = marker.display().to_string(),
        grandchild = grandchild_pidfile.display().to_string(),
        script_pid = script_pidfile.display().to_string(),
    ));
    let pid = drop_run_when(&mut runner, &args, async {
        let (pid, _) = tokio::join!(read_pid(&grandchild_pidfile), read_pid(&script_pidfile));
        pid
    })
    .await;
    runner.request_cancellation().await.unwrap();
    assert_stopped(pid).await;
    assert_eq!(
        std::fs::read_to_string(&marker).ok().as_deref(),
        Some("term"),
        "the script gets SIGTERM before being killed"
    );
}

/// A runner dropped while its script runs (the worker discarding it) kills the
/// whole session.
#[tokio::test]
async fn dropping_the_runner_stops_the_grandchildren() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, _token) = loaded_runner().await;
    let args = waiting_for_grandchild(&pidfile);
    let pid = drop_run_when(&mut runner, &args, read_pid(&pidfile)).await;
    drop(runner);
    assert_stopped(pid).await;
}

/// A script that finishes may leave a process behind on purpose.
#[tokio::test]
async fn a_finished_run_leaves_the_processes_it_started_running() {
    let dir = tempfile::tempdir().unwrap();
    let pidfile = dir.path().join("pid");
    let (mut runner, _token) = loaded_runner().await;
    let args = script(&format!(
        r#"
import subprocess
p = subprocess.Popen(["sleep", "300"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
open({pidfile:?}, "w").write(str(p.pid))
"#,
        pidfile = pidfile.display().to_string()
    ));
    let (result, _) = tokio::time::timeout(WAIT, runner.run(&args, HashMap::new(), None))
        .await
        .unwrap();
    result.unwrap();
    let pid = read_pid(&pidfile).await;
    let still_running = alive(pid);
    kill_now(pid);
    assert!(still_running, "the process the script left was stopped");
}

#[tokio::test]
async fn cancelling_run_gives_the_script_its_grace_period() {
    let dir = tempfile::tempdir().unwrap();
    let (pidfile, marker) = (dir.path().join("pid"), dir.path().join("marker"));
    let (mut runner, token) = loaded_runner().await;
    let args = marking_sigterm(&pidfile, &marker);
    let run = tokio::spawn(async move { runner.run(&args, HashMap::new(), None).await });
    read_pid(&pidfile).await;
    token.cancel();
    let (result, _) = tokio::time::timeout(WAIT, run).await.unwrap().unwrap();
    assert!(result.is_err(), "a cancelled run fails");
    assert_eq!(
        std::fs::read_to_string(&marker).ok().as_deref(),
        Some("term"),
        "the script gets SIGTERM before being killed"
    );
}

/// The output is returned as the script wrote it, line endings included.
#[tokio::test]
async fn the_output_keeps_the_bytes_the_script_wrote() {
    let (mut runner, _token) = loaded_runner().await;
    let args = script(
        r#"
import sys
sys.stdout.buffer.write(b"a\r\nb\n\xff\n\n")
sys.stderr.buffer.write(b"e\r\n")
"#,
    );
    let (result, _) = tokio::time::timeout(WAIT, runner.run(&args, HashMap::new(), None))
        .await
        .unwrap();
    let result =
        ProstMessageCodec::deserialize_message::<PythonCommandResult>(&result.unwrap()).unwrap();
    assert_eq!(result.output, String::from_utf8_lossy(b"a\r\nb\n\xff\n\n"));
    assert_eq!(result.output_stderr.as_deref(), Some("e\r\n"));
    assert_eq!(result.exit_code, 0);
}
