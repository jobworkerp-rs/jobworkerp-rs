use anyhow::Result;
use app::app::function::FunctionApp;
use app::app::function::stream_result::ResultStreamMode;
use futures::StreamExt;
use infra::infra::worker::rdb::RdbWorkerRepository;
use infra_utils::infra::rdb::UseRdbPool;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::{RunnerId, RunnerType, WorkerData};
use std::collections::HashMap;
use std::sync::Arc;

/// A worker whose runner cannot be resolved must not be called with its arguments
/// left unwrapped: every worker-call path fails before enqueueing.
#[test]
fn test_worker_call_fails_when_the_runner_cannot_be_resolved() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = app::module::test::create_hybrid_test_app().await?;
        let rdb = app
            .repositories
            .rdb_module
            .as_ref()
            .expect("the hybrid test app has an RDB");
        let name = "worker-call-missing-runner";
        // Inserted through the repository: the worker app refuses unknown runners.
        let worker_id = rdb
            .worker_repository
            .create(
                rdb.worker_repository.db_pool(),
                &WorkerData {
                    name: name.to_string(),
                    runner_id: Some(RunnerId { value: 987_654_321 }),
                    ..Default::default()
                },
            )
            .await?;

        let meta = Arc::new(HashMap::new());
        let args = serde_json::json!({ "key": "value" });

        let front: Vec<_> = app
            .function_app
            .handle_worker_call_for_front(
                meta.clone(),
                name,
                args.clone(),
                None,
                10,
                false,
                ResultStreamMode::Collected,
            )
            .collect()
            .await;
        let llm_enqueue = app
            .function_app
            .enqueue_function_for_llm(meta.clone(), name, args.as_object().cloned(), 10)
            .await;
        let llm_call = app
            .function_app
            .call_function_for_llm(meta, name, args.as_object().cloned(), 10)
            .await;

        app.worker_app.delete(&worker_id).await?;

        assert!(
            matches!(front.as_slice(), [Err(_)]),
            "front path must fail: {front:?}"
        );
        assert!(llm_enqueue.is_err(), "LLM enqueue path must fail");
        assert!(llm_call.is_err(), "LLM call path must fail");
        Ok(())
    })
}

/// A method that needs client stream input cannot return a collected result, so
/// the collected worker call is refused before enqueueing.
#[test]
fn test_collected_worker_call_refuses_a_client_stream_method() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = app::module::test::create_hybrid_test_app().await?;
        let name = "worker-call-client-stream";
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: name.to_string(),
                runner_id: Some(RunnerId {
                    value: RunnerType::Command as i64,
                }),
                ..Default::default()
            })
            .await?;

        let front: Vec<_> = app
            .function_app
            .handle_worker_call_for_front(
                Arc::new(HashMap::new()),
                &format!("{name}___run_with_client"),
                serde_json::json!({ "command": "echo" }),
                None,
                10,
                false,
                ResultStreamMode::Collected,
            )
            .collect()
            .await;

        app.worker_app.delete(&worker_id).await?;

        match front.as_slice() {
            [Err(error)] => assert!(
                matches!(
                    error.downcast_ref::<JobWorkerError>(),
                    Some(JobWorkerError::InvalidParameter(message))
                        if message.contains("requires client stream input")
                ),
                "{error:#}"
            ),
            other => panic!("the collected call must fail once: {other:?}"),
        }
        Ok(())
    })
}
