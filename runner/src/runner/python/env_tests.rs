//! The environment PYTHON_COMMAND gives to the script and to `uv`.

use std::collections::HashMap;

use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};

use super::PythonCommandRunner;
use crate::jobworkerp::runner::{
    EnvOptions, PythonCommandArgs, PythonCommandResult, PythonCommandRunnerSettings,
    python_command_args, python_command_runner_settings,
};
use crate::runner::env_policy::testing::{WORKER_ONLY, worker_value};
use crate::runner::terminal_session::assert_invalid;
use crate::runner::{RunnerSpec, RunnerTrait};

fn to_map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Settings that install `requests`, with `env_options`.
fn installing_requests(env_options: EnvOptions) -> PythonCommandRunnerSettings {
    PythonCommandRunnerSettings {
        requirements_spec: Some(python_command_runner_settings::RequirementsSpec::Packages(
            python_command_runner_settings::PackagesList {
                list: vec!["requests".to_string()],
            },
        )),
        ..settings(env_options)
    }
}

fn settings(env_options: EnvOptions) -> PythonCommandRunnerSettings {
    PythonCommandRunnerSettings {
        python_version: "3.12".to_string(),
        env_options: Some(env_options),
        ..Default::default()
    }
}

async fn loaded(settings: PythonCommandRunnerSettings) -> PythonCommandRunner {
    let mut runner = PythonCommandRunner::new();
    runner
        .load(ProstMessageCodec::serialize_message(&settings).unwrap())
        .await
        .unwrap();
    runner
}

async fn output_of(
    runner: &mut PythonCommandRunner,
    script: &str,
    env_vars: HashMap<String, String>,
) -> String {
    let args = ProstMessageCodec::serialize_message(&PythonCommandArgs {
        env_vars,
        script: Some(python_command_args::Script::ScriptContent(
            script.to_string(),
        )),
        with_stderr: true,
        ..Default::default()
    })
    .unwrap();
    let (result, _) = runner.run(&args, HashMap::new(), None).await;
    let result =
        ProstMessageCodec::deserialize_message::<PythonCommandResult>(&result.unwrap()).unwrap();
    assert_eq!(result.exit_code, 0, "{result:?}");
    result.output
}

/// What the script sees as each of `names`, bracketed so that an unset
/// variable shows as `[]`.
async fn seen(
    runner: &mut PythonCommandRunner,
    names: &[&str],
    env_vars: HashMap<String, String>,
) -> Vec<String> {
    let script = format!(
        "import os\nfor name in {names:?}:\n    print('[' + os.environ.get(name, '') + ']')\n"
    );
    output_of(runner, &script, env_vars)
        .await
        .lines()
        .map(str::to_string)
        .collect()
}

fn bracketed(value: &str) -> String {
    format!("[{value}]")
}

#[tokio::test]
async fn worker_variables_are_hidden_from_the_script_by_default() {
    let mut runner = loaded(settings(EnvOptions::default())).await;
    let seen = seen(&mut runner, &[WORKER_ONLY, "PATH", "HOME"], HashMap::new()).await;
    assert_eq!(seen[0], "[]", "{seen:?}");
    assert_eq!(seen[1], bracketed(&std::env::var("PATH").unwrap()));
    assert_eq!(seen[2], bracketed(&std::env::var("HOME").unwrap()));
}

#[tokio::test]
async fn inherit_names_and_inherit_all_pass_a_worker_variable() {
    for options in [
        EnvOptions {
            inherit_names: vec!["CARGO_*".to_string()],
            ..Default::default()
        },
        EnvOptions {
            inherit_all: true,
            ..Default::default()
        },
    ] {
        let mut runner = loaded(settings(options.clone())).await;
        let seen = seen(&mut runner, &[WORKER_ONLY], HashMap::new()).await;
        assert_eq!(seen, [bracketed(&worker_value())], "{options:?}");
    }
}

/// The args choose the script, so their variables are applied last.
#[tokio::test]
async fn env_vars_of_the_args_win_over_the_settings_vars() {
    let mut runner = loaded(settings(EnvOptions {
        vars: to_map(&[("SHARED", "settings"), ("FROM_SETTINGS", "s")]),
        ..Default::default()
    }))
    .await;
    let seen = seen(
        &mut runner,
        &["SHARED", "FROM_SETTINGS", "FROM_ARGS"],
        to_map(&[("SHARED", "args"), ("FROM_ARGS", "a")]),
    )
    .await;
    assert_eq!(seen, ["[args]", "[s]", "[a]"]);
}

#[tokio::test]
async fn malformed_env_options_fail_to_load() {
    let mut runner = PythonCommandRunner::new();
    let settings = settings(EnvOptions {
        inherit_names: vec!["A*B".to_string()],
        ..Default::default()
    });
    assert_invalid(
        runner
            .load(ProstMessageCodec::serialize_message(&settings).unwrap())
            .await,
    );
}

/// The base set is enough for `uv` to create the venv and install packages.
#[tokio::test]
async fn packages_install_with_the_default_environment() {
    let mut runner = loaded(installing_requests(EnvOptions::default())).await;
    let output = output_of(
        &mut runner,
        "import requests\nprint('ok')\n",
        HashMap::new(),
    )
    .await;
    assert_eq!(output.trim(), "ok");
}

/// `uv` gets the same environment as the script: here an index that cannot be
/// reached makes the install fail.
#[tokio::test]
async fn settings_vars_reach_uv() {
    let settings = installing_requests(EnvOptions {
        vars: to_map(&[
            ("UV_INDEX_URL", "http://127.0.0.1:9/simple"),
            ("UV_NO_CACHE", "1"),
            ("UV_HTTP_RETRIES", "0"),
        ]),
        ..Default::default()
    });
    let mut runner = PythonCommandRunner::new();
    let result = runner
        .load(ProstMessageCodec::serialize_message(&settings).unwrap())
        .await;
    assert!(result.is_err(), "uv used an index other than the one set");
}

/// Workers are created with JSON settings read through the published settings
/// proto, whose first message is taken as the settings type.
#[tokio::test]
async fn json_settings_with_env_options_reach_the_script() {
    use command_utils::protobuf::ProtobufDescriptor;

    let mut runner = PythonCommandRunner::new();
    let descriptor = ProtobufDescriptor::new(&runner.runner_settings_proto()).unwrap();
    let message = descriptor.get_messages().first().cloned().unwrap();
    assert_eq!(message.name(), "PythonCommandRunnerSettings");
    let settings = ProtobufDescriptor::json_value_to_message(
        message,
        &serde_json::json!({
            "python_version": "3.12",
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
    let seen = seen(
        &mut runner,
        &[WORKER_ONLY, "SET_BY_SETTINGS"],
        HashMap::new(),
    )
    .await;
    assert_eq!(seen, [bracketed(&worker_value()), "[yes]".to_string()]);
}

#[test]
fn the_settings_schema_has_env_options() {
    let schema: serde_json::Value =
        serde_json::from_str(&PythonCommandRunner::new().settings_schema()).unwrap();
    let env_options =
        &schema["definitions"]["PythonCommandRunnerSettings"]["properties"]["env_options"];
    assert!(env_options.is_object(), "{schema:#}");
    let options = env_options["$ref"]
        .as_str()
        .and_then(|reference| reference.strip_prefix("#/definitions/"))
        .map(|name| &schema["definitions"][name]["properties"])
        .expect("env_options refers to a definition");
    for field in ["inherit_all", "inherit_names", "vars"] {
        assert!(options[field].is_object(), "{field}: {schema:#}");
    }
}
