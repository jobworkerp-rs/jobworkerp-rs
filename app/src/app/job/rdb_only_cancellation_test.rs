//! A pending job cancelled out of the RDB queue ends there, without being
//! delivered: it must be gone everywhere, its cached copy included.

#[cfg(test)]
mod rdb_only_cancellation_tests {
    use crate::module::AppModule;
    use crate::module::test::{create_hybrid_test_app, create_rdb_chan_test_app};
    use anyhow::Result;
    use command_utils::util::datetime;
    use infra_utils::infra::test::TEST_RUNTIME;
    use jobworkerp_base::codec::UseProstCodec;
    use proto::jobworkerp::data::{
        JobProcessingStatus, QueueType, ResponseType, RunnerId, StreamingType, WorkerData,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    async fn assert_cancelled_job_is_gone(
        app: &AppModule,
        name: &str,
        queue_type: QueueType,
        run_after_time: i64,
        status_while_queued: Option<JobProcessingStatus>,
    ) -> Result<()> {
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: name.to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                queue_type: queue_type as i32,
                response_type: ResponseType::NoResult as i32,
                ..Default::default()
            })
            .await?;
        let args =
            jobworkerp_base::codec::ProstMessageCodec::serialize_message(&proto::TestArgs {
                args: vec!["/".to_string()],
            })?;
        let (job_id, _, _) = app
            .job_app
            .enqueue_job(
                Arc::new(HashMap::new()),
                Some(&worker_id),
                None,
                args,
                None,
                run_after_time,
                0,
                0,
                None,
                StreamingType::None,
                None,
                None,
            )
            .await?;
        assert_eq!(
            app.job_app.find_job_status(&job_id).await?,
            status_while_queued
        );
        // Read once, which caches it.
        assert!(app.job_app.find_job(&job_id).await?.is_some());

        assert!(app.job_app.delete_job(&job_id).await?);

        assert_eq!(app.job_app.find_job(&job_id).await?, None);
        assert_eq!(app.job_app.find_job_status(&job_id).await?, None);
        app.worker_app.delete(&worker_id).await?;
        Ok(())
    }

    #[test]
    fn scalable_cancelled_pending_db_only_job_is_gone() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_hybrid_test_app().await?;
            assert_cancelled_job_is_gone(
                &app,
                "cancelled_db_only_scalable",
                QueueType::DbOnly,
                0,
                Some(JobProcessingStatus::Pending),
            )
            .await
        })
    }

    #[test]
    fn standalone_cancelled_pending_scheduled_job_is_gone() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_rdb_chan_test_app(false, false).await?;
            assert_cancelled_job_is_gone(
                &app,
                "cancelled_scheduled_standalone",
                QueueType::Normal,
                datetime::now_millis() + 60_000,
                Some(JobProcessingStatus::Pending),
            )
            .await
        })
    }

    // Standalone gives a DB_ONLY job no status, so it is cancelled as a job
    // whose status was never published.
    #[test]
    fn standalone_cancelled_db_only_job_without_a_status_is_gone() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_rdb_chan_test_app(false, false).await?;
            assert_cancelled_job_is_gone(
                &app,
                "cancelled_db_only_standalone",
                QueueType::DbOnly,
                0,
                None,
            )
            .await
        })
    }
}
