//! A job written to the RDB before it reaches its queue must not stay there
//! when the enqueue fails: the caller is told it failed, so it must not run
//! later (from the RDB queue or by a restore of backed-up jobs), and what is
//! left must be removable.

#[cfg(test)]
mod tests {
    use crate::app::job::JobEnqueueOutcomeUnknown;
    use crate::module::AppModule;
    use crate::module::test::{
        create_hybrid_test_app, create_hybrid_test_app_with_redis_proxy_and_channel,
        create_rdb_chan_test_app,
    };
    use anyhow::Result;
    use command_utils::util::datetime;
    use infra::infra::IdGeneratorWrapper;
    use infra::infra::job::rdb::RdbJobRepository;
    use infra::infra::job::rows::{JobqueueAndCodec, UseJobqueueAndCodec};
    use infra::infra::test_redis_proxy::RedisResponseDropProxy;
    use infra_utils::infra::test::{REDIS_CONFIG, TEST_RUNTIME, setup_test_redis_client};
    use proto::jobworkerp::data::{
        Job, JobData, JobId, Priority, QueueType, ResponseType, StreamingType, WorkerData, WorkerId,
    };
    use redis::AsyncCommands;
    use std::collections::HashMap;
    use std::sync::Arc;

    struct Fixture {
        app: AppModule,
        proxy: RedisResponseDropProxy,
        worker_id: WorkerId,
        queue_key: String,
    }

    async fn fixture(name: &str, queue_type: QueueType, periodic_interval: u32) -> Result<Fixture> {
        let channel = format!("test-{:016x}", rand::random::<u64>());
        let proxy = RedisResponseDropProxy::start(&REDIS_CONFIG.url).await?;
        let app =
            create_hybrid_test_app_with_redis_proxy_and_channel(&channel, proxy.url(), &channel)
                .await?;
        let runner = app
            .runner_app
            .find_runner_by_name("COMMAND")
            .await?
            .expect("COMMAND runner");
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: format!("{name}-{}", rand::random::<u32>()),
                runner_id: runner.id,
                channel: Some(channel.clone()),
                response_type: ResponseType::NoResult as i32,
                queue_type: queue_type as i32,
                periodic_interval,
                ..Default::default()
            })
            .await?;
        let queue_key = JobqueueAndCodec::queue_channel_name(
            channel.as_str(),
            Some(&(Priority::Medium as i32)),
        );
        Ok(Fixture {
            app,
            proxy,
            worker_id,
            queue_key,
        })
    }

    fn new_job_id() -> Result<JobId> {
        Ok(JobId {
            value: IdGeneratorWrapper::new().generate_id()?,
        })
    }

    async fn enqueue(
        app: &AppModule,
        worker_id: &WorkerId,
        job_id: JobId,
        run_after_time: i64,
    ) -> Result<()> {
        app.job_app
            .enqueue_job(
                Arc::new(HashMap::new()),
                Some(worker_id),
                None,
                Vec::new(),
                None,
                run_after_time,
                Priority::Medium as i32,
                10_000,
                Some(job_id),
                StreamingType::None,
                None,
                None,
            )
            .await
            .map(|_| ())
    }

    async fn record_exists(app: &AppModule, job_id: &JobId) -> Result<bool> {
        Ok(app
            .repositories
            .rdb_module
            .as_ref()
            .expect("RDB module")
            .job_repository
            .find(job_id)
            .await?
            .is_some())
    }

    async fn cleanup(fixture: Fixture) -> Result<()> {
        setup_test_redis_client()?
            .get_multiplexed_async_connection()
            .await?
            .del::<_, ()>(&fixture.queue_key)
            .await?;
        fixture.app.worker_app.delete(&fixture.worker_id).await?;
        Ok(())
    }

    /// The enqueue failed for sure: an error that is not "outcome unknown",
    /// no record and no status left behind.
    async fn assert_failed_without_a_trace(
        fixture: &Fixture,
        job_id: JobId,
        result: Result<()>,
    ) -> Result<()> {
        let error = result.expect_err("the enqueue must fail");
        assert!(
            error.downcast_ref::<JobEnqueueOutcomeUnknown>().is_none(),
            "{error:?}"
        );
        assert!(
            !record_exists(&fixture.app, &job_id).await?,
            "record left behind"
        );
        assert_eq!(fixture.app.job_app.find_job_status(&job_id).await?, None);
        Ok(())
    }

    #[test]
    fn a_backed_up_job_rejected_by_its_queue_leaves_no_record() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let fixture = fixture("backup-queue-rejected", QueueType::WithBackup, 0).await?;
            // An error reply: Redis refused the queue write, the job is not queued.
            setup_test_redis_client()?
                .get_multiplexed_async_connection()
                .await?
                .set::<_, _, ()>(&fixture.queue_key, "not a job queue")
                .await?;
            let job_id = new_job_id()?;
            let result = enqueue(&fixture.app, &fixture.worker_id, job_id, 0).await;
            assert_failed_without_a_trace(&fixture, job_id, result).await?;
            cleanup(fixture).await
        })
    }

    #[test]
    fn a_backed_up_job_whose_status_cannot_be_written_leaves_no_record() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let fixture = fixture("backup-status-failure", QueueType::WithBackup, 0).await?;
            fixture
                .proxy
                .reject_next_command_on_key_prefix("JOB_STATUS");
            let job_id = new_job_id()?;
            let result = enqueue(&fixture.app, &fixture.worker_id, job_id, 0).await;
            assert_failed_without_a_trace(&fixture, job_id, result).await?;
            cleanup(fixture).await
        })
    }

    #[test]
    fn a_scheduled_job_whose_status_cannot_be_written_leaves_no_record() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let fixture = fixture("scheduled-status-failure", QueueType::Normal, 0).await?;
            fixture
                .proxy
                .reject_next_command_on_key_prefix("JOB_STATUS");
            let job_id = new_job_id()?;
            let result = enqueue(
                &fixture.app,
                &fixture.worker_id,
                job_id,
                datetime::now_millis() + 60_000,
            )
            .await;
            assert_failed_without_a_trace(&fixture, job_id, result).await?;
            cleanup(fixture).await
        })
    }

    #[test]
    fn a_db_only_job_whose_status_cannot_be_written_leaves_no_record() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let fixture = fixture("db-only-status-failure", QueueType::DbOnly, 0).await?;
            fixture
                .proxy
                .reject_next_command_on_key_prefix("JOB_STATUS");
            let job_id = new_job_id()?;
            let result = enqueue(&fixture.app, &fixture.worker_id, job_id, 0).await;
            assert_failed_without_a_trace(&fixture, job_id, result).await?;
            cleanup(fixture).await
        })
    }

    // The next run of a periodic job is enqueued the same way when a run
    // ends: dropping its record would stop a repetition already under way.
    // The RDB dispatcher runs a recorded job even without a status, so the
    // enqueue has succeeded.
    #[test]
    fn a_periodic_job_whose_status_cannot_be_written_is_kept_and_removable() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let fixture = fixture("periodic-status-failure", QueueType::Normal, 60_000).await?;
            fixture
                .proxy
                .reject_next_command_on_key_prefix("JOB_STATUS");
            let job_id = new_job_id()?;
            enqueue(&fixture.app, &fixture.worker_id, job_id, 0)
                .await
                .expect("the job is in the RDB queue and will run");
            assert!(record_exists(&fixture.app, &job_id).await?);

            assert!(fixture.app.job_app.delete_job(&job_id).await?);
            assert!(!record_exists(&fixture.app, &job_id).await?);
            cleanup(fixture).await
        })
    }

    /// A backed-up job left with a record but no status (its enqueue outcome
    /// is unknown) can be deleted, so that a restore cannot bring it back.
    async fn assert_backed_up_record_without_status_is_removable(app: &AppModule) -> Result<()> {
        let worker_id = app
            .worker_app
            .create(&WorkerData {
                name: format!("backup-without-status-{}", rand::random::<u32>()),
                runner_id: Some(proto::jobworkerp::data::RunnerId { value: 1 }),
                response_type: ResponseType::NoResult as i32,
                queue_type: QueueType::WithBackup as i32,
                ..Default::default()
            })
            .await?;
        let job_id = new_job_id()?;
        let repository = &app
            .repositories
            .rdb_module
            .as_ref()
            .expect("RDB")
            .job_repository;
        assert!(
            repository
                .create(&Job {
                    id: Some(job_id),
                    data: Some(JobData {
                        worker_id: Some(worker_id),
                        enqueue_time: datetime::now_millis(),
                        timeout: 10_000,
                        ..Default::default()
                    }),
                    metadata: HashMap::new(),
                })
                .await?
        );
        assert_eq!(app.job_app.find_job_status(&job_id).await?, None);

        assert!(app.job_app.delete_job(&job_id).await?);
        assert!(!record_exists(app, &job_id).await?);
        app.worker_app.delete(&worker_id).await?;
        Ok(())
    }

    #[test]
    fn scalable_backed_up_record_without_status_is_removable() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_hybrid_test_app().await?;
            assert_backed_up_record_without_status_is_removable(&app).await
        })
    }

    #[test]
    fn standalone_backed_up_record_without_status_is_removable() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_rdb_chan_test_app(false, false).await?;
            assert_backed_up_record_without_status_is_removable(&app).await
        })
    }
}
