//! Integration tests for Workflow Unified Runner (multi-method support)
//! Tests the unified WORKFLOW runner with 'run' and 'create' methods

#![allow(clippy::uninlined_format_args)]

use anyhow::Result;
use app::module::test::create_hybrid_test_app;
use app_wrapper::modules::AppWrapperModule;
use app_wrapper::workflow::runner::unified::WorkflowUnifiedRunnerImpl;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::jobworkerp::runner::create_workflow_args::WorkflowSource as CreateWorkflowSource;
use jobworkerp_runner::jobworkerp::runner::workflow_result::WorkflowStatus;
use jobworkerp_runner::jobworkerp::runner::workflow_run_args::Checkpoint;
use jobworkerp_runner::jobworkerp::runner::workflow_run_args::WorkflowSource as RunWorkflowSource;
use jobworkerp_runner::jobworkerp::runner::workflow_run_args::checkpoint::{
    CheckPointContext as CheckpointData, TaskCheckPointContext as CheckpointTask,
    WorkflowCheckPointContext as CheckpointWorkflow,
};
use jobworkerp_runner::jobworkerp::runner::workflow_runner_settings::WorkflowSource as SettingsWorkflowSource;
use jobworkerp_runner::jobworkerp::runner::{
    CreateWorkflowArgs, CreateWorkflowResult, WorkflowResult, WorkflowRunArgs,
    WorkflowRunnerSettings,
};
use jobworkerp_runner::runner::RunnerTrait;
use prost::Message;
use proto::jobworkerp::data::RunnerType;
use std::collections::HashMap;
use std::sync::Arc;

/// Simple test workflow definition
fn create_simple_workflow_json() -> String {
    r#"{
        "document": {
            "dsl": "0.0.1",
            "namespace": "test",
            "name": "simple-test-workflow",
            "version": "1.0.0"
        },
        "input": {
            "from": ".testInput"
        },
        "do": [
            {
                "echo-task": {
                    "run": {
                        "runner": {
                            "name": "COMMAND",
                            "arguments": {
                                "command": "echo",
                                "args": ["test"]
                            }
                        }
                    }
                }
            }
        ]
    }"#
    .to_string()
}

/// Create test workflow unified runner
async fn create_test_unified_runner() -> Result<WorkflowUnifiedRunnerImpl> {
    let (_, runner) = create_test_unified_runner_with_app().await?;
    Ok(runner)
}

/// Create test workflow unified runner with app module access (for DB verification)
async fn create_test_unified_runner_with_app()
-> Result<(Arc<app::module::AppModule>, WorkflowUnifiedRunnerImpl)> {
    let app_module = Arc::new(create_hybrid_test_app().await?);
    let app_wrapper_module = Arc::new(AppWrapperModule::new_by_env(None));
    let runner = WorkflowUnifiedRunnerImpl::new(app_wrapper_module, app_module.clone())?;
    Ok((app_module, runner))
}

/// Create runner settings with workflow definition (using new WorkflowRunnerSettings)
fn create_workflow_settings(workflow_json: &str) -> Vec<u8> {
    create_workflow_settings_with_context(workflow_json, None)
}

/// Create runner settings with workflow definition and optional context
fn create_workflow_settings_with_context(workflow_json: &str, context: Option<&str>) -> Vec<u8> {
    runner_settings(
        SettingsWorkflowSource::WorkflowData(workflow_json.to_string()),
        context,
        false,
    )
}

#[test]
#[ignore = "need backend with same db"]
fn test_unified_runner_run_method_default() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        let workflow_json = create_simple_workflow_json();
        runner
            .load(create_workflow_settings(&workflow_json))
            .await?;

        // Use new WorkflowRunArgs (no workflow_source since it's in settings)
        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "Hello from unified runner"}"#.to_string(),
            ..Default::default()
        };

        let args_bytes = args.encode_to_vec();

        // Test with None (should default to "run")
        let (result, _metadata) = runner.run(&args_bytes, HashMap::new(), None).await;

        let output = result?;
        let response = WorkflowResult::decode(&output[..])?;

        tracing::info!("Workflow result: {:?}", response);
        // Verify success: output is present and status indicates success (0)
        assert!(
            !response.output.is_empty() && response.status == 0,
            "Expected non-empty output and success status (0), got output='{}', status={}",
            response.output,
            response.status
        );

        tracing::info!("Unified runner run method (default) test passed!");
        Ok(())
    })
}

#[test]
#[ignore = "need backend with same db"]
fn test_unified_runner_run_method_explicit() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        let workflow_json = create_simple_workflow_json();
        runner
            .load(create_workflow_settings(&workflow_json))
            .await?;

        // Use new WorkflowRunArgs (no workflow_source since it's in settings)
        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "Hello with explicit run"}"#.to_string(),
            ..Default::default()
        };

        let args_bytes = args.encode_to_vec();

        // Test with explicit "run" method
        let (result, _metadata) = runner.run(&args_bytes, HashMap::new(), Some("run")).await;

        let output = result?;
        let response = WorkflowResult::decode(&output[..])?;

        tracing::info!("Workflow result: {:?}", response);
        // Verify success: output is present and status indicates success (0)
        assert!(
            !response.output.is_empty() && response.status == 0,
            "Expected non-empty output and success status (0), got output='{}', status={}",
            response.output,
            response.status
        );

        tracing::info!("Unified runner run method (explicit) test passed!");
        Ok(())
    })
}

#[test]
fn test_unified_runner_create_method() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        // Create method doesn't need settings loaded
        runner.load(vec![]).await?;

        let workflow_json = create_simple_workflow_json();
        let args = CreateWorkflowArgs {
            name: "test-created-workflow".to_string(),
            workflow_source: Some(CreateWorkflowSource::WorkflowData(workflow_json)),
            worker_options: None,
            workflow_context: None,
        };

        let args_bytes = args.encode_to_vec();

        // Test with "create" method
        let (result, _metadata) = runner
            .run(&args_bytes, HashMap::new(), Some("create"))
            .await;

        let output = result?;
        let response = CreateWorkflowResult::decode(&output[..])?;

        tracing::info!("Create workflow result: {:?}", response);
        assert!(response.worker_id.is_some());

        tracing::info!("Unified runner create method test passed!");
        Ok(())
    })
}

#[test]
fn test_unified_runner_unknown_method_error() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;

        // Use new WorkflowRunArgs with workflow in args (since settings is empty)
        let workflow_json = create_simple_workflow_json();
        let args = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(workflow_json)),
            input: r#"{"testInput": "test"}"#.to_string(),
            ..Default::default()
        };

        let args_bytes = args.encode_to_vec();

        // Call with unknown method
        let (result, _metadata) = runner
            .run(&args_bytes, HashMap::new(), Some("unknown_method"))
            .await;

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("Unknown method"),
            "Expected 'Unknown method' error, got: {}",
            err_msg
        );

        tracing::info!("Unknown method error test passed!");
        Ok(())
    })
}

#[test]
fn test_unified_runner_create_invalid_workflow() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;

        // Invalid workflow JSON (missing required fields)
        let invalid_workflow = r#"{"invalid": "workflow"}"#;
        let args = CreateWorkflowArgs {
            name: "invalid-workflow".to_string(),
            workflow_source: Some(CreateWorkflowSource::WorkflowData(
                invalid_workflow.to_string(),
            )),
            worker_options: None,
            workflow_context: None,
        };

        let args_bytes = args.encode_to_vec();

        let (result, _metadata) = runner
            .run(&args_bytes, HashMap::new(), Some("create"))
            .await;

        // Should fail due to invalid workflow
        assert!(result.is_err());
        tracing::info!(
            "Invalid workflow correctly rejected: {}",
            result.unwrap_err()
        );

        tracing::info!("Create invalid workflow error test passed!");
        Ok(())
    })
}

#[test]
fn test_unified_runner_create_empty_name_error() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;

        let workflow_json = create_simple_workflow_json();
        let args = CreateWorkflowArgs {
            name: "".to_string(), // Empty name should fail
            workflow_source: Some(CreateWorkflowSource::WorkflowData(workflow_json)),
            worker_options: None,
            workflow_context: None,
        };

        let args_bytes = args.encode_to_vec();

        let (result, _metadata) = runner
            .run(&args_bytes, HashMap::new(), Some("create"))
            .await;

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("empty") || err_msg.contains("name"),
            "Expected empty name error, got: {}",
            err_msg
        );

        tracing::info!("Empty name error test passed!");
        Ok(())
    })
}

/// E2E test: WORKFLOW.create → verify RunnerType::Workflow in DB → WORKFLOW.run
#[test]
#[ignore = "need backend with same db"]
fn test_workflow_create_verify_and_run_e2e() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let (app_module, mut runner) = create_test_unified_runner_with_app().await?;
        runner.load(vec![]).await?;

        // --- Phase 1: Create workflow via WORKFLOW.create ---
        let workflow_json = create_simple_workflow_json();
        let worker_name = "e2e-create-verify-run-workflow";
        let create_args = CreateWorkflowArgs {
            name: worker_name.to_string(),
            workflow_source: Some(CreateWorkflowSource::WorkflowData(workflow_json.clone())),
            worker_options: None,
            workflow_context: None,
        };
        let create_bytes = create_args.encode_to_vec();

        let (result, _) = runner
            .run(&create_bytes, HashMap::new(), Some("create"))
            .await;
        let output = result?;
        let create_result = CreateWorkflowResult::decode(&output[..])?;
        assert!(create_result.worker_id.is_some());
        let created_id = create_result.worker_id.unwrap().value;
        tracing::info!("Phase 1: Workflow created with worker_id={}", created_id);

        // --- Phase 2: Retrieve from DB and verify RunnerType is WORKFLOW ---
        let found_worker = app_module.worker_app.find_by_name(worker_name).await?;
        assert!(found_worker.is_some(), "Created worker not found in DB");
        let found_worker = found_worker.unwrap();
        let worker_data = found_worker.data.as_ref().expect("WorkerData should exist");

        assert_eq!(worker_data.name, worker_name);
        assert_eq!(
            worker_data.runner_id.as_ref().unwrap().value,
            RunnerType::Workflow as i64,
            "Worker must be registered as RunnerType::Workflow, got {:?}",
            RunnerType::try_from(worker_data.runner_id.as_ref().unwrap().value as i32)
        );
        tracing::info!("Phase 2: Worker verified as RunnerType::Workflow in DB");

        // --- Phase 3: Execute via WORKFLOW.run with the created workflow's settings ---
        // Load settings from the created worker (simulating what the worker process does)
        let mut run_runner = {
            let app_wrapper_module = Arc::new(AppWrapperModule::new_by_env(None));
            WorkflowUnifiedRunnerImpl::new(app_wrapper_module, app_module.clone())?
        };
        run_runner.load(worker_data.runner_settings.clone()).await?;

        let run_args = WorkflowRunArgs {
            workflow_source: None, // Uses settings from load()
            input: r#"{"testInput": "E2E test input"}"#.to_string(),
            ..Default::default()
        };
        let run_bytes = run_args.encode_to_vec();

        let (run_result, _) = run_runner
            .run(&run_bytes, HashMap::new(), Some("run"))
            .await;
        let run_output = run_result?;
        let workflow_result = WorkflowResult::decode(&run_output[..])?;

        assert!(
            !workflow_result.output.is_empty() && workflow_result.status == 0,
            "Expected successful workflow execution, got output='{}', status={}",
            workflow_result.output,
            workflow_result.status
        );
        tracing::info!(
            "Phase 3: Workflow executed successfully, output={}",
            workflow_result.output
        );

        tracing::info!("E2E test passed: create -> verify RunnerType::Workflow -> run");
        Ok(())
    })
}

/// Test: settings workflow_context is loaded and available during run
#[test]
#[ignore = "need backend with same db"]
fn test_workflow_run_with_settings_context() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        let workflow_json = create_simple_workflow_json();
        runner
            .load(create_workflow_settings_with_context(
                &workflow_json,
                Some(r#"{"env":"test","version":"1.0"}"#),
            ))
            .await?;

        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "with settings context"}"#.to_string(),
            workflow_context: None,
            ..Default::default()
        };
        let args_bytes = args.encode_to_vec();

        let (result, _) = runner.run(&args_bytes, HashMap::new(), Some("run")).await;
        let output = result?;
        let response = WorkflowResult::decode(&output[..])?;

        assert!(
            !response.output.is_empty() && response.status == 0,
            "Expected successful execution with settings context, got output='{}', status={}",
            response.output,
            response.status
        );

        tracing::info!("Settings context test passed!");
        Ok(())
    })
}

/// Test: settings and args workflow_context are merged (settings keys take precedence)
/// on a worker that lets args replace its workflow, so args may also pass a context.
#[test]
#[ignore = "need backend with same db"]
fn test_workflow_settings_context_merges_with_args() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        let workflow_json = create_simple_workflow_json();
        runner
            .load(runner_settings(
                SettingsWorkflowSource::WorkflowData(workflow_json),
                Some(r#"{"source":"settings","priority":"high"}"#),
                true,
            ))
            .await?;

        // args has overlapping key "source" and unique key "extra"
        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "context merge test"}"#.to_string(),
            workflow_context: Some(r#"{"source":"args","extra":"from_args"}"#.to_string()),
            ..Default::default()
        };
        let args_bytes = args.encode_to_vec();

        let (result, _) = runner.run(&args_bytes, HashMap::new(), Some("run")).await;
        let output = result?;
        let response = WorkflowResult::decode(&output[..])?;

        assert!(
            !response.output.is_empty() && response.status == 0,
            "Expected successful execution with merged context, got output='{}', status={}",
            response.output,
            response.status
        );

        tracing::info!("Settings context merges with args test passed!");
        Ok(())
    })
}

/// Test: invalid workflow_context JSON is rejected
#[test]
fn test_workflow_context_invalid_json_rejected() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner = create_test_unified_runner().await?;
        let workflow_json = create_simple_workflow_json();

        // Invalid JSON in settings → load() should fail
        let result = runner
            .load(create_workflow_settings_with_context(
                &workflow_json,
                Some("not valid json"),
            ))
            .await;
        assert!(
            result.is_err(),
            "load() should reject invalid JSON in settings"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("settings"),
            "Error should mention 'settings': {err_msg}"
        );

        // Reset runner for next test: args may pass a context only when the settings
        // do not fix the workflow.
        let mut runner = create_test_unified_runner().await?;
        runner
            .load(runner_settings(
                SettingsWorkflowSource::WorkflowData(workflow_json.clone()),
                None,
                true,
            ))
            .await?;

        // Invalid JSON in args → run() should fail
        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "test"}"#.to_string(),
            workflow_context: Some("bad json".to_string()),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), Some("run"))
            .await;
        assert!(result.is_err(), "run() should reject invalid JSON in args");
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("args"),
            "Error should mention 'args': {err_msg}"
        );

        // Non-object JSON in args → run() should fail
        let args = WorkflowRunArgs {
            workflow_source: None,
            input: r#"{"testInput": "test"}"#.to_string(),
            workflow_context: Some("[1,2,3]".to_string()),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), Some("run"))
            .await;
        assert!(
            result.is_err(),
            "run() should reject non-object JSON in args"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("JSON object"),
            "Error should mention 'JSON object': {err_msg}"
        );

        // Non-object JSON in settings → load() should fail
        let mut runner = create_test_unified_runner().await?;
        let result = runner
            .load(create_workflow_settings_with_context(
                &workflow_json,
                Some(r#""just a string""#),
            ))
            .await;
        assert!(
            result.is_err(),
            "load() should reject non-object JSON in settings"
        );

        tracing::info!("Invalid JSON rejection tests passed!");
        Ok(())
    })
}

#[test]
fn test_unified_runner_stream_reports_execution_failure_on_end() -> Result<()> {
    use futures::StreamExt;
    use jobworkerp_runner::jobworkerp::runner::{WorkflowResult, workflow_result::WorkflowStatus};
    use proto::jobworkerp::data::{StreamErrorCode, result_output_item};

    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;

        let workflow_json = create_simple_workflow_json().replace(
            r#""name": "COMMAND""#,
            r#""name": "NO_SUCH_RUNNER_FOR_TEST""#,
        );
        let args = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(workflow_json)),
            input: r#"{"testInput": "test"}"#.to_string(),
            ..Default::default()
        };

        let mut stream = runner
            .run_stream(&args.encode_to_vec(), HashMap::new(), Some("run"))
            .await?;
        let mut statuses = Vec::new();
        let mut end = None;
        while let Some(item) = stream.next().await {
            match item.item {
                Some(result_output_item::Item::Data(data)) => {
                    statuses.push(WorkflowResult::decode(data.as_slice())?.status);
                }
                Some(result_output_item::Item::End(trailer)) => {
                    end = Some(trailer);
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(
            statuses.last().copied(),
            Some(WorkflowStatus::Faulted as i32),
            "the Faulted result is still sent as data"
        );
        let error = end
            .expect("End must be sent")
            .error
            .expect("a workflow execution error must be reported on the End");
        assert_eq!(error.code, StreamErrorCode::ExecutionFailed as i32);
        assert_eq!(error.origin, "WORKFLOW");
        Ok(())
    })
}

// --- workflow_source override policy ---
// These runs use only `set` tasks, so they need no child jobs or backend workers.

fn set_workflow_json(name: &str, set: serde_json::Value) -> String {
    serde_json::json!({
        "document": {
            "dsl": "1.0.0",
            "namespace": "test",
            "name": name,
            "version": "1.0.0"
        },
        "do": [{ "emit": { "set": set } }]
    })
    .to_string()
}

fn runner_settings(
    source: SettingsWorkflowSource,
    context: Option<&str>,
    allow_override: bool,
) -> Vec<u8> {
    WorkflowRunnerSettings {
        workflow_source: Some(source),
        workflow_context: context.map(str::to_string),
        allow_workflow_source_override: allow_override,
    }
    .encode_to_vec()
}

fn settings_marker_workflow() -> SettingsWorkflowSource {
    SettingsWorkflowSource::WorkflowData(set_workflow_json(
        "settings-workflow",
        serde_json::json!({ "ran": "settings" }),
    ))
}

/// A runner whose settings fix `settings_marker_workflow()`.
async fn runner_with_settings_workflow(allow_override: bool) -> Result<WorkflowUnifiedRunnerImpl> {
    let mut runner = create_test_unified_runner().await?;
    runner
        .load(runner_settings(
            settings_marker_workflow(),
            None,
            allow_override,
        ))
        .await?;
    Ok(runner)
}

const ARGS_MARKER: &str = "args-workflow-marker";

fn run_args(source: Option<RunWorkflowSource>) -> Vec<u8> {
    WorkflowRunArgs {
        workflow_source: source,
        input: "{}".to_string(),
        ..Default::default()
    }
    .encode_to_vec()
}

fn marker_args() -> Vec<u8> {
    run_args(Some(args_marker_source()))
}

fn args_marker_source() -> RunWorkflowSource {
    RunWorkflowSource::WorkflowData(set_workflow_json(
        "args-workflow",
        serde_json::json!({ "ran": ARGS_MARKER }),
    ))
}

fn workflow_output(bytes: &[u8]) -> Result<serde_json::Value> {
    let result = WorkflowResult::decode(bytes)?;
    assert_eq!(result.status, 0, "workflow did not complete: {result:?}");
    Ok(serde_json::from_str(&result.output)?)
}

fn assert_invalid_parameter(error: &anyhow::Error) {
    assert!(
        matches!(
            error.downcast_ref::<JobWorkerError>(),
            Some(JobWorkerError::InvalidParameter(_))
        ),
        "expected InvalidParameter, got: {error:?}"
    );
}

fn assert_override_rejected(error: &anyhow::Error) {
    assert_invalid_parameter(error);
    let message = error.to_string();
    assert!(
        message.contains("allow_workflow_source_override"),
        "message should name the flag: {message}"
    );
    assert!(
        !message.contains(ARGS_MARKER),
        "message must not echo the args workflow: {message}"
    );
}

#[test]
fn missing_workflow_source_is_an_invalid_parameter() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;
        let (result, _) = runner.run(&run_args(None), HashMap::new(), None).await;
        assert_invalid_parameter(&result.expect_err("nothing to run"));
        Ok(())
    })
}

#[test]
fn missing_workflow_source_is_an_invalid_parameter_before_the_stream_starts() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;
        let result = runner
            .run_stream(&run_args(None), HashMap::new(), Some("run"))
            .await;
        match result {
            Ok(_) => panic!("nothing to stream"),
            Err(error) => assert_invalid_parameter(&error),
        }
        Ok(())
    })
}

#[test]
fn settings_workflow_runs_when_args_have_no_source() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(false).await?;
        let (result, _) = runner.run(&run_args(None), HashMap::new(), None).await;
        assert_eq!(workflow_output(&result?)?["ran"], "settings");
        Ok(())
    })
}

#[test]
fn args_source_is_rejected_when_settings_fix_the_workflow() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(false).await?;
        let (result, _) = runner.run(&marker_args(), HashMap::new(), None).await;
        assert_override_rejected(&result.expect_err("args workflow must not run"));
        Ok(())
    })
}

#[test]
fn args_source_is_rejected_before_the_stream_starts() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(false).await?;
        let result = runner
            .run_stream(&marker_args(), HashMap::new(), Some("run"))
            .await;
        match result {
            Ok(_) => panic!("args workflow must not start streaming"),
            Err(error) => assert_override_rejected(&error),
        }
        Ok(())
    })
}

#[test]
fn rejected_args_source_is_never_loaded() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(false).await?;
        // Loading either source would fail with a fetch or parse error, so getting
        // InvalidParameter shows the decision comes before any loading.
        for source in [
            RunWorkflowSource::WorkflowUrl("http://127.0.0.1:1/unreachable.yaml".to_string()),
            RunWorkflowSource::WorkflowData("do: [ {broken".to_string()),
        ] {
            let (result, _) = runner
                .run(&run_args(Some(source)), HashMap::new(), None)
                .await;
            assert_override_rejected(&result.expect_err("args workflow must not run"));
        }
        Ok(())
    })
}

#[test]
fn args_source_is_rejected_when_settings_use_a_workflow_url() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let path = std::env::temp_dir().join(format!(
            "workflow-override-settings-{}.json",
            std::process::id()
        ));
        std::fs::write(
            &path,
            set_workflow_json("settings-url-workflow", serde_json::json!({ "ran": "url" })),
        )?;
        let mut runner = create_test_unified_runner().await?;
        let loaded = runner
            .load(runner_settings(
                SettingsWorkflowSource::WorkflowUrl(path.to_string_lossy().into_owned()),
                None,
                false,
            ))
            .await;
        std::fs::remove_file(&path)?;
        loaded?;
        let (result, _) = runner.run(&marker_args(), HashMap::new(), None).await;
        assert_override_rejected(&result.expect_err("args workflow must not run"));
        Ok(())
    })
}

#[test]
fn args_source_replaces_settings_when_override_is_allowed() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(true).await?;
        let (result, _) = runner.run(&marker_args(), HashMap::new(), None).await;
        assert_eq!(workflow_output(&result?)?["ran"], ARGS_MARKER);
        Ok(())
    })
}

#[test]
fn allowed_override_still_merges_settings_context() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner
            .load(runner_settings(
                settings_marker_workflow(),
                Some(r#"{"a":"s","shared":"s"}"#),
                true,
            ))
            .await?;
        let args = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(set_workflow_json(
                "context-probe",
                serde_json::json!({ "a": "${$a}", "b": "${$b}", "shared": "${$shared}" }),
            ))),
            input: "{}".to_string(),
            workflow_context: Some(r#"{"b":"a","shared":"a"}"#.to_string()),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), None)
            .await;
        let output = workflow_output(&result?)?;
        assert_eq!(output["a"], "s");
        assert_eq!(output["b"], "a");
        assert_eq!(output["shared"], "s");
        Ok(())
    })
}

// --- args workflow_context on a worker whose settings fix the workflow ---

fn context_probe_workflow() -> String {
    set_workflow_json("context-probe", serde_json::json!({ "k": "${$k}" }))
}

/// A runner whose settings fix `context_probe_workflow()` with context `{"k": "settings"}`.
async fn fixed_context_probe_runner() -> Result<WorkflowUnifiedRunnerImpl> {
    let mut runner = create_test_unified_runner().await?;
    runner
        .load(runner_settings(
            SettingsWorkflowSource::WorkflowData(context_probe_workflow()),
            Some(r#"{"k":"settings"}"#),
            false,
        ))
        .await?;
    Ok(runner)
}

fn context_args(workflow_context: Option<&str>) -> Vec<u8> {
    WorkflowRunArgs {
        input: "{}".to_string(),
        workflow_context: workflow_context.map(str::to_string),
        ..Default::default()
    }
    .encode_to_vec()
}

const ARGS_CONTEXT_MARKER: &str = "args-context-marker";

fn assert_args_context_rejected(error: &anyhow::Error) {
    assert_invalid_parameter(error);
    let message = error.to_string();
    assert!(
        message.contains("allow_workflow_source_override"),
        "message should name the flag: {message}"
    );
    assert!(
        !message.contains(ARGS_CONTEXT_MARKER),
        "message must not echo the args context: {message}"
    );
}

#[test]
fn args_context_is_rejected_when_settings_fix_the_workflow() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = fixed_context_probe_runner().await?;
        for context in [
            format!(r#"{{"k":"{ARGS_CONTEXT_MARKER}"}}"#),
            format!(r#"{{"other":"{ARGS_CONTEXT_MARKER}"}}"#),
            String::new(),
        ] {
            let (result, _) = runner
                .run(&context_args(Some(&context)), HashMap::new(), None)
                .await;
            assert_args_context_rejected(&result.expect_err("args context must be rejected"));
        }
        Ok(())
    })
}

#[test]
fn args_context_is_rejected_before_the_stream_starts() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = fixed_context_probe_runner().await?;
        let args = context_args(Some(&format!(r#"{{"k":"{ARGS_CONTEXT_MARKER}"}}"#)));
        match runner.run_stream(&args, HashMap::new(), Some("run")).await {
            Ok(_) => panic!("args context must not start streaming"),
            Err(error) => assert_args_context_rejected(&error),
        }
        Ok(())
    })
}

#[test]
fn unset_or_empty_args_context_runs_with_the_settings_context() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = fixed_context_probe_runner().await?;
        for context in [None, Some("{}")] {
            let (result, _) = runner
                .run(&context_args(context), HashMap::new(), None)
                .await;
            assert_eq!(workflow_output(&result?)?["k"], "settings", "{context:?}");
        }
        Ok(())
    })
}

#[test]
fn args_context_is_used_when_settings_have_no_workflow() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;
        let args = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(context_probe_workflow())),
            input: "{}".to_string(),
            workflow_context: Some(r#"{"k":"args"}"#.to_string()),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), None)
            .await;
        assert_eq!(workflow_output(&result?)?["k"], "args");
        Ok(())
    })
}

// --- Liquid: names that the task input must not shadow ---

/// Adds `summary` as a runtime variable (a `set` also stores its values as context
/// variables), then reads every name through Liquid in a task whose input is the
/// workflow input, which has keys that collide with them.
fn liquid_probe_workflow() -> String {
    serde_json::json!({
        "document": {"dsl": "1.0.0", "namespace": "test", "name": "liquid-probe", "version": "1.0.0"},
        "do": [
            {"remember": {"set": {"summary": "runtime"}}},
            {"probe": {
                "input": {"from": "${ $workflow.input }"},
                "set": {
                    "prompt": "$${{{ prompt }}}",
                    "summary": "$${{{ summary }}}",
                    "workflow_input": "$${{{ workflow.input.prompt }}}",
                    "context_name": "$${{{ context.name }}}"
                }
            }}
        ]
    })
    .to_string()
}

fn liquid_probe_input() -> String {
    serde_json::json!({
        "prompt": "input",
        "summary": "input",
        "workflow": {"input": {"prompt": "forged"}},
        "context": {"name": "forged"}
    })
    .to_string()
}

#[test]
fn liquid_reads_built_ins_and_settings_context_over_input_keys() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner
            .load(runner_settings(
                SettingsWorkflowSource::WorkflowData(liquid_probe_workflow()),
                Some(r#"{"prompt":"settings"}"#),
                false,
            ))
            .await?;
        let args = WorkflowRunArgs {
            input: liquid_probe_input(),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), None)
            .await;
        let output = workflow_output(&result?)?;
        assert_eq!(output["prompt"], "settings");
        assert_eq!(output["workflow_input"], "input");
        assert_eq!(output["context_name"], "liquid-probe");
        // A variable added at runtime loses to the input.
        assert_eq!(output["summary"], "input");
        Ok(())
    })
}

/// `run.workflow` passes the parent's context to the child as args
/// `workflow_context`; those keys must keep losing to the child's input.
#[test]
fn liquid_reads_input_keys_over_args_context() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(vec![]).await?;
        let args = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(liquid_probe_workflow())),
            input: liquid_probe_input(),
            workflow_context: Some(r#"{"prompt":"args"}"#.to_string()),
            ..Default::default()
        };
        let (result, _) = runner
            .run(&args.encode_to_vec(), HashMap::new(), None)
            .await;
        let output = workflow_output(&result?)?;
        assert_eq!(output["prompt"], "input");
        assert_eq!(output["workflow_input"], "input");
        Ok(())
    })
}

// --- from_checkpoint and create on a worker whose settings fix the workflow ---

const HITL_WAIT_POSITION: &str = "/ROOT/do/1/ask";
const HITL_ANSWER_POSITION: &str = "/ROOT/do/2/answer";
const HITL_PREP_POSITION: &str = "/ROOT/do/0/prep";

/// Waits for human input after `ask`; `prep` saves an ordinary checkpoint.
fn hitl_workflow_json(checkpointing: bool) -> String {
    serde_json::json!({
        "document": {"dsl": "1.0.0", "namespace": "test", "name": "hitl-boundary", "version": "1.0.0"},
        "checkpointing": {"enabled": checkpointing, "storage": "memory"},
        "do": [
            {"prep": {"set": {"prepared": true}, "checkpoint": true}},
            {"ask": {"set": {"asked": "${ .question }"}, "then": "wait"}},
            {"answer": {"set": {"answer": "${ . }", "from_context": "${ $user_input }"}}}
        ]
    })
    .to_string()
}

fn hitl_settings(checkpointing: bool) -> Vec<u8> {
    runner_settings(
        SettingsWorkflowSource::WorkflowData(hitl_workflow_json(checkpointing)),
        None,
        false,
    )
}

/// Two runners that share one checkpoint store, like workers of one process.
async fn runners_sharing_checkpoints()
-> Result<(WorkflowUnifiedRunnerImpl, WorkflowUnifiedRunnerImpl)> {
    let app_module = Arc::new(create_hybrid_test_app().await?);
    let app_wrapper_module = Arc::new(AppWrapperModule::new_by_env(None));
    Ok((
        WorkflowUnifiedRunnerImpl::new(app_wrapper_module.clone(), app_module.clone())?,
        WorkflowUnifiedRunnerImpl::new(app_wrapper_module, app_module)?,
    ))
}

fn hitl_start_args(execution_id: &str) -> WorkflowRunArgs {
    WorkflowRunArgs {
        input: r#"{"question":"q"}"#.to_string(),
        execution_id: Some(execution_id.to_string()),
        ..Default::default()
    }
}

fn resume_args(execution_id: &str, position: &str, resume_output: &str) -> WorkflowRunArgs {
    WorkflowRunArgs {
        execution_id: Some(execution_id.to_string()),
        from_checkpoint: Some(Checkpoint {
            data: None,
            position: position.to_string(),
            resume_output: Some(resume_output.to_string()),
        }),
        ..Default::default()
    }
}

/// Checkpoint data a caller could forge: it resumes with `$user_input` set to `forged`.
fn forged_checkpoint_data() -> CheckpointData {
    CheckpointData {
        workflow: Some(CheckpointWorkflow {
            name: "hitl-boundary".to_string(),
            input: r#"{"question":"q"}"#.to_string(),
            context_variables: r#"{"user_input":"forged"}"#.to_string(),
        }),
        task: Some(CheckpointTask {
            input: "{}".to_string(),
            output: r#""forged""#.to_string(),
            context_variables: "{}".to_string(),
            flow_directive: "continue".to_string(),
        }),
    }
}

async fn run_workflow(
    runner: &mut WorkflowUnifiedRunnerImpl,
    args: &WorkflowRunArgs,
) -> Result<WorkflowResult> {
    let (result, _) = runner
        .run(&args.encode_to_vec(), HashMap::new(), None)
        .await;
    Ok(WorkflowResult::decode(&result?[..])?)
}

/// Runs until the workflow waits to resume at `HITL_WAIT_POSITION`.
async fn wait_for_input(
    runner: &mut WorkflowUnifiedRunnerImpl,
    args: &WorkflowRunArgs,
) -> Result<()> {
    let result = run_workflow(runner, args).await?;
    assert_eq!(
        result.status,
        WorkflowStatus::Waiting as i32,
        "workflow did not wait: {result:?}"
    );
    assert_eq!(result.position, HITL_WAIT_POSITION);
    Ok(())
}

/// The `$user_input` the resumed workflow read.
async fn resume_answer(
    runner: &mut WorkflowUnifiedRunnerImpl,
    args: &WorkflowRunArgs,
) -> Result<serde_json::Value> {
    Ok(resume_output_of(runner, args).await?["from_context"].clone())
}

/// The output of the resumed workflow, which must complete.
async fn resume_output_of(
    runner: &mut WorkflowUnifiedRunnerImpl,
    args: &WorkflowRunArgs,
) -> Result<serde_json::Value> {
    let result = run_workflow(runner, args).await?;
    assert_eq!(
        result.status,
        WorkflowStatus::Completed as i32,
        "resumed workflow did not complete: {result:?}"
    );
    workflow_output(&result.encode_to_vec())
}

/// Both `run` and `run_stream` refuse `args` with InvalidParameter before anything starts.
async fn assert_refused_before_start(
    runner: &mut WorkflowUnifiedRunnerImpl,
    args: &impl Message,
    using: Option<&str>,
) {
    let args = args.encode_to_vec();
    let (result, _) = runner.run(&args, HashMap::new(), using).await;
    assert_invalid_parameter(&result.expect_err("run should be refused"));
    let error = runner
        .run_stream(&args, HashMap::new(), using)
        .await
        .err()
        .expect("run_stream should be refused before the stream starts");
    assert_invalid_parameter(&error);
}

#[test]
fn fixed_worker_resumes_its_wait_with_resume_output() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        wait_for_input(&mut runner, &hitl_start_args("k2")).await?;
        let answer = resume_answer(
            &mut runner,
            &resume_args("k2", HITL_WAIT_POSITION, r#"{"ok":true}"#),
        )
        .await?;
        assert_eq!(answer, serde_json::json!({"ok": true}));
        Ok(())
    })
}

/// The task after the wait receives the resume value as its input, like it would
/// receive the output of the waiting task had the run not waited.
#[test]
fn the_next_task_receives_the_resume_output_as_its_input() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        wait_for_input(&mut runner, &hitl_start_args("k20")).await?;
        let output = resume_output_of(
            &mut runner,
            &resume_args("k20", HITL_WAIT_POSITION, r#"{"ok":true}"#),
        )
        .await?;
        assert_eq!(
            output,
            serde_json::json!({"answer": {"ok": true}, "from_context": {"ok": true}})
        );
        Ok(())
    })
}

/// Without a resume value the next task receives the output of the waiting task,
/// and the run does not wait again.
#[test]
fn resume_without_resume_output_continues_with_the_waiting_task_output() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // `$user_input` is unset without a resume value, so this workflow does not read it.
        let mut workflow: serde_json::Value = serde_json::from_str(&hitl_workflow_json(true))?;
        workflow["do"][1]["ask"]["set"] = serde_json::json!({"asked": "yes"});
        workflow["do"][2] = serde_json::json!({"answer": {"set": {"answer": "${ . }"}}});
        let mut runner = create_test_unified_runner().await?;
        runner
            .load(runner_settings(
                SettingsWorkflowSource::WorkflowData(workflow.to_string()),
                None,
                false,
            ))
            .await?;
        wait_for_input(&mut runner, &hitl_start_args("k21")).await?;
        let mut args = resume_args("k21", HITL_WAIT_POSITION, "");
        args.from_checkpoint.as_mut().unwrap().resume_output = None;
        let output = resume_output_of(&mut runner, &args).await?;
        assert_eq!(output["answer"], serde_json::json!({"asked": "yes"}));
        Ok(())
    })
}

#[test]
fn resume_output_is_read_like_input() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        wait_for_input(&mut runner, &hitl_start_args("k12")).await?;
        for (resume_output, expected) in [
            (r#"{"a": 1}"#, serde_json::json!({"a": 1})),
            (r#""yes""#, serde_json::json!("yes")),
            ("yes", serde_json::json!("yes")),
            ("123", serde_json::json!(123)),
        ] {
            let answer = resume_answer(
                &mut runner,
                &resume_args("k12", HITL_WAIT_POSITION, resume_output),
            )
            .await?;
            assert_eq!(answer, expected, "resume_output {resume_output}");
        }
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_checkpoint_data() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        wait_for_input(&mut runner, &hitl_start_args("k1")).await?;
        let mut args = resume_args("k1", HITL_WAIT_POSITION, r#""ok""#);
        args.from_checkpoint.as_mut().unwrap().data = Some(forged_checkpoint_data());
        assert_refused_before_start(&mut runner, &args, None).await;
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_a_position_without_its_checkpoint() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        // Nothing was saved under this execution id.
        assert_refused_before_start(
            &mut runner,
            &resume_args("k3-none", HITL_WAIT_POSITION, r#""ok""#),
            None,
        )
        .await;
        // A position the workflow does not define.
        wait_for_input(&mut runner, &hitl_start_args("k3")).await?;
        assert_refused_before_start(
            &mut runner,
            &resume_args("k3", "/ROOT/do/9/missing", r#""ok""#),
            None,
        )
        .await;
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_resume_without_checkpointing() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(false)).await?;
        assert_refused_before_start(
            &mut runner,
            &resume_args("k4", HITL_WAIT_POSITION, r#""ok""#),
            None,
        )
        .await;
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_resume_without_execution_id() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        let mut args = resume_args("k11", HITL_WAIT_POSITION, r#""ok""#);
        args.execution_id = None;
        assert_refused_before_start(&mut runner, &args, None).await;
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_a_checkpoint_that_is_not_a_wait() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = create_test_unified_runner().await?;
        runner.load(hitl_settings(true)).await?;
        // `prep` saved its own checkpoint before the run waited.
        wait_for_input(&mut runner, &hitl_start_args("k10")).await?;
        assert_refused_before_start(
            &mut runner,
            &resume_args("k10", HITL_PREP_POSITION, r#""ok""#),
            None,
        )
        .await;
        Ok(())
    })
}

/// A checkpoint saved by a run without these settings, including one saved before
/// checkpoints recorded their owner, is not resumable by the fixed worker.
#[test]
fn fixed_worker_rejects_a_checkpoint_another_run_planted() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let (mut fixed, mut planter) = runners_sharing_checkpoints().await?;
        fixed.load(hitl_settings(true)).await?;
        planter.load(vec![]).await?;

        let mut plant = hitl_start_args("k9");
        plant.workflow_source = Some(RunWorkflowSource::WorkflowData(hitl_workflow_json(true)));
        wait_for_input(&mut planter, &plant).await?;

        assert_refused_before_start(
            &mut fixed,
            &resume_args("k9", HITL_WAIT_POSITION, r#""ok""#),
            None,
        )
        .await;
        // A worker that does not fix the workflow still resumes it.
        let mut resume = resume_args("k9", HITL_WAIT_POSITION, r#""ok""#);
        resume.workflow_source = plant.workflow_source.clone();
        assert_eq!(
            resume_answer(&mut planter, &resume).await?,
            serde_json::json!("ok")
        );
        Ok(())
    })
}

/// The checkpoints of a fixed worker hold its settings context, which callers of
/// a worker that does not fix the workflow must not read by resuming from them.
#[test]
fn a_worker_that_does_not_fix_the_workflow_cannot_resume_a_fixed_workers_wait() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let (mut fixed, mut other) = runners_sharing_checkpoints().await?;
        fixed.load(hitl_settings(true)).await?;
        other.load(vec![]).await?;
        wait_for_input(&mut fixed, &hitl_start_args("k13")).await?;

        let mut resume = resume_args("k13", HITL_WAIT_POSITION, r#""stolen""#);
        resume.workflow_source = Some(RunWorkflowSource::WorkflowData(hitl_workflow_json(true)));
        assert_refused_before_start(&mut other, &resume, None).await;
        // The refusal leaves the wait for its owner.
        assert_eq!(
            resume_answer(
                &mut fixed,
                &resume_args("k13", HITL_WAIT_POSITION, r#""ok""#)
            )
            .await?,
            serde_json::json!("ok")
        );
        Ok(())
    })
}

/// Checkpoint data from the args drives only that run: it neither overwrites the
/// saved checkpoint nor lets the fixed worker resume from it later.
#[test]
fn checkpoint_data_from_args_is_not_saved() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let (mut fixed, mut other) = runners_sharing_checkpoints().await?;
        fixed.load(hitl_settings(true)).await?;
        other.load(vec![]).await?;
        wait_for_input(&mut fixed, &hitl_start_args("k6")).await?;

        let forged = WorkflowRunArgs {
            workflow_source: Some(RunWorkflowSource::WorkflowData(hitl_workflow_json(true))),
            execution_id: Some("k6".to_string()),
            from_checkpoint: Some(Checkpoint {
                data: Some(forged_checkpoint_data()),
                position: HITL_ANSWER_POSITION.to_string(),
                resume_output: None,
            }),
            ..Default::default()
        };
        // A worker that does not fix the workflow still resumes from the data.
        assert_eq!(
            resume_answer(&mut other, &forged).await?,
            serde_json::json!("forged")
        );

        let answer = resume_answer(
            &mut fixed,
            &resume_args("k6", HITL_WAIT_POSITION, r#""real""#),
        )
        .await?;
        assert_eq!(answer, serde_json::json!("real"));
        Ok(())
    })
}

#[test]
fn fixed_worker_rejects_create() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let mut runner = runner_with_settings_workflow(false).await?;
        let args = CreateWorkflowArgs {
            name: "created-through-fixed-worker".to_string(),
            workflow_source: Some(CreateWorkflowSource::WorkflowData(
                create_simple_workflow_json(),
            )),
            worker_options: None,
            workflow_context: None,
        };
        assert_refused_before_start(&mut runner, &args, Some("create")).await;
        Ok(())
    })
}
