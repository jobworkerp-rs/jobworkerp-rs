//! The environment that `run`, `run_stream` and `run_with_client` give to
//! real processes.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;

use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};

use super::CommandRunnerImpl;
use super::session_tests::{finish, session, shell, start};
use crate::jobworkerp::runner::command_runner_settings::EnvOptions;
use crate::jobworkerp::runner::{CommandArgs, CommandResult, CommandRunnerSettings};
use crate::runner::terminal_session::assert_invalid;
use crate::runner::{RunnerSpec, RunnerTrait};

/// Set by cargo on the test process, and not in the base set.
const WORKER_ONLY: &str = "CARGO_MANIFEST_DIR";

fn worker_value() -> String {
    std::env::var(WORKER_ONLY).expect("cargo sets CARGO_MANIFEST_DIR on tests")
}

/// What the started process sees as `name`, bracketed so that an unset
/// variable prints `[]`.
fn echo_script(name: &str) -> String {
    format!("echo \"[${name}]\"")
}

async fn runner_with(options: EnvOptions) -> CommandRunnerImpl {
    let settings = CommandRunnerSettings {
        env_options: Some(options),
        ..Default::default()
    };
    let mut runner = CommandRunnerImpl::new();
    runner
        .load(ProstMessageCodec::serialize_message(&settings).unwrap())
        .await
        .unwrap();
    runner
}

async fn run_output(runner: &mut CommandRunnerImpl, args: &[u8]) -> String {
    let (result, _) = runner.run(args, HashMap::new(), None).await;
    let result = ProstMessageCodec::deserialize_message::<CommandResult>(&result.unwrap()).unwrap();
    result.stdout.unwrap_or_default()
}

async fn run_stream_output(runner: &mut CommandRunnerImpl, args: &[u8]) -> String {
    let stream = runner.run_stream(args, HashMap::new(), None).await.unwrap();
    let (bytes, _) = runner.collect_stream(stream, None).await.unwrap();
    let result = ProstMessageCodec::deserialize_message::<CommandResult>(&bytes).unwrap();
    result.stdout.unwrap_or_default()
}

async fn session_output(runner: &mut CommandRunnerImpl, script: &str) -> String {
    let (_sender, stream) = start(runner, &session("sh", &["-c", script])).await;
    finish(stream).await.text()
}

/// What each of the three ways of starting a process sees as `name`.
async fn seen_by_every_method(runner: &mut CommandRunnerImpl, name: &str) -> [String; 3] {
    let script = echo_script(name);
    let args = shell(&script);
    [
        run_output(runner, &args).await,
        run_stream_output(runner, &args).await,
        session_output(runner, &script).await,
    ]
}

#[tokio::test]
async fn worker_variables_are_hidden_by_default() {
    // Otherwise `[]` would be seen whatever the settings.
    assert!(!worker_value().is_empty());
    let mut unloaded = CommandRunnerImpl::new();
    let mut empty = CommandRunnerImpl::new();
    empty.load(Vec::new()).await.unwrap();
    for runner in [&mut unloaded, &mut empty] {
        for seen in seen_by_every_method(runner, WORKER_ONLY).await {
            assert!(seen.contains("[]"), "{seen:?}");
        }
    }
}

#[tokio::test]
async fn inherit_names_and_inherit_all_pass_a_worker_variable_to_every_method() {
    let expected = format!("[{}]", worker_value());
    for options in [
        EnvOptions {
            inherit_names: vec![WORKER_ONLY.to_string()],
            ..Default::default()
        },
        EnvOptions {
            inherit_all: true,
            ..Default::default()
        },
    ] {
        let mut runner = runner_with(options.clone()).await;
        for seen in seen_by_every_method(&mut runner, WORKER_ONLY).await {
            assert!(seen.contains(&expected), "{options:?}: {seen:?}");
        }
    }
}

#[tokio::test]
async fn vars_set_a_variable_for_every_method() {
    let mut runner = runner_with(EnvOptions {
        inherit_names: vec![WORKER_ONLY.to_string()],
        vars: HashMap::from([(WORKER_ONLY.to_string(), "from settings".to_string())]),
        ..Default::default()
    })
    .await;
    for seen in seen_by_every_method(&mut runner, WORKER_ONLY).await {
        assert!(seen.contains("[from settings]"), "{seen:?}");
    }
}

#[tokio::test]
async fn the_command_is_looked_up_in_the_path_from_vars() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("only-here");
    std::fs::write(&program, "#!/bin/sh\necho found\n").unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut runner = runner_with(EnvOptions {
        vars: HashMap::from([("PATH".to_string(), dir.path().display().to_string())]),
        ..Default::default()
    })
    .await;
    let args = ProstMessageCodec::serialize_message(&CommandArgs {
        command: "only-here".to_string(),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(run_output(&mut runner, &args).await.trim(), "found");
    assert_eq!(run_stream_output(&mut runner, &args).await.trim(), "found");
}

/// The worker's TERM describes another terminal than the session's.
#[tokio::test]
async fn a_session_gets_the_default_term() {
    let mut runner = CommandRunnerImpl::new();
    let seen = session_output(&mut runner, &echo_script("TERM")).await;
    assert!(seen.contains("[xterm]"), "{seen:?}");
}

#[tokio::test]
async fn malformed_settings_fail_to_load() {
    let mut runner = CommandRunnerImpl::new();
    let settings = CommandRunnerSettings {
        env_options: Some(EnvOptions {
            inherit_names: vec!["A*B".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_invalid(
        runner
            .load(ProstMessageCodec::serialize_message(&settings).unwrap())
            .await,
    );
}

/// Workers are created with JSON settings read through the published settings
/// proto, whose first message is taken as the settings type.
#[tokio::test]
async fn json_settings_with_env_options_reach_the_started_process() {
    use command_utils::protobuf::ProtobufDescriptor;

    let mut runner = CommandRunnerImpl::new();
    let descriptor = ProtobufDescriptor::new(&runner.runner_settings_proto()).unwrap();
    let message = descriptor.get_messages().first().cloned().unwrap();
    assert_eq!(message.name(), "CommandRunnerSettings");
    let settings = ProtobufDescriptor::json_value_to_message(
        message,
        &serde_json::json!({
            "env_options": {
                "inherit_names": [WORKER_ONLY],
                "vars": { "SET_BY_SETTINGS": "yes" },
            }
        }),
        // As the job path reads worker settings.
        true,
        true,
    )
    .unwrap();
    runner.load(settings).await.unwrap();
    // Every method applying the options is covered above; this checks the decoding.
    let script = format!(
        "{}; {}",
        echo_script(WORKER_ONLY),
        echo_script("SET_BY_SETTINGS")
    );
    let seen = run_output(&mut runner, &shell(&script)).await;
    assert!(seen.contains(&format!("[{}]", worker_value())), "{seen:?}");
    assert!(seen.contains("[yes]"), "{seen:?}");
}
