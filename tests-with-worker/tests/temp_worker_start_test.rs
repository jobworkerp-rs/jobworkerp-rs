//! When the job of a temp worker starts running, its start time is recorded
//! with the temp worker, for every dispatcher: the Redis and RDB dispatchers
//! (Scalable) and the channel dispatcher (Standalone).
//! Requires Redis. Must run with --test-threads=1.

use anyhow::{Context, Result};
use app::app::worker::TempWorkerEntry;
use app::module::AppModule;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::jobworkerp::runner::CommandArgs;
use prost::Message;
use proto::jobworkerp::data::{
    JobId, Priority, QueueType, ResponseType, StreamingType, WorkerData,
};
use std::{collections::HashMap, path::PathBuf, sync::Arc};
use tests_with_worker::{command_runner_id, start_test_worker};
use tokio::time::{Duration, Instant, sleep};

async fn entry_of(app: &AppModule, job_id: JobId) -> Result<Option<TempWorkerEntry>> {
    app::app::worker::find_temp_entry_by_job(app.worker_app.as_ref(), job_id).await
}

/// A file whose creation ends the job, so that the job runs exactly as long
/// as the test needs it to.
fn release_flag_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "temp_worker_start_test_{}_{nanos}",
        std::process::id()
    ))
}

/// Runs until the release flag exists, for 10 seconds at most so that a
/// failed test does not leave the job running.
fn job_waiting_for(flag: &std::path::Path) -> CommandArgs {
    CommandArgs {
        command: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            r#"i=0; while [ ! -e "$1" ] && [ "$i" -lt 200 ]; do sleep 0.05; i=$((i+1)); done"#
                .into(),
            "sh".into(),
            flag.display().to_string(),
        ],
        ..Default::default()
    }
}

async fn assert_start_is_recorded(app: Arc<AppModule>, queue_type: QueueType) -> Result<()> {
    let flag = release_flag_path();
    let mut worker_handle = None;
    let result = async {
        let enqueued_at = command_utils::util::datetime::now_millis();
        let args = job_waiting_for(&flag);
        let (job_id, _, _) = app
            .job_app
            .enqueue_job_with_temp_worker(
                Arc::new(HashMap::new()),
                WorkerData {
                    name: "temp_worker_start_test".to_string(),
                    runner_id: Some(command_runner_id(&app).await?),
                    queue_type: queue_type as i32,
                    response_type: ResponseType::NoResult as i32,
                    ..Default::default()
                },
                args.encode_to_vec(),
                None,
                0,
                Priority::Medium as i32,
                30_000,
                None,
                StreamingType::None,
                None,
                None,
            )
            .await?;
        assert_eq!(
            entry_of(&app, job_id)
                .await?
                .context("recorded")?
                .started_at,
            None,
            "not started yet when enqueued"
        );
        // Started only now, so that the job cannot run before the check above.
        worker_handle = Some(start_test_worker(app.clone()).await?);

        let deadline = Instant::now() + Duration::from_secs(10);
        let started_at = loop {
            let entry = entry_of(&app, job_id).await?;
            if let Some(started_at) = entry.as_ref().and_then(|e| e.started_at) {
                break started_at;
            }
            anyhow::ensure!(
                entry.is_some() && Instant::now() < deadline,
                "the start was not recorded while the job ran: {entry:?}"
            );
            sleep(Duration::from_millis(100)).await;
        };
        assert!(started_at >= enqueued_at, "{started_at} < {enqueued_at}");
        std::fs::write(&flag, b"")?;

        // The temp worker is still removed after its job.
        let deadline = Instant::now() + Duration::from_secs(15);
        while entry_of(&app, job_id).await?.is_some() {
            anyhow::ensure!(Instant::now() < deadline, "the temp worker was not removed");
            sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }
    .await;
    // Releases the job on the failure paths too, before the shutdown waits for it.
    let _ = std::fs::write(&flag, b"");
    if let Some(worker_handle) = worker_handle {
        worker_handle.shutdown().await;
    }
    let _ = std::fs::remove_file(&flag);
    result
}

#[test]
fn start_is_recorded_by_the_redis_dispatcher() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        assert_start_is_recorded(app, QueueType::Normal).await
    })
}

#[test]
fn start_is_recorded_by_the_rdb_dispatcher() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_hybrid_test_app().await?);
        assert_start_is_recorded(app, QueueType::DbOnly).await
    })
}

#[test]
fn start_is_recorded_by_the_channel_dispatcher() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = Arc::new(app::module::test::create_rdb_chan_test_app(false, false).await?);
        assert_start_is_recorded(app, QueueType::Normal).await
    })
}
