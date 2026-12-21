//! Checks of built-in runner settings that need no runner instance, so that a
//! worker whose settings its runner would reject fails when it is created or
//! updated, not when its jobs run.

use anyhow::Result;
use proto::jobworkerp::data::RunnerType;

use crate::runner::{command, docker, python};

/// Checks the values in `settings` (already known to decode) of a built-in
/// runner of `runner_type`. Runners without such checks accept any settings.
pub fn validate_builtin_settings(runner_type: RunnerType, settings: &[u8]) -> Result<()> {
    match runner_type {
        RunnerType::Command => command::validate_settings(settings),
        RunnerType::Docker => docker::validate_settings(settings),
        RunnerType::PythonCommand => python::validate_settings(settings),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobworkerp::runner::{
        CommandRunnerSettings, DockerRunnerSettings, EnvOptions, PythonCommandRunnerSettings,
    };
    use crate::runner::terminal_session::assert_invalid;
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};

    fn validate_command(
        env_options: EnvOptions,
        default_stream_timeout_ms: Option<u64>,
    ) -> Result<()> {
        let settings = ProstMessageCodec::serialize_message(&CommandRunnerSettings {
            env_options: Some(env_options),
            default_stream_timeout_ms,
        })
        .unwrap();
        validate_builtin_settings(RunnerType::Command, &settings)
    }

    #[test]
    fn command_settings_with_malformed_env_options_are_invalid() {
        for pattern in ["*", "A*B", ""] {
            assert_invalid(validate_command(
                EnvOptions {
                    inherit_names: vec![pattern.to_string()],
                    ..Default::default()
                },
                None,
            ));
        }
        assert_invalid(validate_command(
            EnvOptions {
                vars: [("A=B".to_string(), "v".to_string())].into(),
                ..Default::default()
            },
            None,
        ));
    }

    #[test]
    fn python_command_settings_with_malformed_env_options_are_invalid() {
        let validate = |env_options: EnvOptions| {
            let settings = ProstMessageCodec::serialize_message(&PythonCommandRunnerSettings {
                python_version: "3.12".to_string(),
                env_options: Some(env_options),
                ..Default::default()
            })
            .unwrap();
            validate_builtin_settings(RunnerType::PythonCommand, &settings)
        };
        assert_invalid(validate(EnvOptions {
            inherit_names: vec!["A*B".to_string()],
            ..Default::default()
        }));
        validate(EnvOptions {
            inherit_names: vec!["UV_*".to_string()],
            ..Default::default()
        })
        .unwrap();
    }

    #[test]
    fn a_zero_default_stream_timeout_is_invalid() {
        assert_invalid(validate_command(EnvOptions::default(), Some(0)));
        let docker = ProstMessageCodec::serialize_message(&DockerRunnerSettings {
            default_stream_timeout_ms: Some(0),
            ..Default::default()
        })
        .unwrap();
        assert_invalid(validate_builtin_settings(RunnerType::Docker, &docker));
    }

    #[test]
    fn valid_and_empty_settings_pass() {
        validate_command(
            EnvOptions {
                inherit_names: vec!["CARGO_*".to_string()],
                vars: [("A".to_string(), "v".to_string())].into(),
                ..Default::default()
            },
            Some(1000),
        )
        .unwrap();
        for runner_type in [
            RunnerType::Command,
            RunnerType::Docker,
            RunnerType::PythonCommand,
            RunnerType::HttpRequest,
        ] {
            validate_builtin_settings(runner_type, &[]).unwrap();
        }
    }

    #[test]
    fn runners_without_checks_accept_any_settings() {
        validate_builtin_settings(RunnerType::HttpRequest, b"not a message").unwrap();
    }
}
