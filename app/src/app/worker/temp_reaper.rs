use super::{TempWorkerEntry, WorkerApp};
use anyhow::Result;
use infra::infra::job::rdb::{RdbChanJobRepositoryImpl, RdbJobRepository};
use infra::infra::job::status::JobProcessingStatusRepository;
use jobworkerp_base::temp_worker_reap_config::TempWorkerReapConfig;
use jobworkerp_base::worker_instance_config::WorkerInstanceConfig;
use proto::jobworkerp::data::{JobId, JobProcessingStatus};
use std::sync::Arc;
use std::time::Duration;

/// Removes the temp workers left behind by jobs that never reached the end
/// of their processing, where the result processor removes them
/// (`WorkerApp::delete_temp`): an enqueue that failed after the temp worker
/// was created, a pending job cancelled out of the RDB queue, a lost job
/// finished by the recovery, or a worker process that died mid-run.
///
/// A temp worker is reaped when either holds:
/// 1. Its job is gone (neither queued nor running) and the worker is older
///    than the grace, which covers the moment between its creation and the
///    enqueue of its job.
/// 2. Its job has run past its timeout by the run margin. Only for jobs whose
///    timeout bounds the run: not unlimited ones (timeout 0) and not streaming
///    ones, whose timeout only bounds the gap between chunks. A pending job is
///    never reaped, since the timeout does not bound the time in the queue.
#[derive(Clone, Debug)]
pub(crate) struct TempWorkerReaper {
    worker_app: Arc<dyn WorkerApp>,
    /// The RDB queue of DB_ONLY jobs (None without an RDB).
    rdb_job_repository: Option<RdbChanJobRepositoryImpl>,
    status_repository: Arc<dyn JobProcessingStatusRepository>,
    grace: Duration,
    run_margin: Duration,
}

/// What is known of the job of a temp worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    /// Neither queued nor running.
    Gone,
    /// Queued or running without a status: a DB_ONLY job, which may have no
    /// status (Standalone gives it none) and is known by its RDB record,
    /// kept until the job ends.
    Recorded,
    Status(JobProcessingStatus),
}

impl TempWorkerReaper {
    pub(crate) fn new(
        worker_app: Arc<dyn WorkerApp>,
        rdb_job_repository: Option<RdbChanJobRepositoryImpl>,
        status_repository: Arc<dyn JobProcessingStatusRepository>,
        grace: Duration,
        run_margin: Duration,
    ) -> Self {
        Self {
            worker_app,
            rdb_job_repository,
            status_repository,
            grace,
            run_margin,
        }
    }

    pub(crate) fn from_config(
        worker_app: Arc<dyn WorkerApp>,
        rdb_job_repository: Option<RdbChanJobRepositoryImpl>,
        status_repository: Arc<dyn JobProcessingStatusRepository>,
        reap_config: &TempWorkerReapConfig,
        instance_config: &WorkerInstanceConfig,
    ) -> Self {
        Self::new(
            worker_app,
            rdb_job_repository,
            status_repository,
            reap_config.grace(),
            run_margin(reap_config, instance_config),
        )
    }

    /// Reap the temp workers that may be removed at `now_millis`. A failure
    /// on one is logged and the rest go on.
    pub(crate) async fn reap_once(&self, now_millis: i64) -> Result<()> {
        for entry in self.worker_app.find_all_temp_entries().await? {
            let (Some(worker_id), Some(job_id)) = (entry.record.worker_id(), entry.record.job_id)
            else {
                continue;
            };
            // Judged by time alone first, so that the job of a young temp
            // worker is not looked up.
            if !past_grace(&entry, now_millis, self.grace)
                && !run_deadline_passed(&entry, now_millis, self.run_margin)
            {
                continue;
            }
            let state = match self.job_state(job_id, entry.record.is_db_only()).await {
                Ok(state) => state,
                Err(e) => {
                    tracing::warn!(
                        worker_id = worker_id.value,
                        job_id = job_id.value,
                        "failed to look up the job of a temp worker: {e:?}"
                    );
                    continue;
                }
            };
            // A running job may have started again since the entries were
            // read (a retry): judge its run by the start time read now, after
            // the status, since the start is recorded before the status says
            // RUNNING.
            let entry = if matches!(
                state,
                JobState::Status(JobProcessingStatus::Running | JobProcessingStatus::WaitResult)
            ) {
                match self.worker_app.find_temp_entry(&worker_id).await {
                    Ok(Some(entry)) => entry,
                    Ok(None) => continue,
                    Err(e) => {
                        tracing::warn!(
                            worker_id = worker_id.value,
                            "failed to read a temp worker: {e:?}"
                        );
                        continue;
                    }
                }
            } else {
                entry
            };
            if !is_reapable(&entry, state, now_millis, self.grace, self.run_margin) {
                continue;
            }
            match self.worker_app.delete_temp(&worker_id).await {
                Ok(true) => {
                    tracing::info!(
                        worker_id = worker_id.value,
                        job_id = job_id.value,
                        ?state,
                        "reaped a temp worker left behind by its job"
                    );
                }
                // Removed meanwhile, by its job or by another process.
                Ok(false) => {}
                Err(e) => tracing::warn!(
                    worker_id = worker_id.value,
                    "failed to reap a temp worker: {e:?}"
                ),
            }
        }
        Ok(())
    }

    async fn job_state(&self, job_id: JobId, is_db_only: bool) -> Result<JobState> {
        if let Some(status) = self.status_repository.find_status(&job_id).await? {
            return Ok(JobState::Status(status));
        }
        // The RDB record itself, not a cached copy: the RDB dispatcher works
        // from the record.
        if is_db_only
            && let Some(repository) = &self.rdb_job_repository
            && repository.find(&job_id).await?.is_some()
        {
            return Ok(JobState::Recorded);
        }
        Ok(JobState::Gone)
    }
}

fn is_reapable(
    entry: &TempWorkerEntry,
    state: JobState,
    now_millis: i64,
    grace: Duration,
    run_margin: Duration,
) -> bool {
    match state {
        JobState::Gone => past_grace(entry, now_millis, grace),
        JobState::Status(JobProcessingStatus::Running | JobProcessingStatus::WaitResult) => {
            run_deadline_passed(entry, now_millis, run_margin)
        }
        // A cancelling job may still wait in the queue (cancelled while
        // pending), where its start time is that of an earlier attempt.
        JobState::Recorded
        | JobState::Status(
            JobProcessingStatus::Pending
            | JobProcessingStatus::Cancelling
            | JobProcessingStatus::Unknown,
        ) => false,
    }
}

fn past_grace(entry: &TempWorkerEntry, now_millis: i64, grace: Duration) -> bool {
    now_millis >= entry.record.created_at.saturating_add(millis(grace))
}

/// Whether the run of a job bounded by its timeout is past that timeout by
/// the margin. False for a job not bounded so, or not recorded as started.
fn run_deadline_passed(entry: &TempWorkerEntry, now_millis: i64, run_margin: Duration) -> bool {
    let record = &entry.record;
    let bounded = record.timeout > 0 && !record.streaming;
    bounded
        && entry.started_at.is_some_and(|started_at| {
            let timeout = i64::try_from(record.timeout).unwrap_or(i64::MAX);
            now_millis
                >= started_at
                    .saturating_add(timeout)
                    .saturating_add(millis(run_margin))
        })
}

/// How long past its timeout a run must be before its temp worker is reaped:
/// no shorter than the grace, and long enough for the recovery to handle a
/// lost worker instance's job first, even when one of its ticks fails: the
/// instance timeout, two cleanup intervals and the completion reserve the
/// recovery waits for. The recovery may then retry the job, which needs the
/// temp worker.
fn run_margin(
    reap_config: &TempWorkerReapConfig,
    instance_config: &WorkerInstanceConfig,
) -> Duration {
    reap_config.grace().max(Duration::from_secs(
        instance_config
            .timeout_sec
            .saturating_add(instance_config.cleanup_interval_sec.saturating_mul(2))
            .saturating_add(
                instance_config
                    .rdb_status_recovery
                    .execution_completion_reserve_sec,
            ),
    ))
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::worker::{TempWorkerJob, TempWorkerRecord};
    use crate::module::AppModule;
    use infra_utils::infra::test::TEST_RUNTIME;
    use proto::jobworkerp::data::{JobId, RunnerId, Worker, WorkerData, WorkerId};

    const GRACE: Duration = Duration::from_secs(300);
    const RUN_MARGIN: Duration = Duration::from_secs(600);
    const CREATED_AT: i64 = 1_700_000_000_000;
    const STARTED_AT: i64 = 1_700_000_100_000;
    const TIMEOUT: u64 = 30_000;

    fn entry(timeout: u64, streaming: bool, started_at: Option<i64>) -> TempWorkerEntry {
        TempWorkerEntry {
            record: TempWorkerRecord::new(
                Worker {
                    id: Some(WorkerId { value: 1 }),
                    data: Some(WorkerData::default()),
                },
                TempWorkerJob {
                    job_id: JobId { value: 2 },
                    timeout,
                    streaming,
                },
                CREATED_AT,
            ),
            started_at,
        }
    }

    fn decide(entry: &TempWorkerEntry, state: JobState, now: i64) -> bool {
        is_reapable(entry, state, now, GRACE, RUN_MARGIN)
    }

    #[test]
    fn a_temp_worker_whose_job_is_gone_is_reaped_after_the_grace() {
        let e = entry(TIMEOUT, false, None);
        let grace_end = CREATED_AT + GRACE.as_millis() as i64;
        assert!(!decide(&e, JobState::Gone, grace_end - 1));
        assert!(decide(&e, JobState::Gone, grace_end));
    }

    #[test]
    fn a_run_past_its_timeout_is_reaped_after_the_run_margin() {
        let e = entry(TIMEOUT, false, Some(STARTED_AT));
        let end = STARTED_AT + TIMEOUT as i64 + RUN_MARGIN.as_millis() as i64;
        for status in [
            JobProcessingStatus::Running,
            JobProcessingStatus::WaitResult,
        ] {
            let state = JobState::Status(status);
            assert!(!decide(&e, state, end - 1), "{status:?}");
            assert!(decide(&e, state, end), "{status:?}");
        }
    }

    #[test]
    fn runs_without_a_bounding_timeout_are_not_reaped() {
        let long_after = STARTED_AT + 365 * 24 * 3_600_000;
        let running = JobState::Status(JobProcessingStatus::Running);
        // Unlimited.
        assert!(!decide(
            &entry(0, false, Some(STARTED_AT)),
            running,
            long_after
        ));
        // Streaming: the timeout only bounds the gap between chunks.
        assert!(!decide(
            &entry(TIMEOUT, true, Some(STARTED_AT)),
            running,
            long_after
        ));
        // Never recorded as started.
        assert!(!decide(&entry(TIMEOUT, false, None), running, long_after));
    }

    #[test]
    fn queued_cancelling_and_unknown_jobs_are_never_reaped() {
        let long_after = STARTED_AT + 365 * 24 * 3_600_000;
        let e = entry(TIMEOUT, false, Some(STARTED_AT));
        for state in [
            JobState::Status(JobProcessingStatus::Pending),
            JobState::Status(JobProcessingStatus::Unknown),
            // Possibly cancelled while still queued after an earlier attempt.
            JobState::Status(JobProcessingStatus::Cancelling),
            // A DB_ONLY job without a status, still in the RDB queue.
            JobState::Recorded,
        ] {
            assert!(!decide(&e, state, long_after), "{state:?}");
        }
    }

    #[test]
    fn a_huge_timeout_does_not_overflow() {
        let e = entry(u64::MAX, false, Some(STARTED_AT));
        assert!(!decide(
            &e,
            JobState::Status(JobProcessingStatus::Running),
            i64::MAX - 1
        ));
    }

    #[test]
    fn the_run_margin_lets_the_recovery_go_first() {
        let instance = |timeout_sec, cleanup_interval_sec| WorkerInstanceConfig {
            timeout_sec,
            cleanup_interval_sec,
            ..Default::default()
        };
        // Instance timeout + 2 cleanup intervals + the completion reserve (5s).
        let reap = TempWorkerReapConfig { interval_sec: 600 };
        assert_eq!(
            run_margin(&reap, &instance(90, 300)),
            Duration::from_secs(695)
        );
        assert_eq!(
            run_margin(&reap, &instance(600, 300)),
            Duration::from_secs(1_205)
        );
        // Never below the grace.
        let short = TempWorkerReapConfig { interval_sec: 10 };
        assert_eq!(
            run_margin(&short, &instance(10, 10)),
            Duration::from_secs(300)
        );
    }

    /// The temp workers of one app as the reaper sees them, by case.
    async fn assert_reaps_what_its_jobs_allow(app: &AppModule) -> Result<()> {
        let reaper = reaper_of(app, app.job_processing_status_repository());
        let status = app.job_processing_status_repository();
        let mut next_job = 9_300_000;
        let mut create = |timeout: u64, streaming: bool| {
            next_job += 1;
            let job_id = JobId { value: next_job };
            let app = app.worker_app.clone();
            async move {
                let worker = app
                    .create_temp(
                        WorkerData {
                            name: "reaped".to_string(),
                            runner_id: Some(RunnerId { value: 1 }),
                            ..Default::default()
                        },
                        TempWorkerJob {
                            job_id,
                            timeout,
                            streaming,
                        },
                    )
                    .await?;
                anyhow::Ok((worker.id.unwrap(), job_id))
            }
        };
        // Its job was never enqueued (an enqueue failed after its creation).
        let (orphan, _) = create(TIMEOUT, false).await?;
        // Its job waits in the queue.
        let (queued, queued_job) = create(TIMEOUT, false).await?;
        status
            .upsert_status(&queued_job, &JobProcessingStatus::Pending)
            .await?;
        // Its job runs, or its worker process died while running it.
        let (running, running_job) = create(TIMEOUT, false).await?;
        status
            .upsert_status(&running_job, &JobProcessingStatus::Running)
            .await?;
        // The same, for a streaming job.
        let (streaming, streaming_job) = create(TIMEOUT, true).await?;
        status
            .upsert_status(&streaming_job, &JobProcessingStatus::Running)
            .await?;

        let started_at = command_utils::util::datetime::now_millis();
        for id in [&running, &streaming] {
            assert!(app.worker_app.mark_temp_started(id, started_at).await?);
        }
        let exists =
            |id: WorkerId| async move { anyhow::Ok(app.worker_app.find(&id).await?.is_some()) };

        // Within the grace and the timeout: nothing goes.
        reaper.reap_once(started_at).await?;
        assert!(
            exists(orphan).await?
                && exists(queued).await?
                && exists(running).await?
                && exists(streaming).await?
        );

        // Past the grace: the worker whose job has no status goes.
        let after_grace = started_at + GRACE.as_millis() as i64;
        reaper.reap_once(after_grace).await?;
        assert!(!exists(orphan).await?);
        assert!(exists(queued).await? && exists(running).await? && exists(streaming).await?);

        // Past the timeout and the margin: the bounded run goes.
        let after_run = started_at + TIMEOUT as i64 + RUN_MARGIN.as_millis() as i64;
        reaper.reap_once(after_run).await?;
        assert!(!exists(running).await?);
        assert!(exists(queued).await? && exists(streaming).await?);
        assert!(
            !app.worker_app
                .find_all_worker_list()
                .await?
                .iter()
                .any(|w| w.id == Some(orphan) || w.id == Some(running)),
            "reaped temp workers are not listed"
        );

        for (id, job) in [(queued, queued_job), (streaming, streaming_job)] {
            app.worker_app.delete_temp(&id).await?;
            status.delete_status(&job).await?;
        }
        status.delete_status(&running_job).await?;
        Ok(())
    }

    fn reaper_of(
        app: &AppModule,
        status_repository: Arc<dyn JobProcessingStatusRepository>,
    ) -> TempWorkerReaper {
        TempWorkerReaper::new(
            app.worker_app.clone(),
            app.repositories
                .rdb_module
                .as_ref()
                .map(|rdb| rdb.job_repository.clone()),
            status_repository,
            GRACE,
            RUN_MARGIN,
        )
    }

    /// A DB_ONLY job is known by its RDB record while it waits (Standalone
    /// gives it no status), and a pending job cancelled out of the RDB queue
    /// never reaches the result processor, which would have removed its temp
    /// worker.
    async fn assert_db_only_jobs_keep_their_temp_workers_while_queued(
        app: &AppModule,
    ) -> Result<()> {
        use prost::Message;
        use proto::jobworkerp::data::{Priority, QueueType, ResponseType, StreamingType};
        let (job_id, _, _) = app
            .job_app
            .enqueue_job_with_temp_worker(
                Arc::new(std::collections::HashMap::new()),
                WorkerData {
                    name: "db_only".to_string(),
                    runner_id: Some(RunnerId { value: 1 }),
                    queue_type: QueueType::DbOnly as i32,
                    response_type: ResponseType::NoResult as i32,
                    ..Default::default()
                },
                jobworkerp_runner::jobworkerp::runner::CommandArgs {
                    command: "true".to_string(),
                    ..Default::default()
                }
                .encode_to_vec(),
                None,
                0,
                Priority::Medium as i32,
                TIMEOUT,
                None,
                StreamingType::None,
                None,
                None,
            )
            .await?;
        let worker_id = crate::app::worker::find_temp_entry_by_job(app.worker_app.as_ref(), job_id)
            .await?
            .and_then(|e| e.record.worker_id())
            .expect("recorded");
        let reaper = reaper_of(app, app.job_processing_status_repository());
        let after_grace = command_utils::util::datetime::now_millis() + GRACE.as_millis() as i64;

        // Waiting in the RDB queue past the grace: kept.
        reaper.reap_once(after_grace).await?;
        assert!(app.worker_app.find(&worker_id).await?.is_some());

        // Cancelled while pending: left behind, then reaped.
        assert!(app.job_app.delete_job(&job_id).await?);
        assert_eq!(app.job_app.find_job(&job_id).await?, None);
        assert!(
            app.worker_app.find(&worker_id).await?.is_some(),
            "left behind"
        );
        reaper.reap_once(after_grace).await?;
        assert!(app.worker_app.find(&worker_id).await?.is_none());
        Ok(())
    }

    #[test]
    fn standalone_db_only_jobs_keep_their_temp_workers_while_queued() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_rdb_chan_test_app(false, false).await?;
            assert_db_only_jobs_keep_their_temp_workers_while_queued(&app).await
        })
    }

    #[test]
    fn scalable_db_only_jobs_keep_their_temp_workers_while_queued() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            assert_db_only_jobs_keep_their_temp_workers_while_queued(&app).await
        })
    }

    /// Fails to read the status of one job; delegates the rest.
    #[derive(Debug)]
    struct FailingFor(JobId, Arc<dyn JobProcessingStatusRepository>);

    #[async_trait::async_trait]
    impl JobProcessingStatusRepository for FailingFor {
        async fn upsert_status(&self, id: &JobId, status: &JobProcessingStatus) -> Result<bool> {
            self.1.upsert_status(id, status).await
        }
        async fn delete_status(&self, id: &JobId) -> Result<bool> {
            self.1.delete_status(id).await
        }
        async fn find_status_all(&self) -> Result<Vec<(JobId, JobProcessingStatus)>> {
            self.1.find_status_all().await
        }
        async fn find_status(&self, id: &JobId) -> Result<Option<JobProcessingStatus>> {
            anyhow::ensure!(*id != self.0, "status unavailable");
            self.1.find_status(id).await
        }
        async fn find_status_record(
            &self,
            id: &JobId,
        ) -> Result<Option<infra::infra::job::status::JobProcessingStatusRecord>> {
            self.1.find_status_record(id).await
        }
        async fn compare_and_set_status(
            &self,
            id: &JobId,
            expected: Option<infra::infra::job::status::JobProcessingStatusRecord>,
            next: Option<infra::infra::job::status::JobProcessingStatusRecord>,
        ) -> Result<infra::infra::job::status::StatusTransitionResult> {
            self.1.compare_and_set_status(id, expected, next).await
        }
    }

    // A temp worker whose job cannot be looked up is kept, and the others are
    // still reaped.
    #[test]
    fn a_failed_job_lookup_keeps_that_temp_worker_only() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_rdb_chan_test_app(false, false).await?;
            let mut ids = vec![];
            for job in [9_310_001, 9_310_002] {
                let worker = app
                    .worker_app
                    .create_temp(
                        WorkerData {
                            name: "lookup".to_string(),
                            runner_id: Some(RunnerId { value: 1 }),
                            ..Default::default()
                        },
                        TempWorkerJob {
                            job_id: JobId { value: job },
                            timeout: TIMEOUT,
                            streaming: false,
                        },
                    )
                    .await?;
                ids.push(worker.id.unwrap());
            }
            let reaper = reaper_of(
                &app,
                Arc::new(FailingFor(
                    JobId { value: 9_310_001 },
                    app.job_processing_status_repository(),
                )),
            );
            let after_grace =
                command_utils::util::datetime::now_millis() + GRACE.as_millis() as i64;
            reaper.reap_once(after_grace).await?;
            assert!(app.worker_app.find(&ids[0]).await?.is_some());
            assert!(app.worker_app.find(&ids[1]).await?.is_none());
            app.worker_app.delete_temp(&ids[0]).await?;
            Ok(())
        })
    }

    #[test]
    fn standalone_reaps_what_its_jobs_allow() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_rdb_chan_test_app(false, false).await?;
            assert_reaps_what_its_jobs_allow(&app).await
        })
    }

    #[test]
    fn scalable_reaps_what_its_jobs_allow() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = crate::module::test::create_hybrid_test_app().await?;
            assert_reaps_what_its_jobs_allow(&app).await
        })
    }
}
