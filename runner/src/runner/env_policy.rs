//! Environment of the processes a runner starts: the worker's variables are
//! not passed on unless the worker settings name them.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};

use anyhow::Result;
use command_utils::protobuf::resolve::resolve_proto_imports;

use crate::jobworkerp::runner::EnvOptions;

const ENV_OPTIONS_PROTO: &str = include_str!("../../protobuf/jobworkerp/runner/env_options.proto");
const ENV_OPTIONS_PROTO_IMPORT: &str = "jobworkerp/runner/env_options.proto";

/// `settings_proto` with `EnvOptions` inlined: a published settings proto is
/// read on its own, with its first message as the settings type.
pub(crate) fn inline_env_options_proto(runner: &str, settings_proto: &str) -> String {
    resolve_proto_imports(
        settings_proto,
        &[(ENV_OPTIONS_PROTO_IMPORT, ENV_OPTIONS_PROTO)],
    )
    .unwrap_or_else(|error| {
        tracing::error!(%error, "failed to inline the {runner} settings proto imports");
        String::new()
    })
}

/// Variables inherited by default: they carry no secrets and many commands
/// expect them.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LANGUAGE",
    "LC_*",
    "TZ",
    "TMPDIR",
    "TERM",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

/// `TERM` of a terminal the settings give none for; Docker sets the same value
/// on its terminals.
const DEFAULT_TERM: &str = "xterm";

/// Which worker variables a started process inherits and what it sets.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct EnvPolicy {
    inherit_all: bool,
    inherit_names: Vec<String>,
    vars: BTreeMap<String, String>,
}

impl EnvPolicy {
    /// Checks the options of a `runner` worker here so that a malformed name
    /// fails the worker instead of being silently skipped when a process
    /// starts. Unset options are the defaults.
    pub(crate) fn from_options(runner: &str, options: Option<&EnvOptions>) -> Result<Self> {
        let options = options.cloned().unwrap_or_default();
        check_options(&options).map_err(|message| {
            crate::runner::invalid(format!("{runner} runner settings: {message}"))
        })?;
        Ok(Self {
            inherit_all: options.inherit_all,
            inherit_names: options.inherit_names,
            vars: options.vars.into_iter().collect(),
        })
    }

    /// Environment of a process started with pipes.
    fn build(
        &self,
        worker_env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        self.build_with_base(worker_env, BASE_ENV)
            .into_iter()
            .collect()
    }

    /// A command for `program` started with pipes, with this environment in
    /// place of the worker's.
    pub(crate) fn command(&self, program: impl AsRef<OsStr>) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(program);
        command.env_clear().envs(self.build(std::env::vars_os()));
        command
    }

    /// Environment of a process started on its own terminal: the worker's
    /// TERM describes a different terminal, so the base set does not supply it.
    pub(crate) fn build_for_terminal(
        &self,
        worker_env: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        let base: Vec<&str> = BASE_ENV
            .iter()
            .copied()
            .filter(|name| *name != "TERM")
            .collect();
        let mut env = self.build_with_base(worker_env, &base);
        env.entry("TERM".into())
            .or_insert_with(|| DEFAULT_TERM.into());
        env.into_iter().collect()
    }

    fn build_with_base(
        &self,
        worker_env: impl IntoIterator<Item = (OsString, OsString)>,
        base: &[&str],
    ) -> BTreeMap<OsString, OsString> {
        let inherits = |name: &OsString| {
            self.inherit_all
                || name.to_str().is_some_and(|name| {
                    base.iter().any(|pattern| matches(pattern, name))
                        || self
                            .inherit_names
                            .iter()
                            .any(|pattern| matches(pattern, name))
                })
        };
        let mut env: BTreeMap<OsString, OsString> = worker_env
            .into_iter()
            .filter(|(name, _)| inherits(name))
            .collect();
        env.extend(
            self.vars
                .iter()
                .map(|(name, value)| (name.into(), value.into())),
        );
        env
    }
}

/// A trailing `*` matches every name with that prefix.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => name == pattern,
    }
}

fn check_options(options: &EnvOptions) -> Result<(), String> {
    options
        .inherit_names
        .iter()
        .try_for_each(|pattern| check_inherit_pattern(pattern))?;
    options
        .vars
        .iter()
        .try_for_each(|(name, value)| check_var(name, value))
}

fn check_inherit_pattern(pattern: &str) -> Result<(), String> {
    let name = pattern.strip_suffix('*').unwrap_or(pattern);
    if name.contains('*') {
        Err(format!(
            "env_options.inherit_names entry {pattern:?} has `*` before its end; only a trailing `*` is allowed"
        ))
    } else {
        check_name("env_options.inherit_names entry", name)
    }
}

fn check_var(name: &str, value: &str) -> Result<(), String> {
    check_name("env_options.vars name", name)?;
    if value.contains('\0') {
        Err(format!("env_options.vars value of {name:?} contains NUL"))
    } else {
        Ok(())
    }
}

fn check_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains(['=', '\0']) {
        Err(format!("{what} {name:?} is empty or contains `=` or NUL"))
    } else {
        Ok(())
    }
}

/// The worker variable tests use to see what a started process inherits.
#[cfg(test)]
pub(crate) mod testing {
    /// Set by cargo on the test process, and not in the base set.
    pub(crate) const WORKER_ONLY: &str = "CARGO_MANIFEST_DIR";

    pub(crate) fn worker_value() -> String {
        std::env::var(WORKER_ONLY).expect("cargo sets CARGO_MANIFEST_DIR on tests")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::ffi::OsStringExt;

    use super::*;
    use crate::runner::terminal_session::assert_invalid;

    fn worker_env(vars: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        vars.iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    /// A worker environment with base variables and ones outside the base set.
    fn sample_worker_env() -> Vec<(OsString, OsString)> {
        worker_env(&[
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/worker"),
            ("LC_ALL", "C.UTF-8"),
            ("TERM", "screen"),
            ("FOO", "worker-foo"),
            ("PFX_A", "a"),
            ("PFX_B", "b"),
            ("OTHER", "other"),
            ("WORKFLOW_SECRET_TOKEN", "secret"),
            ("HTTP_PROXY", "http://user:pass@proxy"),
        ])
    }

    fn policy(options: EnvOptions) -> EnvPolicy {
        EnvPolicy::from_options("COMMAND", Some(&options)).unwrap()
    }

    fn names(env: &[(OsString, OsString)]) -> Vec<String> {
        let mut names: Vec<String> = env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
        env.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    #[test]
    fn default_passes_only_the_base_set() {
        let env = EnvPolicy::default().build(sample_worker_env());
        assert_eq!(names(&env), ["HOME", "LC_ALL", "PATH", "TERM"]);
        assert_eq!(value(&env, "PATH").unwrap(), "/usr/bin:/bin");
    }

    #[test]
    fn every_base_name_is_inherited() {
        let vars = [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "LANG",
            "LANGUAGE",
            "LC_CTYPE",
            "LC_ALL",
            "TZ",
            "TMPDIR",
            "TERM",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_HOME",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
        ];
        let env = EnvPolicy::default().build(vars.iter().map(|v| (v.into(), "x".into())));
        assert_eq!(env.len(), vars.len(), "{:?}", names(&env));
    }

    #[test]
    fn credential_carrying_variables_are_not_in_the_base_set() {
        let env = EnvPolicy::default().build(worker_env(&[
            ("SSH_AUTH_SOCK", "/tmp/agent"),
            ("GIT_CONFIG_COUNT", "1"),
            ("https_proxy", "http://proxy"),
            ("XDG_SESSION_ID", "3"),
            ("LCX", "near the LC_ prefix"),
        ]));
        assert!(env.is_empty(), "{:?}", names(&env));
    }

    #[test]
    fn empty_or_unset_options_are_the_default() {
        assert_eq!(policy(EnvOptions::default()), EnvPolicy::default());
        assert_eq!(
            EnvPolicy::from_options("COMMAND", None).unwrap(),
            EnvPolicy::default()
        );
    }

    #[test]
    fn the_error_names_the_runner() {
        let options = EnvOptions {
            inherit_names: vec!["*".to_string()],
            ..Default::default()
        };
        let error = EnvPolicy::from_options("PYTHON_COMMAND", Some(&options)).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("PYTHON_COMMAND runner settings:"),
            "{error:#}"
        );
    }

    /// A trailing `*` matches a prefix; any other name matches exactly.
    #[test]
    fn inherit_names_adds_the_names_it_matches() {
        for (pattern, added) in [("FOO", &["FOO"][..]), ("PFX_*", &["PFX_A", "PFX_B"])] {
            let env = policy(EnvOptions {
                inherit_names: vec![pattern.to_string()],
                ..Default::default()
            })
            .build(sample_worker_env());
            let mut expected = vec!["HOME", "LC_ALL", "PATH", "TERM"];
            expected.extend_from_slice(added);
            expected.sort();
            assert_eq!(names(&env), expected, "{pattern}");
        }
    }

    #[test]
    fn vars_win_over_the_inherited_value() {
        let env = policy(EnvOptions {
            inherit_names: vec!["FOO".to_string()],
            vars: HashMap::from([
                ("FOO".to_string(), "x".to_string()),
                ("NEW".to_string(), "n".to_string()),
            ]),
            ..Default::default()
        })
        .build(sample_worker_env());
        assert_eq!(value(&env, "FOO").unwrap(), "x");
        assert_eq!(value(&env, "NEW").unwrap(), "n");
        assert_eq!(env.iter().filter(|(k, _)| k == "FOO").count(), 1);
    }

    #[test]
    fn inherit_all_passes_everything() {
        let env = policy(EnvOptions {
            inherit_all: true,
            ..Default::default()
        })
        .build(sample_worker_env());
        assert_eq!(names(&env), names(&sample_worker_env()));
    }

    #[test]
    fn values_that_are_not_utf8_are_passed_on() {
        let raw = OsString::from_vec(vec![b'/', 0xff, b'x']);
        let env = EnvPolicy::default().build([(OsString::from("HOME"), raw.clone())]);
        assert_eq!(value(&env, "HOME"), Some(&raw));
    }

    #[test]
    fn a_name_that_is_not_utf8_is_passed_on_only_with_inherit_all() {
        let raw = vec![(OsString::from_vec(vec![b'P', 0xff]), OsString::from("x"))];
        assert!(
            policy(EnvOptions {
                inherit_names: vec!["P*".to_string()],
                ..Default::default()
            })
            .build(raw.clone())
            .is_empty()
        );
        let all = policy(EnvOptions {
            inherit_all: true,
            ..Default::default()
        });
        assert_eq!(all.build(raw).len(), 1);
    }

    #[test]
    fn a_terminal_gets_the_default_term_instead_of_the_workers() {
        let env = EnvPolicy::default().build_for_terminal(sample_worker_env());
        assert_eq!(value(&env, "TERM").unwrap(), DEFAULT_TERM);
        assert_eq!(names(&env), ["HOME", "LC_ALL", "PATH", "TERM"]);
    }

    #[test]
    fn a_terminal_gets_the_term_the_options_give() {
        let cases = [
            (
                EnvOptions {
                    inherit_names: vec!["TERM".to_string()],
                    ..Default::default()
                },
                "screen",
            ),
            (
                EnvOptions {
                    inherit_all: true,
                    ..Default::default()
                },
                "screen",
            ),
            (
                EnvOptions {
                    vars: HashMap::from([("TERM".to_string(), "vt100".to_string())]),
                    ..Default::default()
                },
                "vt100",
            ),
        ];
        for (options, term) in cases {
            let env = policy(options.clone()).build_for_terminal(sample_worker_env());
            assert_eq!(value(&env, "TERM").unwrap(), term, "{options:?}");
        }
    }

    #[test]
    fn malformed_inherit_names_are_rejected() {
        for name in ["", "*", "A*B", "*A", "A**", "A=B", "A\0B"] {
            assert_invalid(EnvPolicy::from_options(
                "COMMAND",
                Some(&EnvOptions {
                    inherit_names: vec![name.to_string()],
                    ..Default::default()
                }),
            ));
        }
    }

    #[test]
    fn malformed_vars_are_rejected() {
        for (key, value) in [("", "v"), ("A=B", "v"), ("A\0B", "v"), ("A", "x\0y")] {
            assert_invalid(EnvPolicy::from_options(
                "COMMAND",
                Some(&EnvOptions {
                    vars: HashMap::from([(key.to_string(), value.to_string())]),
                    ..Default::default()
                }),
            ));
        }
    }

    #[test]
    fn well_formed_options_are_accepted() {
        let options = EnvOptions {
            inherit_names: vec!["A".to_string(), "DOCKER_*".to_string()],
            vars: HashMap::from([("PATH".to_string(), String::new())]),
            ..Default::default()
        };
        assert!(EnvPolicy::from_options("COMMAND", Some(&options)).is_ok());
    }
}
