use super::super::JobBuilder;
use super::super::worker::{TempWorkerJob, UseWorkerApp, WorkerApp};
use super::{
    JobApp, JobCacheKeys, JobCancellationLifecycle, PendingCancellationDisposition,
    PendingStatusPublication, abandon_unqueued_job, publish_rdb_job_pending,
    remove_pending_rdb_job, remove_unpublished_rdb_job, resolve_and_validate_job_params,
    resolve_job_params, subscribe_stream_if_requested,
};
use crate::app::job_result::stream_for_successful_result;
use crate::app::{UseWorkerConfig, WorkerConfig};
use crate::module::AppConfigModule;
use anyhow::Result;
use async_trait::async_trait;
use command_utils::util::datetime;
use futures::stream::BoxStream;
use infra::infra::job::queue::JobQueueCancellationRepository;
use infra::infra::job::queue::chan::{
    ChanJobQueueRepository, ChanJobQueueRepositoryImpl, UseChanJobQueueRepository,
};
use infra::infra::job::rdb::{RdbJobRepository, UseRdbChanJobRepository};
use infra::infra::job::rows::UseJobqueueAndCodec;
use infra::infra::job::status::rdb::RdbJobProcessingStatusIndexRepository;
use infra::infra::job::status::{JobProcessingStatusRepository, UseJobProcessingStatusRepository};
use infra::infra::job_result::pubsub::chan::{
    ChanJobResultPubSubRepositoryImpl, UseChanJobResultPubSubRepository,
};
use infra::infra::job_result::pubsub::{JobResultPublisher, JobResultSubscriber};
use infra::infra::module::rdb::{RdbChanRepositoryModule, UseRdbChanRepositoryModule};
use infra::infra::{IdGeneratorWrapper, JobQueueConfig, UseIdGenerator, UseJobQueueConfig};
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::stretto::{self as memory, MemoryCacheConfig, UseMemoryCache};
use memory_utils::lock::RwLockWithKey;
use proto::jobworkerp::data::{
    Job, JobData, JobExecutionOverrides, JobId, JobProcessingStatus, JobResult, JobResultData,
    JobResultId, QueueType, ResponseType, ResultOutputItem, StreamingType, Worker, WorkerData,
    WorkerId,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use stretto::TokioCache;
use tokio_util::task::AbortOnDropHandle;

#[derive(Clone)]
pub struct RdbChanJobAppImpl {
    app_config_module: Arc<AppConfigModule>,
    id_generator: Arc<IdGeneratorWrapper>,
    repositories: Arc<RdbChanRepositoryModule>,
    worker_app: Arc<dyn WorkerApp + 'static>,
    // Previous: memory_cache: MokaCacheImpl<Arc<String>, Job>,
    // UseMemoryCache implementation (Stretto-based)
    memory_cache: TokioCache<Arc<String>, Job>,
    key_lock: Arc<RwLockWithKey<Arc<String>>>,
    job_cache_ttl: Duration,
    job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository>,
    // RDBインデックス専用Repository（独立、Option型でデフォルト無効）
    job_status_index_repository: Option<Arc<RdbJobProcessingStatusIndexRepository>>,
}

impl std::fmt::Debug for RdbChanJobAppImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdbChanJobAppImpl")
            .field("app_config_module", &self.app_config_module)
            .field("id_generator", &self.id_generator)
            .field("repositories", &self.repositories)
            .field("worker_app", &"Arc<dyn WorkerApp>")
            .field("memory_cache", &"TokioCache<Arc<String>, Job>")
            .field("key_lock", &"Arc<RwLockWithKey<Arc<String>>>")
            .field("job_cache_ttl", &self.job_cache_ttl)
            .field(
                "job_queue_cancellation_repository",
                &"Arc<dyn JobQueueCancellationRepository>",
            )
            .field(
                "job_status_index_repository",
                &self
                    .job_status_index_repository
                    .as_ref()
                    .map(|_| "Some(Arc<RdbJobProcessingStatusIndexRepository>)")
                    .unwrap_or("None"),
            )
            .finish()
    }
}

impl RdbChanJobAppImpl {
    // Configuration constants for UseMemoryCache
    const MEMORY_CACHE_CONFIG: MemoryCacheConfig = MemoryCacheConfig {
        num_counters: 12960, // Number of cacheable entries
        max_cost: 12960,     // Maximum cost (number of items)
        use_metrics: false,  // Metrics disabled for performance optimization
    };
    const JOB_DEFAULT_TTL: Duration = Duration::from_secs(3600); // Default 1 hour TTL

    pub fn new(
        app_config_module: Arc<AppConfigModule>,
        id_generator: Arc<IdGeneratorWrapper>,
        repositories: Arc<RdbChanRepositoryModule>,
        worker_app: Arc<dyn WorkerApp + 'static>,
        job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository>,
        job_status_index_repository: Option<Arc<RdbJobProcessingStatusIndexRepository>>,
    ) -> Self {
        Self {
            app_config_module,
            id_generator,
            repositories,
            worker_app,

            // Initialize UseMemoryCache
            memory_cache: memory::new_memory_cache(&Self::MEMORY_CACHE_CONFIG),
            key_lock: Arc::new(RwLockWithKey::new(
                Self::MEMORY_CACHE_CONFIG.max_cost as usize,
            )),
            job_cache_ttl: Self::JOB_DEFAULT_TTL,
            job_queue_cancellation_repository,
            job_status_index_repository,
        }
    }

    /// Asynchronously index job status to RDB (non-blocking, fire-and-forget)
    ///
    /// # Design Principles
    /// - **Enqueue throughput first**: RDB indexing runs asynchronously without blocking
    /// - **Inconsistency tolerance**: Data may be delayed by seconds to tens of seconds
    /// - **Non-critical errors**: Logs warning on failure, but processing continues
    #[allow(clippy::too_many_arguments)]
    fn index_job_status_async(
        &self,
        job_id: JobId,
        status: JobProcessingStatus,
        worker_id: WorkerId,
        channel: Option<String>,
        priority: i32,
        enqueue_time: i64,
        is_streamable: bool,
        broadcast_results: bool,
    ) {
        if let Some(index_repo) = &self.job_status_index_repository {
            let repo = Arc::clone(index_repo);
            tokio::spawn(async move {
                if let Err(e) = repo
                    .index_status(
                        &job_id,
                        &status,
                        &worker_id,
                        channel.as_deref(),
                        priority,
                        enqueue_time,
                        is_streamable,
                        broadcast_results,
                    )
                    .await
                {
                    tracing::warn!(
                        error = ?e,
                        job_id = job_id.value,
                        status = ?status,
                        "Failed to index job status to RDB (non-critical)"
                    );
                }
            });
        }
    }

    /// Active cancellation of running jobs (Memory environment notification)
    async fn broadcast_job_cancellation(&self, job_id: &JobId) -> Result<()> {
        tracing::info!(
            "Job cancellation broadcast requested for job {} (Memory environment)",
            job_id.value
        );

        self.job_queue_cancellation_repository
            .broadcast_job_cancellation(job_id)
            .await?;

        tracing::info!(
            "Job cancellation broadcast completed for job {}",
            job_id.value
        );
        Ok(())
    }

    /// Internal: Job cancellation logic (respects job state)
    ///
    /// # Purpose
    /// This method handles user-initiated job cancellation requests.
    /// It transitions jobs to CANCELLING state when appropriate and triggers cleanup.
    ///
    /// # State-based Behavior
    /// - **PENDING**: Transition to CANCELLING → cleanup → return true
    /// - **RUNNING**: Transition to CANCELLING → broadcast cancellation → cleanup → return true
    /// - **CANCELLING**: Already cancelling → cleanup → return true
    /// - **WAIT_RESULT**: Cannot cancel (preserve status) → return false
    /// - **Unknown/None**: Job not found or invalid state → return false
    ///
    /// # Returns
    /// - `Ok(true)`: Cancellation succeeded
    /// - `Ok(false)`: Cancellation failed (job in non-cancellable state)
    pub(crate) async fn cancel_job(&self, id: &JobId) -> Result<bool> {
        self.cancel_job_lifecycle(id).await
    }

    /// Internal: Unconditional job cleanup (always deletes resources)
    ///
    /// # Purpose
    /// This method performs unconditional cleanup of job resources.
    /// It should be called when the job is definitely finished (completed or cancelled).
    ///
    /// # Cleanup Operations
    /// 1. Delete job record from RDB
    /// 2. Delete job cache from memory
    /// 3. Delete job processing status
    ///
    /// # Error Handling
    /// - RDB deletion failure: Logged as warning, processing continues
    /// - Cache deletion failure: Logged as warning, processing continues
    /// - Status deletion failure: Returns error (critical failure)
    ///
    /// # Returns
    /// - `Ok(())`: Cleanup succeeded (or non-critical failures)
    /// - `Err(e)`: Critical failure (status deletion failed)
    pub(crate) async fn cleanup_job(&self, id: &JobId) -> Result<()> {
        // 1. Mark as logically deleted in RDB index BEFORE deleting memory status
        //    (deleted_at must be set while we still know this job is being cleaned up)
        if let Some(index_repo) = self.job_status_index_repository.as_ref()
            && let Err(e) = index_repo.mark_deleted_by_job_id(id).await
        {
            tracing::warn!(
                "Failed to mark job {} as deleted in RDB index: {:?}",
                id.value,
                e
            );
        }

        // 2. Delete job record from RDB
        let db_deletion_result = self.rdb_job_repository().delete(id).await;
        if let Err(e) = &db_deletion_result {
            tracing::warn!("Failed to delete job {} from RDB: {:?}", id.value, e);
        }

        // 3. Delete job cache from memory
        let cache_key = Arc::new(Self::find_cache_key(id));
        let _ = self.delete_cache(&cache_key).await.inspect_err(|e| {
            tracing::warn!("Failed to delete job cache for {}: {:?}", id.value, e)
        });

        // 4. Delete job processing status from memory/Redis (critical operation)
        self.job_processing_status_repository()
            .delete_status(id)
            .await?;

        tracing::debug!("Job {} cleanup completed", id.value);
        Ok(())
    }

    // find not queueing  jobs from argument 'jobs' in channels
    // TODO
    async fn find_restore_jobs_by(
        &self,
        _job_ids: &HashSet<i64>,
        _channels: &[String],
    ) -> Result<Vec<Job>> {
        Ok(vec![])
    }

    // use find_restore_jobs_by and enqueue them to redis queue
    // TODO
    async fn restore_jobs_by(&self, _job_ids: &HashSet<i64>, _channels: &[String]) -> Result<()> {
        Ok(())
    }

    /// `enqueue_job_with_channel`, accepting client-streaming methods only
    /// when `client_stream` is set (EnqueueWithClientStream).
    #[allow(clippy::too_many_arguments)]
    async fn enqueue_job_with_channel_checked(
        &self,
        metadata: Arc<HashMap<String, String>>,
        worker: Worker,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
        client_stream: bool,
    ) -> Result<(JobId, super::ChannelJobResultFuture)> {
        let Worker {
            id: Some(wid),
            data: Some(w),
        } = worker
        else {
            return Err(
                JobWorkerError::WorkerNotFound("worker id or data is missing".to_string()).into(),
            );
        };

        let request_streaming = streaming_type != StreamingType::None;
        self.worker_app()
            .check_worker_data_streaming(
                &wid,
                &w,
                request_streaming,
                Some(client_stream),
                using.as_deref(),
            )
            .await?;
        let resolved = resolve_and_validate_job_params(&w, overrides.as_ref())?;

        // Channel separation is meaningful for an instant Direct-response job
        // on the chan queue: that path enqueues, then blocks waiting for the
        // result, so we can hand the JobId back before the wait. Non-Direct,
        // run_after, and periodic workers do not block on a Direct result, so
        // fall back to the regular enqueue and wrap its already-resolved
        // outcome in a ready future.
        //
        // Unlike the hybrid (Redis) path, there is no `StreamingType::Internal`
        // carve-out here: rdb_chan's `enqueue_job_sync` treats Internal the same
        // as any Direct job (it blocks on the result), so Internal also benefits
        // from channel separation and needs no special case.
        let is_instant_direct_chan = resolved.response_type == ResponseType::Direct as i32
            && run_after_time == 0
            && w.periodic_interval == 0
            && (w.queue_type == QueueType::Normal as i32
                || w.queue_type == QueueType::WithBackup as i32);

        if !is_instant_direct_chan {
            let (job_id, result, stream) = self
                .enqueue_job_with_worker(
                    metadata,
                    &Worker {
                        id: Some(wid),
                        data: Some(w),
                    },
                    args,
                    uniq_key,
                    run_after_time,
                    priority,
                    timeout,
                    reserved_job_id,
                    streaming_type,
                    using,
                    overrides,
                    client_stream,
                )
                .await?;
            return Ok((
                job_id,
                super::ChannelJobResultFuture::new(Box::pin(async move { Ok(result) }), stream),
            ));
        }

        let job_data = JobData {
            worker_id: Some(wid),
            args,
            uniq_key,
            enqueue_time: datetime::now_millis(),
            grabbed_until_time: None,
            run_after_time,
            retried: 0u32,
            priority,
            timeout,
            streaming_type: streaming_type as i32,
            using,
            overrides,
        };
        let jid = reserved_job_id.unwrap_or(JobId {
            value: self.id_generator().generate_id()?,
        });
        let job = Job {
            id: Some(jid),
            data: Some(job_data.clone()),
            metadata: (*metadata).clone(),
        };
        let prepared = PreparedDirectResponse::prepare(
            self.job_result_pubsub_repository(),
            &jid,
            request_streaming,
        )
        .await?;

        // Enqueue phase only — the JobId is now live and the job is Pending.
        // If making it visible to a worker fails, neither of the subscriptions
        // can ever receive a result. Drop the output receiver and stop the
        // pre-started result waiter before returning the enqueue error.
        let job_id = match self
            .enqueue_job_sync_enqueue_only(&job, &w, false, PendingStatusPublication::NewEnqueue)
            .await
        {
            Ok(job_id) => job_id,
            Err(error) => {
                prepared.abort().await;
                return Err(error);
            }
        };
        self.index_job_status_async(
            jid,
            JobProcessingStatus::Pending,
            wid,
            w.channel.clone(),
            priority,
            job_data.enqueue_time,
            request_streaming,
            resolved.broadcast_results,
        );

        // Keep the registered receiver until the job reaches a terminal state.
        // JobData.timeout bounds runner execution, not queue residence time.
        let (result_handle, result_subscription_abort_handle, result_stream) =
            prepared.into_parts();
        let result_handle = start_deferred_result_wait(result_handle, None);
        let fut = self.wait_for_direct_response_future(
            result_handle,
            result_stream,
            result_subscription_abort_handle,
        );
        Ok((job_id, fut))
    }

    #[allow(clippy::too_many_arguments)]
    async fn enqueue_job_with_worker(
        &self,
        metadata: Arc<HashMap<String, String>>,
        worker: &Worker,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
        client_stream: bool,
    ) -> Result<(
        JobId,
        Option<JobResult>,
        Option<BoxStream<'static, ResultOutputItem>>,
    )> {
        if let Worker {
            id: Some(wid),
            data: Some(w),
        } = worker
        {
            // Client-streaming methods are accepted only from
            // EnqueueWithClientStream, the one path that feeds them input.
            // The worker data is already resolved, so validate against it directly
            // instead of re-fetching the worker from the store.
            let request_streaming = streaming_type != StreamingType::None;
            self.worker_app()
                .check_worker_data_streaming(
                    wid,
                    w,
                    request_streaming,
                    Some(client_stream),
                    using.as_deref(),
                )
                .await?;

            let resolved = resolve_and_validate_job_params(w, overrides.as_ref())?;
            let job_data = JobData {
                worker_id: Some(*wid),
                args,
                uniq_key,
                enqueue_time: datetime::now_millis(),
                grabbed_until_time: None,
                run_after_time,
                retried: 0u32,
                priority,
                timeout,
                streaming_type: streaming_type as i32,
                using,
                overrides,
            };
            // TODO validate argument types
            // self.validate_worker_and_job_args(w, job_data.args.as_ref())?;
            // cannot wait for direct response
            if run_after_time > 0 && resolved.response_type == ResponseType::Direct as i32 {
                return Err(JobWorkerError::InvalidParameter(format!(
                    "run_after_time must be 0 for worker response_type=Direct: {:?}",
                    job_data
                ))
                .into());
            }
            let jid = reserved_job_id.unwrap_or(JobId {
                value: self.id_generator().generate_id()?,
            });
            // job fetched by rdb (periodic job) should be positive run_after_time
            let data = if (w.periodic_interval > 0 || w.queue_type == QueueType::DbOnly as i32)
                && job_data.run_after_time == 0
            {
                // make job_data.run_after_time datetime::now_millis() and create job by db
                JobData {
                    run_after_time: datetime::now_millis(), // set now millis
                    ..job_data
                }
            } else {
                job_data
            };
            if resolved.response_type == ResponseType::Direct as i32 {
                // use chan only for direct response (not restore)
                // TODO create backup for queue_type == RdbChan ?
                let job = Job {
                    id: Some(jid),
                    data: Some(data.to_owned()),
                    metadata: (*metadata).clone(),
                };

                let result = self
                    .enqueue_job_sync(&job, w, PendingStatusPublication::NewEnqueue)
                    .await?;

                // Async RDB indexing for Direct response jobs
                self.index_job_status_async(
                    jid,
                    JobProcessingStatus::Pending,
                    *wid,
                    w.channel.clone(),
                    priority,
                    data.enqueue_time,
                    request_streaming,
                    resolved.broadcast_results,
                );

                Ok(result)
            } else if w.periodic_interval > 0 || self.is_run_after_job_data(&data) {
                let job = Job {
                    id: Some(jid),
                    data: Some(data.clone()),
                    metadata: (*metadata).clone(),
                };
                // enqueue rdb only
                if self.rdb_job_repository().create(&job).await? {
                    publish_rdb_job_pending(
                        self.rdb_job_repository(),
                        self.job_processing_status_repository().as_ref(),
                        jid,
                        w.periodic_interval > 0,
                    )
                    .await?;

                    // Async RDB indexing for periodic/scheduled jobs
                    self.index_job_status_async(
                        jid,
                        JobProcessingStatus::Pending,
                        *wid,
                        w.channel.clone(),
                        priority,
                        data.enqueue_time,
                        request_streaming,
                        resolved.broadcast_results,
                    );

                    Ok((jid, None, None))
                } else {
                    Err(
                        JobWorkerError::RuntimeError(format!("cannot create record: {:?}", job))
                            .into(),
                    )
                }
            } else {
                // normal job
                let job = Job {
                    id: Some(jid),
                    data: Some(data.clone()),
                    metadata: (*metadata).clone(),
                };
                if w.queue_type == QueueType::WithBackup as i32 {
                    // instant job (store rdb for backup, and enqueue to chan)
                    match self.rdb_job_repository().create(&job).await {
                        Ok(_id) => {
                            let result = self
                                .enqueue_job_sync(
                                    &job,
                                    w,
                                    PendingStatusPublication::NewEnqueueWithBackup,
                                )
                                .await?;

                            // Async RDB indexing for WithBackup jobs
                            self.index_job_status_async(
                                jid,
                                JobProcessingStatus::Pending,
                                *wid,
                                w.channel.clone(),
                                priority,
                                data.enqueue_time,
                                request_streaming,
                                resolved.broadcast_results,
                            );

                            Ok(result)
                        }
                        Err(e) => Err(e),
                    }
                } else if w.queue_type == QueueType::DbOnly as i32 {
                    // use only rdb queue
                    let created = self.rdb_job_repository().create(&job).await?;
                    if created {
                        // Async RDB indexing for DbOnly jobs
                        self.index_job_status_async(
                            jid,
                            JobProcessingStatus::Pending,
                            *wid,
                            w.channel.clone(),
                            priority,
                            data.enqueue_time,
                            request_streaming,
                            resolved.broadcast_results,
                        );

                        Ok((job.id.unwrap(), None, None))
                    } else {
                        // storage error?
                        Err(JobWorkerError::RuntimeError(format!(
                            "cannot create record: {:?}",
                            job
                        ))
                        .into())
                    }
                } else {
                    // instant job (enqueue to chan only)
                    let result = self
                        .enqueue_job_sync(&job, w, PendingStatusPublication::NewEnqueue)
                        .await?;

                    // Async RDB indexing for Normal (chan-only) jobs
                    self.index_job_status_async(
                        jid,
                        JobProcessingStatus::Pending,
                        *wid,
                        w.channel.clone(),
                        priority,
                        data.enqueue_time,
                        request_streaming,
                        resolved.broadcast_results,
                    );

                    Ok(result)
                }
            }
        } else {
            Err(JobWorkerError::WorkerNotFound(format!(
                "illegal worker structure with empty: {:?}",
                worker
            ))
            .into())
        }
    }
}

#[async_trait]
impl JobCancellationLifecycle for RdbChanJobAppImpl {
    async fn broadcast_cancelled_job(&self, id: &JobId) -> Result<()> {
        self.broadcast_job_cancellation(id).await
    }

    async fn remove_pending_rdb_queue_entry(
        &self,
        id: &JobId,
    ) -> Result<PendingCancellationDisposition> {
        // RDB dispatch does not yet claim the live status before execution.
        // Removing the queued row prevents a cancelled job from being fetched.
        // RDB-only jobs finalize below; backup jobs retain CANCELLING for chan delivery.
        remove_pending_rdb_job(self.rdb_job_repository(), self.worker_app(), id, |job| {
            self.is_run_after_job(job)
        })
        .await
    }

    async fn cancel_unpublished_rdb_job(&self, id: &JobId) -> Result<bool> {
        let removed =
            remove_unpublished_rdb_job(self.rdb_job_repository(), self.worker_app(), id, |job| {
                self.is_run_after_job(job)
            })
            .await?;
        if removed {
            self.cleanup_job(id).await?;
        }
        Ok(removed)
    }

    async fn finish_pending_cancellation(&self, id: &JobId) -> Result<()> {
        self.cleanup_job(id).await
    }

    async fn record_cancelling_index(&self, id: &JobId) {
        if let Some(index_repo) = self.job_status_index_repository.as_ref()
            && let Err(error) = index_repo
                .update_status_by_job_id(id, &JobProcessingStatus::Cancelling)
                .await
        {
            tracing::warn!("Failed to index CANCELLING for job {}: {error:?}", id.value);
        }
    }
}

#[async_trait]
impl JobApp for RdbChanJobAppImpl {
    async fn enqueue_job_with_worker(
        &self,
        metadata: Arc<HashMap<String, String>>,
        worker: Worker,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
    ) -> Result<(
        JobId,
        Option<JobResult>,
        Option<BoxStream<'static, ResultOutputItem>>,
    )> {
        RdbChanJobAppImpl::enqueue_job_with_worker(
            self,
            metadata,
            &worker,
            args,
            uniq_key,
            run_after_time,
            priority,
            timeout,
            reserved_job_id,
            streaming_type,
            using,
            overrides,
            false,
        )
        .await
    }

    async fn enqueue_job_with_temp_worker<'a>(
        &'a self,
        meta: Arc<HashMap<String, String>>,
        worker_data: WorkerData,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
    ) -> Result<(
        JobId,
        Option<JobResult>,
        Option<BoxStream<'static, ResultOutputItem>>,
    )> {
        // The job id is fixed first so that the temp worker records its job.
        let job_id = reserved_job_id.map_or_else(|| self.generate_job_id(), Ok)?;
        // As stored, so that the job carries the temp worker's own definition.
        let worker = self
            .worker_app()
            .create_temp(
                worker_data,
                TempWorkerJob::new(job_id, timeout, streaming_type),
            )
            .await?;
        self.enqueue_job_with_worker(
            meta,
            &worker,
            args,
            uniq_key,
            run_after_time,
            priority,
            timeout,
            Some(job_id),
            streaming_type,
            using,
            overrides,
            false,
        )
        .await
    }
    async fn load_worker(&self, worker_id: &WorkerId, timeout_ms: Option<u64>) -> Result<bool> {
        let Some(Worker {
            id: Some(_),
            data: Some(w),
        }) = self.worker_app().find(worker_id).await?
        else {
            return Err(JobWorkerError::WorkerNotFound(format!(
                "worker not found: {}",
                worker_id.value
            ))
            .into());
        };
        let job_id = JobId {
            value: self.id_generator().generate_id()?,
        };
        let job = super::build_load_job(job_id, worker_id, timeout_ms);
        // Drive the load on the worker side and wait for its Direct response.
        self.enqueue_job_sync_enqueue_only(&job, &w, true, PendingStatusPublication::Retry)
            .await?;
        let total_timeout = job.data.as_ref().map(|d| d.timeout).filter(|t| *t > 0);
        let (result, _stream) = self
            ._wait_job_for_direct_response(&job_id, total_timeout, false)
            .await?;
        super::load_result_to_outcome(worker_id, Some(result))
    }

    async fn enqueue_job<'a>(
        &'a self,
        metadata: Arc<HashMap<String, String>>,
        worker_id: Option<&'a WorkerId>,
        worker_name: Option<&'a String>,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
    ) -> Result<(
        JobId,
        Option<JobResult>,
        Option<BoxStream<'static, ResultOutputItem>>,
    )> {
        let worker_res = if let Some(id) = worker_id {
            self.worker_app().find(id).await?
        } else if let Some(name) = worker_name {
            self.worker_app().find_by_name(name).await?
        } else {
            return Err(JobWorkerError::WorkerNotFound(
                "worker_id or worker_name is required".to_string(),
            )
            .into());
        };
        if let Some(ref w) = worker_res {
            self.enqueue_job_with_worker(
                metadata,
                w,
                args,
                uniq_key,
                run_after_time,
                priority,
                timeout,
                reserved_job_id,
                streaming_type,
                using,
                overrides,
                false,
            )
            .await
        } else {
            Err(JobWorkerError::WorkerNotFound(format!("name: {:?}", worker_name)).into())
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn enqueue_job_with_channel<'a>(
        &'a self,
        metadata: Arc<HashMap<String, String>>,
        worker: Worker,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        reserved_job_id: Option<JobId>,
        streaming_type: StreamingType,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
    ) -> Result<(JobId, super::ChannelJobResultFuture)> {
        self.enqueue_job_with_channel_checked(
            metadata,
            worker,
            args,
            uniq_key,
            run_after_time,
            priority,
            timeout,
            reserved_job_id,
            streaming_type,
            using,
            overrides,
            false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn enqueue_job_with_client_stream<'a>(
        &'a self,
        metadata: Arc<HashMap<String, String>>,
        worker: Worker,
        args: Vec<u8>,
        uniq_key: Option<String>,
        run_after_time: i64,
        priority: i32,
        timeout: u64,
        job_id: JobId,
        using: Option<String>,
        overrides: Option<JobExecutionOverrides>,
    ) -> Result<(JobId, super::ChannelJobResultFuture)> {
        self.enqueue_job_with_channel_checked(
            metadata,
            worker,
            args,
            uniq_key,
            run_after_time,
            priority,
            timeout,
            Some(job_id),
            StreamingType::Response,
            using,
            super::without_retry(overrides),
            true,
        )
        .await
    }

    // update (re-enqueue) job with id (chan: retry, rdb: update)
    async fn update_job(&self, job: &Job) -> Result<()> {
        if let Job {
            id: Some(jid),
            data: Some(data),
            metadata: _,
        } = job
        {
            let is_run_after_job_data = self.is_run_after_job_data(data);
            if let Ok(Some(w)) = self
                .worker_app()
                .find_data_by_opt(data.worker_id.as_ref())
                .await
            {
                // TODO validate argument types
                // self.validate_worker_and_job_args(&w, data.args.as_ref())?;

                // The retry processor has already conditionally created the
                // live PENDING record. Only restore the secondary index here.
                // use db queue (run after, periodic, queue_type=DB worker)
                let use_rdb_queue = is_run_after_job_data
                    || w.periodic_interval > 0
                    || w.queue_type == QueueType::DbOnly as i32
                    || w.queue_type == QueueType::WithBackup as i32;
                let res_db = if use_rdb_queue {
                    // XXX should compare grabbed_until_time and update if not changed or not (now not compared)
                    // TODO store metadata
                    // NOTE: upsert() persists job data including any overrides snapshot from
                    // build_retry_job(). No separate overrides table manipulation needed here.
                    // The RDB overrides row (from initial enqueue) is only used as a display
                    // fallback in _fill_worker_data_to_data_inner().
                    self.rdb_job_repository()
                        .upsert_with_pending_status_reset(
                            self.job_status_index_repository.as_deref(),
                            jid,
                            data,
                        )
                        .await
                } else {
                    super::reset_index_to_pending_for_retry(
                        self.job_status_index_repository.as_ref(),
                        jid,
                    )
                    .await;
                    Ok(false)
                };
                let res_chan = if !is_run_after_job_data
                    && w.periodic_interval == 0
                    && (w.queue_type == QueueType::Normal as i32
                        || w.queue_type == QueueType::WithBackup as i32)
                {
                    // enqueue to chan for instant job
                    self.enqueue_job_sync_enqueue_only(
                        job,
                        &w,
                        false,
                        PendingStatusPublication::Retry,
                    )
                    .await
                    .map(|_| true)
                } else {
                    Ok(false)
                };
                let res = res_chan.or(res_db);
                match res {
                    Ok(_updated) => {
                        let cache_key = Arc::new(Self::find_cache_key(jid));
                        let _ = self.delete_cache(&cache_key).await.inspect_err(|e| {
                            tracing::warn!("Failed to delete job cache for {}: {:?}", jid.value, e)
                        });
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            } else {
                Err(JobWorkerError::WorkerNotFound(format!("in re-enqueue job: {:?}", job)).into())
            }
        } else {
            Err(JobWorkerError::NotFound(format!("illegal re-enqueue job: {:?}", job)).into())
        }
    }

    /// Complete job and perform cleanup
    ///
    /// # Purpose
    /// This method is called after job execution completes (success/failure/cancelled).
    /// It publishes the result and performs cleanup by calling cleanup_job() directly.
    ///
    /// # Implementation
    /// - Publishes JobResult to Pub/Sub for listeners
    /// - Publishes streaming data if available
    /// - Calls `cleanup_job()` for unconditional resource cleanup
    async fn complete_job(
        &self,
        id: &JobResultId,
        data: &JobResultData,
        stream: Option<BoxStream<'static, ResultOutputItem>>,
    ) -> Result<(bool, super::StreamCompletionReceiver)> {
        tracing::debug!(
            "complete_job: res_id={}, job_id={:?}, has_stream={}",
            &id.value,
            data.job_id.as_ref().map(|j| j.value),
            stream.is_some()
        );
        if let Some(jid) = data.job_id.as_ref() {
            // Streaming jobs must defer cleanup_job until the spawned publish
            // task drains the stream — otherwise a concurrent cancel_job()
            // sees find_status=None and skips broadcast_job_cancellation,
            // leaving descendants without a cancel signal.
            let mut completion_rx = None;
            let res = match ResponseType::try_from(data.response_type) {
                Ok(ResponseType::Direct) => {
                    let res = self
                        .job_result_pubsub_repository()
                        // Direct: always publish because the client blocks waiting for the result
                        .publish_result(id, data, true)
                        .await;
                    if let Some(stream) = stream {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let pubsub_repo = self.job_result_pubsub_repository().clone();
                        let job_id_for_stream = *jid;
                        let cleanup_self = self.clone();
                        tracing::debug!(
                            "complete_job(direct): starting stream publish task: {}",
                            &jid.value
                        );
                        tokio::spawn(async move {
                            let _guard = super::OneshotCompletionGuard::new(tx);
                            if let Err(e) = pubsub_repo
                                .publish_result_stream_data(job_id_for_stream, stream)
                                .await
                            {
                                tracing::error!(
                                    "complete_job(direct): stream publish error for job {}: {:?}",
                                    job_id_for_stream.value,
                                    e
                                );
                            } else {
                                tracing::debug!(
                                    "complete_job(direct): stream data published: {}",
                                    job_id_for_stream.value
                                );
                            }
                            if let Err(e) = cleanup_self.cleanup_job(&job_id_for_stream).await {
                                tracing::warn!(
                                    "complete_job(direct): cleanup_job failed for {}: {:?}",
                                    job_id_for_stream.value,
                                    e
                                );
                            }
                        });
                        completion_rx = Some(rx);
                    } else {
                        completion_rx = super::spawn_end_marker_if_needed(
                            data,
                            jid,
                            self.job_result_pubsub_repository(),
                        );
                        self.cleanup_job(jid).await?;
                    }
                    tracing::debug!(
                        "Deleted memory cache for Direct Response job: {}",
                        jid.value
                    );
                    res
                }
                Ok(_res) => {
                    // Publish result first so subscribe_result completes immediately.
                    // Client uses tokio::join! for subscribe_result and subscribe_result_stream,
                    // so both subscriptions start in parallel. Publishing result first allows
                    // the client to receive the stream response without waiting for stream completion.
                    let r = self
                        .job_result_pubsub_repository()
                        .publish_result(id, data, data.broadcast_results)
                        .await;
                    tracing::debug!(
                        "complete_job(other): result published, starting stream: {}",
                        &jid.value
                    );
                    if let Some(stream) = stream {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let pubsub_repo = self.job_result_pubsub_repository().clone();
                        let job_id_for_stream = *jid;
                        let cleanup_self = self.clone();
                        tracing::debug!(
                            "complete_job(other): starting stream publish task: {}",
                            &jid.value
                        );
                        tokio::spawn(async move {
                            let _guard = super::OneshotCompletionGuard::new(tx);
                            if let Err(e) = pubsub_repo
                                .publish_result_stream_data(job_id_for_stream, stream)
                                .await
                            {
                                tracing::error!(
                                    "complete_job(other): stream publish error for job {}: {:?}",
                                    job_id_for_stream.value,
                                    e
                                );
                            } else {
                                tracing::debug!(
                                    "complete_job(other): stream data published: {}",
                                    job_id_for_stream.value
                                );
                            }
                            if let Err(e) = cleanup_self.cleanup_job(&job_id_for_stream).await {
                                tracing::warn!(
                                    "complete_job(other): cleanup_job failed for {}: {:?}",
                                    job_id_for_stream.value,
                                    e
                                );
                            }
                        });
                        completion_rx = Some(rx);
                    } else {
                        completion_rx = super::spawn_end_marker_if_needed(
                            data,
                            jid,
                            self.job_result_pubsub_repository(),
                        );
                        self.cleanup_job(jid).await?;
                    }
                    r
                }
                _ => {
                    tracing::warn!(
                        "complete_job: invalid response_type: {}",
                        proto::log_ext::JobResultDataSummary(data)
                    );
                    self.cleanup_job(jid).await?;
                    Ok(false)
                }
            };
            res.map(|b| (b, completion_rx))
        } else {
            // something wrong
            tracing::error!(
                "no job found from result: {}",
                proto::log_ext::JobResultDataSummary(data)
            );
            Ok((false, None))
        }
    }

    /// Delete job (Public API for job cancellation)
    ///
    /// # Purpose
    /// This is the public API for user-initiated job cancellation.
    /// It delegates to `cancel_job()` which handles state-aware cancellation logic.
    ///
    /// # Returns
    /// - `Ok(true)`: Cancellation succeeded
    /// - `Ok(false)`: Cancellation failed (job in non-cancellable state like WAIT_RESULT)
    async fn delete_job(&self, id: &JobId) -> Result<bool> {
        self.cancel_job(id).await
    }

    // cannot get job of queue type REDIS (redis is used for queue and job cache)
    async fn find_job(&self, id: &JobId) -> Result<Option<Job>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_cache_key(id));

        match self.find_cache(&k).await {
            Some(job) => {
                tracing::debug!("Found job {} in cache", id.value);
                return Ok(Some(job));
            }
            None => {
                tracing::debug!("Job {} not found in cache, fetching from RDB", id.value);
                // Cache job with appropriate TTL based on job characteristics
                match self.rdb_job_repository().find(id).await? {
                    Some(job) => {
                        // Cache job from RDB with individual TTL to prevent premature eviction
                        // For timeout=0 (unlimited), uses expire_job_result_seconds from config
                        if let Some(data) = &job.data {
                            let job_ttl = self.calculate_job_ttl(data.timeout);
                            tracing::debug!(
                                "Found job {} from RDB, caching with TTL {:?}",
                                id.value,
                                job_ttl
                            );
                            // Store in cache separately with TTL
                            let _ = self
                                .set_cache(k.clone(), job.clone(), job_ttl.as_ref())
                                .await;
                        }
                        Ok(Some(job))
                    }
                    None => {
                        tracing::debug!("Job {} not found in RDB", id.value);
                        Ok(None)
                    }
                }
            }
        }
    }

    async fn find_job_list(&self, limit: Option<&i32>, offset: Option<&i64>) -> Result<Vec<Job>>
    where
        Self: Send + 'static,
    {
        // TODO cache?
        // let k = Arc::new(Self::find_list_cache_key(limit, offset.unwrap_or(&0i64)));
        // self.memory_cache
        //     .with_cache(&k, ttl, || async {
        // from rdb with limit offset
        let v = self.rdb_job_repository().find_list(limit, offset).await?;
        Ok(v)
        // })
        // .await
    }
    async fn find_job_queue_list(
        &self,
        limit: Option<&i32>,
        channel: Option<&str>,
    ) -> Result<Vec<(Job, Option<JobProcessingStatus>)>>
    where
        Self: Send + 'static,
    {
        let v = self
            .chan_job_queue_repository()
            .find_multi_from_queue(channel, None)
            .await?;
        let mut res = vec![];
        for j in v {
            if let Some(jid) = j.id.as_ref()
                && let Ok(status) = self
                    .job_processing_status_repository()
                    .find_status(jid)
                    .await
            {
                res.push((j, status));
                if limit.is_some() && res.len() >= *limit.unwrap() as usize {
                    break;
                }
            }
        }
        Ok(res)
    }

    async fn find_list_with_processing_status(
        &self,
        status: JobProcessingStatus,
        limit: Option<&i32>,
    ) -> Result<Vec<(Job, JobProcessingStatus)>>
    where
        Self: Send + 'static,
    {
        // 1. Get all job statuses
        let all_statuses = self
            .job_processing_status_repository()
            .find_status_all()
            .await?;

        // 2. Filter by specified status and apply limit
        let target_job_ids: Vec<JobId> = all_statuses
            .into_iter()
            .filter(|(_, job_status)| *job_status == status)
            .map(|(id, _)| id)
            .take(*limit.unwrap_or(&100) as usize)
            .collect();

        // 3. Get corresponding job data
        let mut target_jobs = Vec::new();
        for job_id in target_job_ids {
            if let Some(job) = self.find_job(&job_id).await? {
                target_jobs.push((job, status));
            }
        }

        Ok(target_jobs)
    }

    async fn find_job_status(&self, id: &JobId) -> Result<Option<JobProcessingStatus>>
    where
        Self: Send + 'static,
    {
        self.job_processing_status_repository()
            .find_status(id)
            .await
    }

    async fn find_all_job_status(&self) -> Result<Vec<(JobId, JobProcessingStatus)>>
    where
        Self: Send + 'static,
    {
        self.job_processing_status_repository()
            .find_status_all()
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_by_condition(
        &self,
        status: Option<JobProcessingStatus>,
        worker_id: Option<i64>,
        channel: Option<String>,
        min_elapsed_time_ms: Option<i64>,
        limit: i32,
        offset: i32,
        descending: bool,
    ) -> Result<Vec<infra::infra::job::status::rdb::JobProcessingStatusDetail>>
    where
        Self: Send + 'static,
    {
        if let Some(index_repo) = &self.job_status_index_repository {
            index_repo
                .find_by_condition(
                    status,
                    worker_id,
                    channel,
                    min_elapsed_time_ms,
                    limit,
                    offset,
                    descending,
                )
                .await
        } else {
            Err(anyhow::anyhow!(
                "Advanced job status search is disabled. \
                 Enable JOB_STATUS_RDB_INDEXING=true to use this feature."
            ))
        }
    }

    async fn count_by_condition(
        &self,
        status: Option<JobProcessingStatus>,
        worker_id: Option<i64>,
        channel: Option<String>,
        min_elapsed_time_ms: Option<i64>,
        mode: infra::infra::job::status::rdb::JobProcessingStatusCountMode,
    ) -> Result<infra::infra::job::status::rdb::JobProcessingStatusCountResult>
    where
        Self: Send + 'static,
    {
        if let Some(index_repo) = &self.job_status_index_repository {
            index_repo
                .count_by_condition(status, worker_id, channel, min_elapsed_time_ms, mode)
                .await
        } else {
            Err(anyhow::anyhow!(
                "Advanced job status count is disabled. \
                 Enable JOB_STATUS_RDB_INDEXING=true to use this feature."
            ))
        }
    }

    async fn cleanup_job_processing_status(
        &self,
        retention_hours_override: Option<u64>,
    ) -> Result<(u64, i64)> {
        let index_repo = self.job_status_index_repository.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "RDB JobProcessingStatus index repository not available. \
                     Ensure JOB_STATUS_RDB_INDEXING=true"
            )
        })?;

        // Execute cleanup with override (Infra layer calculates cutoff_time)
        index_repo
            .cleanup_deleted_records(retention_hours_override)
            .await
    }

    async fn purge_stale_job_processing_status(
        &self,
        stale_threshold_hours: u64,
        orphaned_only: bool,
    ) -> Result<(u64, i64)> {
        let index_repo = self.job_status_index_repository.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "RDB JobProcessingStatus index repository not available. \
                     Ensure JOB_STATUS_RDB_INDEXING=true"
            )
        })?;

        if !orphaned_only {
            return index_repo.purge_stale_records(stale_threshold_hours).await;
        }

        super::purge_orphaned_stale_records(index_repo, stale_threshold_hours, async |job_id| {
            // Live status SoT first (Redis/Memory). The `job` table is also
            // consulted as a secondary guard for queue types that keep the
            // job row as their own SoT (DbOnly, periodic, future run_after)
            // and may not have a live-status entry.
            if self
                .job_processing_status_repository()
                .find_status(&job_id)
                .await?
                .is_some()
            {
                return Ok(false);
            }
            if self.find_job(&job_id).await?.is_some() {
                return Ok(false);
            }
            Ok(true)
        })
        .await
    }

    async fn count(&self) -> Result<i64>
    where
        Self: Send + 'static,
    {
        // TODO cache
        self.rdb_job_repository()
            .count_list_tx(self.rdb_job_repository().db_pool())
            .await
    }

    async fn pop_run_after_jobs_to_run(&self) -> Result<Vec<Job>> {
        Ok(vec![])
    }

    /// restore jobs from rdb to redis
    /// (TODO offset, limit iteration)
    async fn restore_jobs_from_rdb(
        &self,
        include_grabbed: bool,
        limit: Option<&i32>,
    ) -> Result<()> {
        let channels = self.worker_config().get_channels();
        if let Some(l) = limit {
            let job_ids = self
                .rdb_job_repository()
                .find_id_set_in_instant(include_grabbed, Some(l), None)
                .await?;
            if !job_ids.is_empty() {
                self.restore_jobs_by(&job_ids, channels.as_slice()).await?
            }
        } else {
            // fetch all with limit, offset (XXX heavy process: iterate and decode all job queue element multiple times (if larger than limit))
            let limit = 2000; // XXX depends on memory size and job size
            let mut offset = 0;
            loop {
                let job_id_set = self
                    .rdb_job_repository()
                    .find_id_set_in_instant(include_grabbed, Some(&limit), Some(&offset))
                    .await?;
                if job_id_set.is_empty() {
                    break;
                }
                self.restore_jobs_by(&job_id_set, channels.as_slice())
                    .await?;
                offset += limit as i64;
            }
        }
        Ok(())
    }
    // TODO return with streaming
    async fn find_restore_jobs_from_rdb(
        &self,
        include_grabbed: bool,
        limit: Option<&i32>,
    ) -> Result<Vec<Job>> {
        let channels = self.worker_config().get_channels();
        let job_id_set = self
            .rdb_job_repository()
            .find_id_set_in_instant(include_grabbed, limit, None)
            .await?;
        if job_id_set.is_empty() {
            return Ok(vec![]);
        } else {
            self.find_restore_jobs_by(&job_id_set, channels.as_slice())
                .await
        }
    }

    fn generate_job_id(&self) -> Result<JobId> {
        Ok(JobId {
            value: self.id_generator().generate_id()?,
        })
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
impl UseRdbChanRepositoryModule for RdbChanJobAppImpl {
    fn rdb_repository_module(&self) -> &RdbChanRepositoryModule {
        &self.repositories
    }
}
impl UseIdGenerator for RdbChanJobAppImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}
impl UseWorkerApp for RdbChanJobAppImpl {
    fn worker_app(&self) -> &Arc<dyn WorkerApp + 'static> {
        &self.worker_app
    }
}
impl JobCacheKeys for RdbChanJobAppImpl {}

impl JobBuilder for RdbChanJobAppImpl {}

impl UseMemoryCache<Arc<String>, Job> for RdbChanJobAppImpl {
    fn cache(&self) -> &TokioCache<Arc<String>, Job> {
        &self.memory_cache
    }

    fn default_ttl(&self) -> Option<&Duration> {
        Some(&self.job_cache_ttl)
    }

    fn key_lock(&self) -> &RwLockWithKey<Arc<String>> {
        &self.key_lock
    }
}

impl UseJobQueueConfig for RdbChanJobAppImpl {
    fn job_queue_config(&self) -> &JobQueueConfig {
        &self.app_config_module.job_queue_config
    }
}
impl UseWorkerConfig for RdbChanJobAppImpl {
    fn worker_config(&self) -> &WorkerConfig {
        &self.app_config_module.worker_config
    }
}
impl UseChanJobQueueRepository for RdbChanJobAppImpl {
    fn chan_job_queue_repository(&self) -> &ChanJobQueueRepositoryImpl {
        &self.repositories.chan_job_queue_repository
    }
}
impl RdbChanJobAppHelper for RdbChanJobAppImpl {}
impl jobworkerp_base::codec::UseProstCodec for RdbChanJobAppImpl {}
impl UseJobqueueAndCodec for RdbChanJobAppImpl {}
impl UseJobProcessingStatusRepository for RdbChanJobAppImpl {
    fn job_processing_status_repository(&self) -> Arc<dyn JobProcessingStatusRepository> {
        self.repositories
            .memory_job_processing_status_repository
            .clone()
    }
}
impl UseChanJobResultPubSubRepository for RdbChanJobAppImpl {
    fn job_result_pubsub_repository(&self) -> &ChanJobResultPubSubRepositoryImpl {
        &self.repositories.chan_job_result_pubsub_repository
    }
}

/// Result and stream subscriptions registered before a Direct job becomes visible.
/// Dropping it aborts the pending result subscription.
struct PreparedDirectResponse {
    result_handle: AbortOnDropHandle<Result<JobResult>>,
    stream: Option<BoxStream<'static, ResultOutputItem>>,
}

impl PreparedDirectResponse {
    /// The result subscription runs in its own task so a deferred wait can
    /// outlive the enqueue call; this returns once its receiver is registered.
    async fn prepare(
        pubsub: &ChanJobResultPubSubRepositoryImpl,
        job_id: &JobId,
        request_streaming: bool,
    ) -> Result<Self> {
        let stream = subscribe_stream_if_requested(pubsub, job_id, request_streaming).await?;
        let (result_ready_tx, result_ready_rx) = tokio::sync::oneshot::channel();
        let result_pubsub = pubsub.clone();
        let result_job_id = *job_id;
        let prepared = Self {
            result_handle: AbortOnDropHandle::new(tokio::spawn(async move {
                result_pubsub
                    .subscribe_result_with_ready(&result_job_id, None, Some(result_ready_tx))
                    .await
            })),
            stream,
        };
        if result_ready_rx.await.is_err() {
            prepared.abort().await;
            anyhow::bail!("result subscriber stopped before registering");
        }
        Ok(prepared)
    }

    async fn wait(self) -> Result<(JobResult, Option<BoxStream<'static, ResultOutputItem>>)> {
        let Self {
            result_handle,
            stream,
        } = self;
        let result = result_handle.await??;
        let stream = stream_for_successful_result(&result, stream);
        Ok((result, stream))
    }

    fn into_parts(
        self,
    ) -> (
        tokio::task::JoinHandle<Result<JobResult>>,
        tokio::task::AbortHandle,
        Option<BoxStream<'static, ResultOutputItem>>,
    ) {
        let result_handle = self.result_handle.detach();
        let result_abort_handle = result_handle.abort_handle();
        (result_handle, result_abort_handle, self.stream)
    }

    async fn abort(self) {
        abort_deferred_result_wait(self.result_handle.detach(), self.stream).await;
    }
}

// for rdb chan
#[async_trait]
pub(crate) trait RdbChanJobAppHelper:
    UseRdbChanJobRepository
    + UseChanJobQueueRepository
    + UseJobProcessingStatusRepository
    + JobBuilder
    + UseJobQueueConfig
    + UseChanJobResultPubSubRepository
    + UseMemoryCache<Arc<String>, Job>
    + JobCacheKeys
where
    Self: Sized + 'static,
{
    // for chanbuffer
    async fn enqueue_job_sync(
        &self,
        job: &Job,
        worker: &WorkerData,
        pending_status_publication: PendingStatusPublication,
    ) -> Result<(
        JobId,
        Option<JobResult>,
        Option<BoxStream<'static, ResultOutputItem>>,
    )> {
        let resolved =
            resolve_job_params(worker, job.data.as_ref().and_then(|d| d.overrides.as_ref()));
        let request_streaming = job
            .data
            .as_ref()
            .is_some_and(|data| data.streaming_type != 0);
        let job_id = job
            .id
            .ok_or_else(|| JobWorkerError::InvalidParameter("job id is missing".to_string()))?;
        let prepared = if resolved.response_type == ResponseType::Direct as i32 {
            match PreparedDirectResponse::prepare(
                self.job_result_pubsub_repository(),
                &job_id,
                request_streaming,
            )
            .await
            {
                Ok(prepared) => Some(prepared),
                Err(error) => {
                    return Err(abandon_unqueued_job(
                        self.rdb_job_repository(),
                        job_id,
                        pending_status_publication,
                        error,
                    )
                    .await);
                }
            }
        } else {
            None
        };
        let job_id = match self
            .enqueue_job_sync_enqueue_only(job, worker, false, pending_status_publication)
            .await
        {
            Ok(job_id) => job_id,
            Err(error) => {
                if let Some(prepared) = prepared {
                    prepared.abort().await;
                }
                return Err(abandon_unqueued_job(
                    self.rdb_job_repository(),
                    job_id,
                    pending_status_publication,
                    error,
                )
                .await);
            }
        };
        match prepared {
            Some(prepared) => {
                let (result, stream) = prepared.wait().await?;
                Ok((job_id, Some(result), stream))
            }
            None => Ok((job_id, None, None)),
        }
    }

    /// Enqueue phase shared by `enqueue_job_sync` and `enqueue_job_with_channel`:
    /// push the job onto the channel queue, admit it into the cache (so a Direct
    /// job is visible while running), and mark it Pending. Returns the `JobId`
    /// without waiting for the result.
    async fn enqueue_job_sync_enqueue_only(
        &self,
        job: &Job,
        worker: &WorkerData,
        load_only: bool,
        pending_status_publication: PendingStatusPublication,
    ) -> Result<JobId> {
        let job_id = job.id.unwrap();
        if self.is_run_after_job(job) {
            return Err(JobWorkerError::InvalidParameter(
                "run_after_time is not supported in rdb_chan mode".to_string(),
            )
            .into());
        }
        if !load_only && pending_status_publication.creates_status() {
            self.job_processing_status_repository()
                .upsert_status(&job_id, &JobProcessingStatus::Pending)
                .await?;
        }
        if let Err(error) = self
            .chan_job_queue_repository()
            .enqueue_job_with_load_only(worker.channel.as_ref(), job, load_only)
            .await
        {
            if !load_only
                && pending_status_publication.creates_status()
                && let Err(cleanup_error) = self
                    .job_processing_status_repository()
                    .delete_status(&job_id)
                    .await
            {
                tracing::warn!(
                    job_id = job_id.value,
                    %cleanup_error,
                    "failed to remove PENDING status after channel enqueue failure"
                );
            }
            return Err(error);
        }
        // Load-only (config-check / pre-load) requests are not real jobs: they
        // are not looked up via find_job and have no lifecycle to observe, so
        // skip the running-job cache admission and Pending status entirely
        // (the worker side likewise skips all status management for them).
        if !load_only
            && let Job {
                id: Some(id),
                data: Some(job_data),
                ..
            } = &job
        {
            let cache_key = Arc::new(Self::find_cache_key(id));
            // For timeout=0 (unlimited), uses expire_job_result_seconds from config
            let job_ttl = self.calculate_job_ttl(job_data.timeout);

            // Direct jobs exist only in cache (not in RDB), so wait for
            // stretto admission to complete before returning.
            self.set_and_wait_cache(cache_key, job.clone(), job_ttl.as_ref())
                .await;
            tracing::debug!(
                "Cached Direct Response job {} with TTL {:?} for running job visibility",
                id.value,
                job_ttl
            );
        }
        Ok(job_id)
    }

    /// Build a `'static` future that waits for a Direct-response job's result.
    /// Owns a clone of the pubsub repository so the future does not borrow
    /// `self`, letting callers return it past the borrow (used by
    /// `enqueue_job_with_channel`).
    fn wait_for_direct_response_future(
        &self,
        result_handle: tokio::task::JoinHandle<Result<JobResult>>,
        result_stream: Option<BoxStream<'static, ResultOutputItem>>,
        result_subscription_abort_handle: tokio::task::AbortHandle,
    ) -> super::ChannelJobResultFuture {
        super::ChannelJobResultFuture::new_with_result_wait_abort_handle(
            Box::pin(async move { result_handle.await?.map(Some) }),
            result_stream,
            result_subscription_abort_handle,
        )
    }

    #[inline]
    async fn _wait_job_for_direct_response(
        &self,
        job_id: &JobId,
        timeout: Option<u64>,
        request_streaming: bool,
    ) -> Result<(JobResult, Option<BoxStream<'static, ResultOutputItem>>)> {
        subscribe_direct_response(
            self.job_result_pubsub_repository(),
            job_id,
            timeout,
            request_streaming,
        )
        .await
    }
}

/// Tear down the subscriptions that were created before enqueueing a Direct
/// response job when the enqueue itself fails.
async fn abort_deferred_result_wait(
    result_handle: tokio::task::JoinHandle<Result<JobResult>>,
    result_stream: Option<BoxStream<'static, ResultOutputItem>>,
) {
    drop(result_stream);
    result_handle.abort();
    let _ = result_handle.await;
}

/// Start enforcing the Direct-response timeout only after enqueue/cache
/// admission has completed. The underlying subscriber is already registered,
/// preserving results published by an immediately running worker.
fn start_deferred_result_wait(
    result_handle: tokio::task::JoinHandle<Result<JobResult>>,
    total_timeout: Option<u64>,
) -> tokio::task::JoinHandle<Result<JobResult>> {
    tokio::spawn(async move {
        let mut result_handle = result_handle;
        let result = match total_timeout {
            Some(timeout_ms) => match tokio::time::timeout(
                std::time::Duration::from_millis(timeout_ms),
                &mut result_handle,
            )
            .await
            {
                Ok(result) => result,
                Err(_) => {
                    result_handle.abort();
                    let _ = result_handle.await;
                    return Err(JobWorkerError::RuntimeError(format!(
                        "subscribe_result timeout after {timeout_ms}ms"
                    ))
                    .into());
                }
            },
            None => result_handle.await,
        };
        result?
    })
}

/// Wait for a Direct-response job's result via the chan pubsub repository.
async fn subscribe_direct_response(
    pubsub: &ChanJobResultPubSubRepositoryImpl,
    job_id: &JobId,
    timeout: Option<u64>,
    request_streaming: bool,
) -> Result<(JobResult, Option<BoxStream<'static, ResultOutputItem>>)> {
    let fut = pubsub.subscribe_result(job_id, timeout);
    if !request_streaming {
        return fut.await.map(|r| (r, None));
    }
    let fut2 = pubsub.subscribe_result_stream(job_id, timeout);
    let (res, stream) = futures::join!(fut, fut2);
    tracing::debug!("wait_job_for_direct_response: job={:?}", job_id);
    let (r, st) = (res?, stream?);
    let stream = stream_for_successful_result(&r, Some(st));
    Ok((r, stream))
}

//TODO
// create test
#[cfg(test)]
mod tests {
    use super::RdbChanJobAppImpl;
    use super::*;
    use crate::app::runner::RunnerApp;
    use crate::app::runner::rdb::RdbRunnerAppImpl;
    use crate::app::worker::rdb::RdbWorkerAppImpl;
    use crate::app::{StorageConfig, StorageType};
    use crate::module::test::TEST_PLUGIN_DIR;
    use anyhow::Result;
    use command_utils::util::datetime;
    use futures::StreamExt;
    use infra::infra::job::queue::chan::{
        ChanJobQueueRepository, ChanJobQueueRepositoryImpl, UseChanJobQueueRepository,
    };
    use infra::infra::job::rows::JobqueueAndCodec;
    use jobworkerp_base::codec::UseProstCodec;
    // use command_utils::util::tracing::tracing_init_test;
    use infra::infra::IdGeneratorWrapper;
    use infra::infra::job_result::pubsub::JobResultPublisher;
    use infra::infra::job_result::pubsub::JobResultSubscriber;
    use infra::infra::job_result::pubsub::chan::ChanJobResultPubSubRepositoryImpl;
    use infra::infra::module::rdb::test::setup_test_rdb_module;
    use infra_utils::infra::test::TEST_RUNTIME;
    use jobworkerp_runner::runner::factory::RunnerSpecFactory;
    use jobworkerp_runner::runner::mcp::proxy::McpServerFactory;
    use jobworkerp_runner::runner::plugins::Plugins;
    use proto::jobworkerp::data::{
        Job, JobData, JobId, JobResult, JobResultData, JobResultId, Priority, QueueType,
        ResponseType, ResultOutput, ResultOutputItem, ResultStatus, RunnerId, StreamingType,
        Trailer, WorkerData, result_output_item,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio_util::task::AbortOnDropHandle;

    #[test]
    fn stream_is_retained_only_for_successful_result() {
        let cases = [
            (Some(ResultStatus::Success as i32), true),
            (Some(ResultStatus::OtherError as i32), false),
            (Some(i32::MAX), false),
            (None, false),
        ];

        for (status, expected_stream) in cases {
            let result = JobResult {
                data: status.map(|status| JobResultData {
                    status,
                    ..Default::default()
                }),
                ..Default::default()
            };
            let stream = Box::pin(futures::stream::empty()) as BoxStream<'static, ResultOutputItem>;

            assert_eq!(
                stream_for_successful_result(&result, Some(stream)).is_some(),
                expected_stream,
                "unexpected stream retention for status {status:?}"
            );
        }

        assert!(stream_for_successful_result(&JobResult::default(), None).is_none());
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn abort_deferred_result_wait_aborts_task_and_drops_output_stream() {
        let task_dropped = Arc::new(AtomicBool::new(false));
        let task_flag = DropFlag(task_dropped.clone());
        let result_handle = tokio::spawn(async move {
            let _task_flag = task_flag;
            std::future::pending::<Result<JobResult>>().await
        });

        let stream_dropped = Arc::new(AtomicBool::new(false));
        let stream_flag = DropFlag(stream_dropped.clone());
        let result_stream = Box::pin(futures::stream::once(async move {
            let _stream_flag = stream_flag;
            std::future::pending::<ResultOutputItem>().await
        })) as BoxStream<'static, ResultOutputItem>;

        abort_deferred_result_wait(result_handle, Some(result_stream)).await;

        assert!(task_dropped.load(Ordering::SeqCst));
        assert!(stream_dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn deferred_result_timeout_starts_when_wait_is_started() {
        let result_handle =
            tokio::spawn(async { std::future::pending::<Result<JobResult>>().await });

        // Simulate work performed before enqueue/cache admission completes.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut result_wait = start_deferred_result_wait(result_handle, Some(20));
        assert!(
            tokio::time::timeout(Duration::from_millis(5), &mut result_wait)
                .await
                .is_err(),
            "the timeout must not include pre-enqueue work"
        );
        assert!(result_wait.await.expect("wait task must join").is_err());
    }

    #[tokio::test]
    async fn deferred_result_without_timeout_waits_for_terminal_result() {
        let expected = JobResult {
            id: Some(JobResultId { value: 101 }),
            ..JobResult::default()
        };
        let expected_for_task = expected.clone();
        let result_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(expected_for_task)
        });

        let result_wait = start_deferred_result_wait(result_handle, None);
        let result = tokio::time::timeout(Duration::from_secs(1), result_wait)
            .await
            .expect("terminal result should be delivered")
            .expect("result wait task should join")
            .expect("terminal result should not fail");
        assert_eq!(result, expected);
    }

    async fn create_test_app(
        use_mock_id: bool,
    ) -> Result<(RdbChanJobAppImpl, ChanJobResultPubSubRepositoryImpl)> {
        let rdb_module = setup_test_rdb_module(false).await;
        let repositories = Arc::new(rdb_module);
        // mock id generator (generate 1 until called set method)
        let id_generator = if use_mock_id {
            Arc::new(IdGeneratorWrapper::new_mock())
        } else {
            Arc::new(IdGeneratorWrapper::new())
        };
        // UseMemoryCache is auto-initialized in RdbChanJobAppImpl::new(), explicit creation unnecessary here
        // MokaCacheConfig used by other applications (RunnerApp, WorkerApp)
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_millis(100)),
        };
        let storage_config = Arc::new(StorageConfig {
            r#type: StorageType::Standalone,
            restore_at_startup: Some(false),
        });
        let job_queue_config = Arc::new(JobQueueConfig {
            expire_job_result_seconds: 10,
            fetch_interval: 1000,
            channel_capacity: 10_000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: 3600,
        });
        let worker_config = Arc::new(WorkerConfig {
            default_concurrency: 4,
            default_channel_disabled: false,
            channels: vec!["test".to_string()],
            channel_concurrencies: vec![2],
        });
        let descriptor_cache =
            Arc::new(memory_utils::cache::moka::MokaCacheImpl::new(&moka_config));
        let runner_app = Arc::new(RdbRunnerAppImpl::new(
            TEST_PLUGIN_DIR.to_string(),
            storage_config.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache.clone(),
        ));
        let worker_app = RdbWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache,
            runner_app.clone(),
        );
        let _ = runner_app
            .create_test_runner(&RunnerId { value: 1 }, "Test")
            .await?;

        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
        let config_module = Arc::new(AppConfigModule {
            storage_config,
            worker_config,
            job_queue_config: job_queue_config.clone(),
            runner_factory: Arc::new(runner_factory),
        });
        let subscrber = repositories.chan_job_result_pubsub_repository.clone();

        let job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository> =
            Arc::new(repositories.chan_job_queue_repository.clone());

        Ok((
            RdbChanJobAppImpl::new(
                config_module,
                id_generator,
                repositories,
                Arc::new(worker_app),
                job_queue_cancellation_repository,
                None, // RDB indexing disabled for test
            ),
            subscrber,
        ))
    }

    #[test]
    fn rdb_chan_direct_stream_subscribes_before_queue_visibility() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let (app, pubsub) = create_test_app(false).await?;
            let worker_data = WorkerData {
                name: "stream-subscription-order".to_string(),
                description: "test worker".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                runner_settings: vec![],
                response_type: ResponseType::Direct as i32,
                queue_type: QueueType::Normal as i32,
                store_success: false,
                store_failure: false,
                ..Default::default()
            };
            let worker_id = app.worker_app().create(&worker_data).await?;
            let job_id = JobId {
                value: app.id_generator().generate_id()?,
            };
            let job = Job {
                id: Some(job_id),
                data: Some(JobData {
                    worker_id: Some(worker_id),
                    enqueue_time: datetime::now_millis(),
                    priority: Priority::Medium as i32,
                    streaming_type: StreamingType::Response as i32,
                    ..Default::default()
                }),
                metadata: HashMap::new(),
            };
            let queue = app.chan_job_queue_repository();
            let queue_count_before = queue.count_queue(None, Priority::Medium).await?;
            let mut subscription_gate = infra::infra::job_result::pubsub::test_hooks::ResultStreamSubscriptionGate::install(job_id)?;

            let app_for_enqueue = app.clone();
            let job_for_enqueue = job.clone();
            let worker_for_enqueue = worker_data.clone();
            let enqueue_task = AbortOnDropHandle::new(tokio::spawn(async move {
                app_for_enqueue
                    .enqueue_job_sync(
                        &job_for_enqueue,
                        &worker_for_enqueue,
                        PendingStatusPublication::NewEnqueue,
                    )
                    .await
            }));
            tokio::time::timeout(
                Duration::from_secs(5),
                subscription_gate.wait_until_blocked(),
            )
            .await
            .map_err(|_| anyhow::anyhow!("Timed out waiting for RDB stream subscription"))??;
            let queue_count_while_gated = queue.count_queue(None, Priority::Medium).await?;
            subscription_gate.release();

            let queue_channel = ChanJobQueueRepositoryImpl::queue_channel_name(
                ChanJobQueueRepositoryImpl::DEFAULT_CHANNEL_NAME,
                Some(Priority::Medium as i32).as_ref(),
            );
            let (dequeued, load_only) = tokio::time::timeout(
                Duration::from_secs(5),
                queue.receive_job_from_channels(vec![queue_channel]),
            )
            .await
            .map_err(|_| anyhow::anyhow!("Timed out waiting for the enqueued RDB job"))??;
            assert!(!load_only);
            assert_eq!(dequeued.id, Some(job_id));

            let result_data = JobResultData {
                job_id: Some(job_id),
                worker_id: Some(worker_id),
                status: ResultStatus::Success as i32,
                response_type: ResponseType::Direct as i32,
                ..Default::default()
            };
            let stream_items = vec![
                ResultOutputItem {
                    item: Some(result_output_item::Item::Data(b"first".to_vec())),
                },
                ResultOutputItem {
                    item: Some(result_output_item::Item::End(Trailer::default())),
                },
            ];
            assert!(
                pubsub
                    .publish_result_stream_data(
                        job_id,
                        Box::pin(futures::stream::iter(stream_items)) as BoxStream<'static, _>,
                    )
                    .await?
            );
            assert!(
                pubsub
                    .publish_result(
                        &JobResultId {
                            value: app.id_generator().generate_id()?,
                        },
                        &result_data,
                        true,
                    )
                    .await?
            );

            let (returned_job_id, result, stream) = tokio::time::timeout(
                Duration::from_secs(5),
                enqueue_task,
            )
            .await
            .map_err(|_| anyhow::anyhow!("Timed out waiting for the RDB enqueue task"))???;
            assert_eq!(returned_job_id, job_id);
            assert!(result.is_some());
            let stream = stream.expect("Response streaming should return the prepared stream");
            let items = tokio::time::timeout(Duration::from_secs(5), stream.collect::<Vec<_>>())
                .await
                .map_err(|_| anyhow::anyhow!("Timed out collecting the RDB result stream"))?;

            assert_eq!(
                queue_count_while_gated, queue_count_before,
                "A Direct streaming RDB job must not be visible before both result subscriptions are ready"
            );
            assert!(matches!(
                items.first().and_then(|item| item.item.as_ref()),
                Some(result_output_item::Item::Data(data)) if data == b"first"
            ));
            assert!(matches!(
                items.last().and_then(|item| item.item.as_ref()),
                Some(result_output_item::Item::End(_))
            ));
            Ok(())
        })
    }
    #[test]
    fn test_create_direct_job_complete() -> Result<()> {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);
        // enqueue, find, complete, find, delete, find
        TEST_RUNTIME.block_on(async {
            let (app, _) = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();
            let wd = WorkerData {
                name: "testworker".to_string(),
                description: "desc1".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                runner_settings,
                channel: None,
                response_type: ResponseType::Direct as i32,
                periodic_interval: 0,
                retry_policy: None,
                queue_type: QueueType::Normal as i32,
                store_failure: false,
                store_success: false,
                use_static: false,
                broadcast_results: false,
            };
            let worker_id = app.worker_app().create(&wd).await?;
            let jargs = JobqueueAndCodec::serialize_message(&proto::TestArgs {
                args: vec!["ls".to_string(), "/".to_string()],
            })?;
            // Pre-generate unique job_id to avoid key collision across tests
            let reserved_jid = JobId {
                value: app.id_generator().generate_id()?,
            };
            // move
            let worker_id1 = worker_id;
            let jargs1 = jargs.clone();
            let app1 = app.clone();
            // need waiting for direct response
            let metadata = Arc::new(HashMap::new());
            let wd1 = wd.clone();
            let reserved_jid1 = reserved_jid;
            let jh = tokio::spawn(async move {
                let res = app1
                    .enqueue_job(
                        metadata.clone(),
                        Some(&worker_id1),
                        None,
                        jargs1.clone(),
                        None,
                        0,
                        0,
                        0,
                        Some(reserved_jid1),
                        StreamingType::None,
                        None, // using
                        None, // overrides
                    )
                    .await;
                let (jid, job_res, _) = res.unwrap();
                assert_eq!(jid, reserved_jid1);
                assert!(job_res.is_some());

                let job_res = job_res.unwrap();
                assert!(job_res.id.as_ref().unwrap().value > 0);
                assert_eq!(
                    job_res.data.as_ref().unwrap().job_id,
                    Some(JobId { value: jid.value })
                );
                assert_eq!(job_res.data.as_ref().unwrap().worker_id, Some(worker_id1));
                assert_eq!(job_res.data.as_ref().unwrap().worker_name, wd1.name);
                assert_eq!(job_res.data.as_ref().unwrap().args, jargs1);
                assert_eq!(
                    job_res.data.as_ref().unwrap().status,
                    ResultStatus::Success as i32
                );
                assert_eq!(
                    job_res.data.as_ref().unwrap().output,
                    Some(ResultOutput {
                        items: { "test".as_bytes().to_vec() },
                    })
                );
                assert_eq!(
                    job_res.data.as_ref().unwrap().status,
                    ResultStatus::Success as i32
                );
                (jid, job_res)
            });
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Verify job is visible in cache BEFORE complete_job (Direct jobs
            // exist only in cache, and complete_job deletes them via cleanup_job)
            let job = app.find_job(&reserved_jid).await?;
            assert!(
                job.is_some(),
                "Direct job should be cached before completion"
            );
            let job = job.unwrap();
            assert_eq!(job.id.as_ref().unwrap().value, reserved_jid.value);
            assert_eq!(job.data.as_ref().unwrap().worker_id, Some(worker_id));
            assert_eq!(job.data.as_ref().unwrap().args, jargs);
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&reserved_jid)
                    .await
                    .unwrap(),
                Some(JobProcessingStatus::Pending)
            );

            let rid = JobResultId {
                value: app.id_generator().generate_id().unwrap(),
            };
            let result = JobResult {
                id: Some(rid),
                data: Some(JobResultData {
                    error: None,
                    job_id: Some(reserved_jid),
                    worker_id: Some(worker_id),
                    worker_name: wd.name.clone(),
                    args: jargs,
                    uniq_key: None,
                    status: ResultStatus::Success as i32,
                    output: Some(ResultOutput {
                        items: { "test".as_bytes().to_vec() },
                    }),
                    retried: 0,
                    max_retry: 0,
                    priority: 0,
                    timeout: 0,
                    streaming_type: 0,
                    enqueue_time: datetime::now_millis(),
                    run_after_time: 0,
                    start_time: datetime::now_millis(),
                    end_time: datetime::now_millis(),
                    response_type: ResponseType::Direct as i32,
                    store_success: false,
                    store_failure: false,
                    using: None,
                    broadcast_results: false,
                    resolved_retry_policy: None,
                }),
                ..Default::default()
            };
            assert!(
                app.complete_job(&rid, result.data.as_ref().unwrap(), None)
                    .await?
                    .0
            );
            let (jid, job_res) = jh.await?;
            tokio::time::sleep(Duration::from_millis(100)).await;

            assert_eq!(&job_res, &result);
            // After complete_job, cleanup_job deletes cache and status
            let job0 = app.find_job(&jid).await?;
            assert!(job0.is_none());
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&jid)
                    .await
                    .unwrap(),
                None
            );
            Ok(())
        })
    }

    #[test]
    fn test_create_broadcast_result_job_complete() -> Result<()> {
        // tracing_init_test(tracing::Level::DEBUG);
        // enqueue, find, complete, find, delete, find
        TEST_RUNTIME.block_on(async {
            let (app, subscriber) = create_test_app(true).await?;
            let runner_settings = Vec::<u8>::new();
            let wd = WorkerData {
                name: "testworker".to_string(),
                description: "desc1".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                runner_settings,
                channel: None,
                response_type: ResponseType::NoResult as i32,
                periodic_interval: 0,
                retry_policy: None,
                queue_type: QueueType::WithBackup as i32,
                store_failure: true,
                store_success: true,
                use_static: false,
                broadcast_results: true,
            };
            let worker_id = app.worker_app().create(&wd).await?;
            let jargs = JobqueueAndCodec::serialize_message(&proto::TestArgs {
                args: vec!["/".to_string()],
            })?;
            let metadata = Arc::new(HashMap::new());

            // wait for direct response
            let job_id = app
                .enqueue_job(
                    metadata.clone(),
                    Some(&worker_id),
                    None,
                    jargs.clone(),
                    None,
                    0,
                    0,
                    0,
                    None,
                    StreamingType::None,
                    None, // using
                    None, // overrides
                )
                .await?
                .0;
            let job = Job {
                id: Some(job_id),
                data: Some(JobData {
                    worker_id: Some(worker_id),
                    args: jargs.clone(),
                    uniq_key: None,
                    enqueue_time: datetime::now_millis(),
                    grabbed_until_time: None,
                    run_after_time: 0,
                    retried: 0,
                    priority: 0,
                    timeout: 0,
                    streaming_type: 0,
                    using: None,
                    overrides: None,
                }),
                metadata: (*metadata).clone(),
            };
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id)
                    .await
                    .unwrap(),
                Some(JobProcessingStatus::Pending)
            );

            let result = JobResult {
                id: Some(JobResultId { value: 15555 }),
                data: Some(JobResultData {
                    error: None,
                    job_id: Some(job_id),
                    worker_id: Some(worker_id),
                    worker_name: wd.name.clone(),
                    args: jargs,
                    uniq_key: None,
                    status: ResultStatus::Success as i32,
                    output: Some(ResultOutput {
                        items: { "test".as_bytes().to_vec() },
                    }),
                    retried: 0,
                    max_retry: 0,
                    priority: 0,
                    timeout: 0,
                    streaming_type: 0,
                    enqueue_time: job.data.as_ref().unwrap().enqueue_time,
                    run_after_time: job.data.as_ref().unwrap().run_after_time,
                    start_time: datetime::now_millis(),
                    end_time: datetime::now_millis(),
                    response_type: ResponseType::NoResult as i32,
                    store_success: true,
                    store_failure: true,
                    using: None,
                    broadcast_results: true,
                    resolved_retry_policy: None,
                }),
                metadata: (*metadata).clone(),
            };
            let jid = job_id;
            let res = result.clone();
            // waiting for receiving job result at first (as same as job result listening process)
            let jh = tokio::task::spawn(async move {
                let job_result = subscriber.subscribe_result(&jid, Some(6000)).await.unwrap();
                assert!(job_result.id.unwrap().value > 0);
                assert_eq!(&job_result.data, &res.data);
            });
            // pseudo process time
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(
                // send mock result as completed job result
                app.complete_job(
                    result.id.as_ref().unwrap(),
                    result.data.as_ref().unwrap(),
                    None
                )
                .await?
                .0
            );
            jh.await?;

            let job0 = app.find_job(&job_id).await.unwrap();
            assert!(job0.is_none());
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id)
                    .await
                    .unwrap(),
                None
            );
            Ok(())
        })
    }
    #[test]
    fn test_create_normal_job_complete() -> Result<()> {
        // enqueue, find, complete, find, delete, find
        let runner_settings = Vec::<u8>::new();
        let wd = WorkerData {
            name: "testworker".to_string(),
            description: "desc1".to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            runner_settings,
            channel: None,
            response_type: ResponseType::NoResult as i32,
            periodic_interval: 0,
            retry_policy: None,
            queue_type: QueueType::WithBackup as i32,
            store_success: true,
            store_failure: false,
            use_static: false,
            broadcast_results: false,
        };
        TEST_RUNTIME.block_on(async {
            let (app, _) = create_test_app(true).await?;
            let worker_id = app.worker_app().create(&wd).await?;
            let jargs = JobqueueAndCodec::serialize_message(&proto::TestArgs {
                args: vec!["/".to_string()],
            })?;
            let metadata = Arc::new(HashMap::new());

            // wait for direct response
            let (job_id, res, _) = app
                .enqueue_job(
                    metadata.clone(),
                    Some(&worker_id),
                    None,
                    jargs.clone(),
                    None,
                    0,
                    0,
                    0,
                    None,
                    StreamingType::None,
                    None, // using
                    None, // overrides
                )
                .await?;
            assert!(job_id.value > 0);
            assert!(res.is_none());
            let job = app.find_job(&job_id).await?.unwrap();
            assert_eq!(job.id.as_ref().unwrap(), &job_id);
            assert_eq!(
                job.data.as_ref().unwrap().worker_id.as_ref(),
                Some(&worker_id)
            );
            assert_eq!(job.data.as_ref().unwrap().retried, 0);
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id)
                    .await
                    .unwrap(),
                Some(JobProcessingStatus::Pending)
            );

            let result = JobResult {
                id: Some(JobResultId {
                    value: app.id_generator().generate_id().unwrap(),
                }),
                data: Some(JobResultData {
                    error: None,
                    job_id: Some(job_id),
                    worker_id: Some(worker_id),
                    worker_name: wd.name.clone(),
                    args: jargs,
                    uniq_key: None,
                    status: ResultStatus::Success as i32,
                    output: Some(ResultOutput {
                        items: { "test".as_bytes().to_vec() },
                    }),
                    retried: 0,
                    max_retry: 0,
                    priority: 0,
                    timeout: 0,
                    streaming_type: 0,
                    enqueue_time: job.data.as_ref().unwrap().enqueue_time,
                    run_after_time: job.data.as_ref().unwrap().run_after_time,
                    start_time: datetime::now_millis(),
                    end_time: datetime::now_millis(),
                    response_type: ResponseType::NoResult as i32,
                    store_success: true,
                    store_failure: false,
                    using: None,
                    broadcast_results: false,
                    resolved_retry_policy: None,
                }),
                metadata: (*metadata).clone(),
            };
            assert!(
                !app.complete_job(
                    result.id.as_ref().unwrap(),
                    result.data.as_ref().unwrap(),
                    None
                )
                .await?
                .0
            );
            // not fetched job (because of not use job_dispatcher)
            assert!(app.find_job(&job_id).await?.is_none());
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id)
                    .await
                    .unwrap(),
                None
            );
            Ok(())
        })
    }

    // TODO not implemented for rdb chan
    #[test]
    fn test_restore_jobs_from_rdb() -> Result<()> {
        // tracing_init_test(tracing::Level::DEBUG);
        let priority = Priority::Medium;
        let channel: Option<&String> = None;

        TEST_RUNTIME.block_on(async {
            let (app, _) = create_test_app(false).await?;
            // create command worker with backup queue
            let runner_settings = Vec::<u8>::new();
            let wd = WorkerData {
                name: "testworker".to_string(),
                description: "desc1".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                runner_settings,
                channel: channel.cloned(),
                response_type: ResponseType::NoResult as i32,
                periodic_interval: 0,
                retry_policy: None,
                queue_type: QueueType::WithBackup as i32, // with chan queue
                store_success: true,
                store_failure: false,
                use_static: false,
                broadcast_results: false,
            };
            let worker_id = app.worker_app().create(&wd).await?;

            // enqueue job
            let jargs = JobqueueAndCodec::serialize_message(&proto::TestArgs {
                args: vec!["/".to_string()],
            })?;
            assert_eq!(
                app.chan_job_queue_repository()
                    .count_queue(channel, priority)
                    .await?,
                0
            );
            let metadata = Arc::new(HashMap::new());
            let (job_id, res, _) = app
                .enqueue_job(
                    metadata.clone(),
                    Some(&worker_id),
                    None,
                    jargs.clone(),
                    None,
                    0,
                    priority as i32,
                    0,
                    None,
                    StreamingType::None,
                    None, // using
                    None, // overrides
                )
                .await?;
            assert!(job_id.value > 0);
            assert!(res.is_none());
            // job2
            let (job_id2, res2, _) = app
                .enqueue_job(
                    metadata,
                    Some(&worker_id),
                    None,
                    jargs.clone(),
                    None,
                    0,
                    priority as i32,
                    0,
                    None,
                    StreamingType::None,
                    None, // using
                    None, // overrides
                )
                .await?;
            assert!(job_id2.value > 0);
            assert!(res2.is_none());

            // get job from redis
            let job = app.find_job(&job_id).await?.unwrap();
            assert_eq!(job.id.as_ref().unwrap(), &job_id);
            assert_eq!(
                job.data.as_ref().unwrap().worker_id.as_ref(),
                Some(&worker_id)
            );
            assert_eq!(
                app.chan_job_queue_repository()
                    .count_queue(channel, priority)
                    .await?,
                2
            );
            // println!(
            //     "==== statuses: {:?}",
            //     app.job_processing_status_repository().find_status_all().await.unwrap()
            // );

            // check job status
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id)
                    .await
                    .unwrap(),
                Some(JobProcessingStatus::Pending)
            );
            assert_eq!(
                app.job_processing_status_repository()
                    .find_status(&job_id2)
                    .await
                    .unwrap(),
                Some(JobProcessingStatus::Pending)
            );

            // // no jobs to restore  (exists in both redis and rdb)
            // assert_eq!(
            //     app.rdb_job_repository()
            //         .count_queue(channel, priority)
            //         .await?,
            //     2
            // );
            // app.restore_jobs_from_rdb(false, None).await?;
            // assert_eq!(
            //     app.rdb_job_repository()
            //         .count_queue(channel, priority)
            //         .await?,
            //     2
            // );

            // // find job for delete (grabbed_until_time is SOme(0) in queue)
            // let job_d = app
            //     .rdb_job_repository()
            //     .find_from_queue(channel, priority, &job_id)
            //     .await?
            //     .unwrap();
            // // lost only from redis (delete)
            // assert!(
            //     app.rdb_job_repository()
            //         .delete_from_queue(channel, priority, &job_d)
            //         .await?
            //         > 0
            // );
            // assert_eq!(
            //     app.rdb_job_repository()
            //         .count_queue(channel, priority)
            //         .await?,
            //     1
            // );
            //
            // // restore 1 lost jobs
            // app.restore_jobs_from_rdb(false, None).await?;
            // assert!(app
            //     .rdb_job_repository()
            //     .find_from_queue(channel, priority, &job_id)
            //     .await?
            //     .is_some());
            // assert!(app
            //     .rdb_job_repository()
            //     .find_from_queue(channel, priority, &job_id2)
            //     .await?
            //     .is_some());
            // assert_eq!(
            //     app.rdb_job_repository()
            //         .count_queue(channel, priority)
            //         .await?,
            //     2
            // );
            Ok(())
        })
    }

    #[test]
    fn test_cleanup_job_processing_status_disabled() {
        TEST_RUNTIME.block_on(async {
            // Setup: RDB indexing disabled
            // SAFETY: called in test setup before spawning threads
            unsafe { std::env::set_var("JOB_STATUS_RDB_INDEXING", "false") };

            let (app, _) = create_test_app(false).await.unwrap();

            // Execute cleanup - should fail with repository not available
            let result = app.cleanup_job_processing_status(None).await;

            assert!(result.is_err());
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("index repository not available")
                    || err_msg.contains("JOB_STATUS_RDB_INDEXING")
            );

            // Cleanup
            // SAFETY: called in test cleanup
            unsafe { std::env::remove_var("JOB_STATUS_RDB_INDEXING") };
        })
    }

    // #[test]
    // #[ignore] // Requires real RDB with job_processing_status table
    // fn test_cleanup_job_processing_status_success() {
    //     TEST_RUNTIME.block_on(async {
    //         // Setup: RDB indexing enabled
    //         std::env::set_var("JOB_STATUS_RDB_INDEXING", "true");
    //         std::env::set_var("JOB_STATUS_RETENTION_HOURS", "24");

    //         // Create app with index repository
    //         let (app, _) = create_test_app(false).await.unwrap();

    //         // Execute cleanup with 1 hour retention override
    //         let result = app.cleanup_job_processing_status(Some(1)).await;

    //         // Should succeed (even if no records deleted)
    //         assert!(result.is_ok());
    //         let (_deleted_count, cutoff_time) = result.unwrap();
    //         assert!(cutoff_time > 0);
    //         // Note: deleted_count can be 0 if no old records exist

    //         // Cleanup
    //         std::env::remove_var("JOB_STATUS_RDB_INDEXING");
    //         std::env::remove_var("JOB_STATUS_RETENTION_HOURS");
    //     })
    // }

    /// Verify that when a streaming job completes with error status and no stream (Layer 2),
    /// complete_job publishes an End marker so subscribe_result_stream does not hang forever.
    #[test]
    fn test_streaming_error_complete_job_publishes_end_marker() -> Result<()> {
        use infra::infra::job_result::pubsub::JobResultPublisher;
        TEST_RUNTIME.block_on(async {
            let (_app, subscriber) = create_test_app(true).await?;
            let job_id = JobId { value: 99001 };

            // Subscribe to both result and stream before publishing (simulates client behavior)
            let jid = job_id;
            let sub = subscriber.clone();
            let jh = tokio::task::spawn(async move {
                let (result, stream) = futures::join!(
                    sub.subscribe_result(&jid, Some(5000)),
                    sub.subscribe_result_stream(&jid, Some(5000)),
                );
                let result = result.unwrap();
                assert_ne!(
                    result.data.as_ref().unwrap().status,
                    ResultStatus::Success as i32,
                    "Status should not be Success for error case"
                );
                // Stream should have been unblocked by End marker
                assert!(stream.is_ok(), "Stream subscription should succeed");
            });

            tokio::time::sleep(Duration::from_millis(100)).await;

            // Simulate: publish result first, then End marker via spawn_end_marker_if_needed
            let result_data = JobResultData {
                error: None,
                job_id: Some(job_id),
                worker_id: Some(WorkerId { value: 1 }),
                worker_name: "test".to_string(),
                args: vec![],
                uniq_key: None,
                status: ResultStatus::OtherError as i32,
                output: None,
                retried: 0,
                max_retry: 0,
                priority: 0,
                timeout: 0,
                streaming_type: StreamingType::Response as i32,
                enqueue_time: datetime::now_millis(),
                run_after_time: 0,
                start_time: datetime::now_millis(),
                end_time: datetime::now_millis(),
                response_type: ResponseType::Direct as i32,
                store_success: false,
                store_failure: false,
                using: None,
                broadcast_results: false,
                resolved_retry_policy: None,
            };
            let rid = JobResultId { value: 99001 };
            subscriber.publish_result(&rid, &result_data, true).await?;
            // Layer 2: publish End marker for streaming error
            super::super::spawn_end_marker_if_needed(&result_data, &job_id, &subscriber);
            // Allow spawned task to complete
            tokio::time::sleep(Duration::from_millis(100)).await;

            let join_result = tokio::time::timeout(Duration::from_secs(5), jh).await;
            assert!(
                join_result.is_ok(),
                "subscribe_result_stream should not hang on error status"
            );
            join_result.unwrap()?;

            Ok(())
        })
    }

    /// Verify that _wait_job_for_direct_response (Layer 1) discards stream
    /// when result status is not Success, preventing client hang.
    #[test]
    fn test_wait_job_direct_response_discards_stream_on_error() -> Result<()> {
        use infra::infra::job_result::pubsub::JobResultPublisher;
        TEST_RUNTIME.block_on(async {
            let (app, subscriber) = create_test_app(true).await?;
            let job_id = JobId { value: 99002 };

            let app_clone = app.clone();
            let jid = job_id;
            // Start _wait_job_for_direct_response with streaming=true
            let jh = tokio::task::spawn(async move {
                let result = app_clone
                    ._wait_job_for_direct_response(&jid, Some(5000), true)
                    .await;
                assert!(result.is_ok(), "Should succeed even with error status");
                let (job_result, stream) = result.unwrap();
                assert_ne!(
                    job_result.data.as_ref().unwrap().status,
                    ResultStatus::Success as i32,
                );
                // Layer 1: stream should be discarded (None) for non-Success status
                assert!(
                    stream.is_none(),
                    "Stream should be None when result status is not Success"
                );
            });

            tokio::time::sleep(Duration::from_millis(100)).await;

            // Publish error result + End marker (simulating what complete_job does)
            let result_data = JobResultData {
                error: None,
                job_id: Some(job_id),
                worker_id: Some(WorkerId { value: 1 }),
                worker_name: "test".to_string(),
                args: vec![],
                uniq_key: None,
                status: ResultStatus::OtherError as i32,
                output: None,
                retried: 0,
                max_retry: 0,
                priority: 0,
                timeout: 0,
                streaming_type: StreamingType::Response as i32,
                enqueue_time: datetime::now_millis(),
                run_after_time: 0,
                start_time: datetime::now_millis(),
                end_time: datetime::now_millis(),
                response_type: ResponseType::Direct as i32,
                store_success: false,
                store_failure: false,
                using: None,
                broadcast_results: false,
                resolved_retry_policy: None,
            };
            let rid = JobResultId { value: 99002 };
            subscriber.publish_result(&rid, &result_data, true).await?;
            super::super::spawn_end_marker_if_needed(&result_data, &job_id, &subscriber);
            tokio::time::sleep(Duration::from_millis(100)).await;

            let join_result = tokio::time::timeout(Duration::from_secs(5), jh).await;
            assert!(
                join_result.is_ok(),
                "_wait_job_for_direct_response should not hang on error status"
            );
            join_result.unwrap()?;

            Ok(())
        })
    }

    /// Verify that non-streaming jobs are not affected by the streaming error fix.
    #[test]
    fn test_non_streaming_job_unaffected() -> Result<()> {
        use infra::infra::job_result::pubsub::JobResultPublisher;
        TEST_RUNTIME.block_on(async {
            let (app, subscriber) = create_test_app(true).await?;
            let job_id = JobId { value: 99003 };

            let app_clone = app.clone();
            let jid = job_id;
            // Start _wait_job_for_direct_response with streaming=false
            let jh = tokio::task::spawn(async move {
                let result = app_clone
                    ._wait_job_for_direct_response(&jid, Some(5000), false)
                    .await;
                assert!(result.is_ok());
                let (job_result, stream) = result.unwrap();
                assert_eq!(
                    job_result.data.as_ref().unwrap().status,
                    ResultStatus::Success as i32,
                );
                // Non-streaming: stream should always be None
                assert!(
                    stream.is_none(),
                    "Stream should be None for non-streaming jobs"
                );
            });

            tokio::time::sleep(Duration::from_millis(100)).await;

            let result_data = JobResultData {
                error: None,
                job_id: Some(job_id),
                worker_id: Some(WorkerId { value: 1 }),
                worker_name: "test".to_string(),
                args: vec![],
                uniq_key: None,
                status: ResultStatus::Success as i32,
                output: None,
                retried: 0,
                max_retry: 0,
                priority: 0,
                timeout: 0,
                streaming_type: StreamingType::None as i32,
                enqueue_time: datetime::now_millis(),
                run_after_time: 0,
                start_time: datetime::now_millis(),
                end_time: datetime::now_millis(),
                response_type: ResponseType::Direct as i32,
                store_success: false,
                store_failure: false,
                using: None,
                broadcast_results: false,
                resolved_retry_policy: None,
            };
            let rid = JobResultId { value: 99003 };
            subscriber.publish_result(&rid, &result_data, true).await?;

            let join_result = tokio::time::timeout(Duration::from_secs(5), jh).await;
            assert!(
                join_result.is_ok(),
                "Non-streaming job should complete normally"
            );
            join_result.unwrap()?;

            Ok(())
        })
    }
}
