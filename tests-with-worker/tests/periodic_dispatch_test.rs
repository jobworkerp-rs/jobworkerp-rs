//! A periodic job of a newly created worker must be dispatched on schedule in
//! Scalable mode, while temporary workers sit in Redis.
//! Requires Redis (uses create_hybrid_test_app / Scalable mode).
//! Must run with --test-threads=1.

use anyhow::Result;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::jobworkerp::runner::CommandArgs;
use prost::Message;
use proto::jobworkerp::data::{ResponseType, ResultStatus, StreamingType, WorkerData};
use std::{collections::HashMap, sync::Arc};
use tests_with_worker::{command_runner_id, start_test_worker};
use tokio::time::{Duration, Instant, sleep};

async fn run() -> Result<()> {
    let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
    let worker_handle = start_test_worker(app.clone()).await?;
    let result = async {
        let runner_id = command_runner_id(&app).await?;
        // Created through the API path (RDB), never listed with FindList.
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: "periodic_dispatch_test".to_string(),
                runner_id: Some(runner_id),
                // Longer than JOB_QUEUE_FETCH_INTERVAL, short enough to wait for.
                periodic_interval: 3_000,
                response_type: ResponseType::NoResult as i32,
                store_success: true,
                store_failure: true,
                ..Default::default()
            })
            .await?;
        // A temporary worker in Redis is what hid the worker from the RDB dispatcher.
        app.worker_app
            .create_temp(
                WorkerData {
                    name: "periodic_dispatch_temp".to_string(),
                    runner_id: Some(runner_id),
                    ..Default::default()
                },
                app::app::worker::test_temp_job(),
            )
            .await?
            .id
            .unwrap();

        let args = CommandArgs {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "echo dispatched".into()],
            ..Default::default()
        };
        let (job_id, _, _) = app
            .job_app
            .enqueue_job(
                Arc::new(HashMap::new()),
                Some(&worker_id),
                None,
                args.encode_to_vec(),
                None,
                0,
                0,
                30_000,
                None,
                StreamingType::None,
                None,
                None,
            )
            .await?;

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let results = app
                .job_result_app
                .find_job_result_list_by_job_id(&job_id)
                .await?;
            if results.iter().any(|r| {
                r.data
                    .as_ref()
                    .is_some_and(|d| d.status() == ResultStatus::Success)
            }) {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the periodic job was not dispatched in time: {results:?}"
            );
            sleep(Duration::from_millis(200)).await;
        }
    }
    .await;
    worker_handle.shutdown().await;
    result
}

#[test]
fn periodic_job_of_a_new_worker_is_dispatched_on_schedule() -> Result<()> {
    TEST_RUNTIME.block_on(run())
}
