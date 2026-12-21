//! The environment `run.shell` and `run.script` give to the processes they
//! start: `environment` sets variables, `inheritEnvironmentNames` passes named
//! worker variables, and other worker variables stay hidden.
//!
//! Run with:
//! ```sh
//! cargo test --package tests-with-worker --test app_wrapper -- \
//!     run_process_environment_test --test-threads=1 --nocapture
//! ```
//!
//! Prerequisites: Redis (Hybrid mode), and `uv` with Python for the script
//! test. The backend worker is started in this process, so the variables set
//! here are the worker's.

use super::workflow_standard_error_integration_test::{EnvVarGuard, run_with_worker};
use anyhow::Result;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::jobworkerp::runner::workflow_result::WorkflowStatus;
use serde_json::{Value, json};

const INHERITED: &str = "JWP_TEST_INHERITED_VAR";
const HIDDEN: &str = "JWP_TEST_HIDDEN_VAR";

fn single_task_workflow(task: Value) -> String {
    json!({
        "document": {
            "dsl": "1.0.0",
            "namespace": "test",
            "name": "run-process-environment",
            "version": "1.0.0"
        },
        "do": [ { "show": task } ]
    })
    .to_string()
}

/// Runs `task` with one worker variable to inherit and one to keep hidden, and
/// returns its stdout.
async fn stdout_with_worker_variables(task: Value) -> Result<String> {
    let _inherited = EnvVarGuard::set(INHERITED, "inherited-value");
    let _hidden = EnvVarGuard::set(HIDDEN, "hidden-value");
    let result = run_with_worker(single_task_workflow(task)).await?;
    assert_eq!(
        result.status,
        WorkflowStatus::Completed as i32,
        "{:?}",
        result.error_message
    );
    let output: Value = serde_json::from_str(&result.output)?;
    Ok(output.as_str().unwrap_or_default().trim().to_string())
}

fn shell_task(use_streaming: bool) -> Value {
    json!({
        "useStreaming": use_streaming,
        "run": { "shell": {
            "command": "sh",
            "args": ["-c", format!("echo \"[$GREETING][${INHERITED}][${HIDDEN}]\"")],
            "environment": { "GREETING": "${ \"hel\" + \"lo\" }" },
            "inheritEnvironmentNames": [INHERITED]
        } }
    })
}

#[test]
fn shell_sees_its_environment_and_the_inherited_variables_only() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        for use_streaming in [false, true] {
            let stdout = stdout_with_worker_variables(shell_task(use_streaming)).await?;
            assert_eq!(
                stdout, "[hello][inherited-value][]",
                "useStreaming: {use_streaming}"
            );
        }
        Ok(())
    })
}

#[test]
fn script_sees_the_inherited_variables_only() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let code = format!(
            "import os\nprint('[' + os.environ.get('{INHERITED}', '') + '][' + os.environ.get('{HIDDEN}', '') + ']')\n"
        );
        let stdout = stdout_with_worker_variables(json!({
            "run": { "script": {
                "language": "python",
                "code": code,
                "inheritEnvironmentNames": [INHERITED]
            } }
        }))
        .await?;
        assert_eq!(stdout, "[inherited-value][]");
        Ok(())
    })
}
