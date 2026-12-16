use crate::infra::job::queue::JobQueueCancellationRepository;
use crate::infra::job::rows::UseJobqueueAndCodec;
use crate::infra::job_result::pubsub::JobResultSubscriber;
use crate::infra::job_result::pubsub::redis::{
    RedisJobResultPubSubRepositoryImpl, UseRedisJobResultPubSubRepository,
};
use crate::infra::{JobQueueConfig, UseJobQueueConfig};
use anyhow::Result;
use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use infra_utils::infra::redis::UseRedisClient;
use infra_utils::infra::redis::{RedisPool, UseRedisBlockingPool, UseRedisPool};
use jobworkerp_base::codec::UseProstCodec;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::{
    Job, JobId, JobInternal, JobResult, JobResultData, JobResultId, Priority, ResultOutputItem,
};
use redis::AsyncCommands;
use std::collections::HashSet;
use std::sync::Arc;

/// Marks a Redis queue write error returned after the command may have reached Redis.
#[derive(Debug, thiserror::Error)]
#[error("Redis queue write outcome is unknown")]
pub struct RedisEnqueueOutcomeUnknown;

/// Classify a failed RPUSH/LPUSH. An error reply (e.g. WRONGTYPE, OOM, READONLY)
/// means Redis refused the single command without applying it, so the job is known
/// not to be queued. Any other failure may have happened after the write landed.
fn redis_enqueue_error(error: redis::RedisError) -> anyhow::Error {
    match redis::ServerError::try_from(error) {
        Ok(rejected) => JobWorkerError::RedisError(rejected.into()).into(),
        Err(error) => anyhow::Error::new(JobWorkerError::RedisError(error))
            .context(RedisEnqueueOutcomeUnknown),
    }
}

#[async_trait]
pub trait RedisJobQueueRepository:
    UseRedisPool
    + UseRedisBlockingPool
    + UseRedisJobResultPubSubRepository
    + UseJobqueueAndCodec
    + UseJobQueueConfig
    + Sync
    + 'static
where
    Self: Send + 'static,
{
    // for front (send job to worker)
    // return: jobqueue size
    #[inline]
    async fn enqueue_job(&self, channel_name: Option<&String>, job: &Job) -> Result<i64> {
        self.enqueue_job_with_load_only(channel_name, job, false)
            .await
    }

    // Enqueue a job, optionally as a load-only request (config-check / pre-load).
    // The on-queue payload is a JobInternal so the load_only flag reaches the worker.
    #[inline]
    async fn enqueue_job_with_load_only(
        &self,
        channel_name: Option<&String>,
        job: &Job,
        load_only: bool,
    ) -> Result<i64> {
        self.enqueue_job_with_load_only_at(channel_name, job, load_only, false)
            .await
    }

    /// Requeue a dequeued job at the head of its priority queue.
    ///
    /// This is reserved for jobs refused after BLPOP (for example, when the
    /// worker instance becomes isolated) so they are retried before newer work.
    #[inline]
    async fn requeue_job_with_load_only(
        &self,
        channel_name: Option<&String>,
        job: &Job,
        load_only: bool,
    ) -> Result<i64> {
        self.enqueue_job_with_load_only_at(channel_name, job, load_only, true)
            .await
    }

    async fn enqueue_job_with_load_only_at(
        &self,
        channel_name: Option<&String>,
        job: &Job,
        load_only: bool,
        at_head: bool,
    ) -> Result<i64> {
        let cn = channel_name
            .unwrap_or(&Self::DEFAULT_CHANNEL_NAME.to_string())
            .to_owned();
        let internal = JobInternal {
            job: Some(job.clone()),
            load_only,
        };
        let queue_name = Self::queue_channel_name(cn, job.data.as_ref().map(|d| &d.priority));
        let payload = Self::serialize_message(&internal)?;
        let mut connection = self.redis_pool().get().await?;
        let result = if at_head {
            connection.lpush(queue_name, payload).await
        } else {
            connection.rpush(queue_name, payload).await
        };
        result.map_err(redis_enqueue_error)
    }

    // send job result from worker to front directly
    #[inline]
    async fn enqueue_result_direct(&self, id: &JobResultId, res: &JobResultData) -> Result<bool> {
        let mut con = self.redis_pool().get().await?;
        let job_result = JobResult {
            id: Some(*id),
            data: Some(res.clone()),
            ..Default::default()
        };
        let v = Self::serialize_message(&job_result)?;
        if let Some(jid) = res.job_id.as_ref() {
            tracing::debug!("send_result_direct: job_id: {:?}", jid);
            let cn = Self::result_queue_name(jid);
            let _: i64 = con
                .rpush(&cn, &v)
                .await
                .map_err(JobWorkerError::RedisError)?;
            // set expire for not calling listen_after api
            let _r: bool = con
                .expire(
                    &cn,
                    self.job_queue_config().expire_job_result_seconds as i64,
                )
                .await?;
            Ok(true)
        } else {
            tracing::warn!(
                "job_id is not set in job_result: {}",
                proto::log_ext::JobResultDataSummary(res)
            );
            Ok(false)
        }
    }

    // wait response from worker for direct response job
    // TODO shutdown lock until receive result ? (but not recorded...)
    #[inline]
    async fn wait_for_result_queue_for_response(
        &self,
        job_id: &JobId,
        timeout: Option<u64>,
        request_streaming: bool,
    ) -> Result<(JobResult, Option<BoxStream<'static, ResultOutputItem>>)> {
        tracing::debug!(
            "wait_for_result_data_for_response: job_id: {:?} timeout:{}, mode: {}",
            job_id,
            timeout.unwrap_or(0),
            if request_streaming {
                "streaming"
            } else {
                "direct"
            }
        );
        let c = Self::result_queue_name(job_id);
        // Hold a pool slot to cap active waits at max_size, but isolate BLPOP on a disposable connection.
        // A canceled BLPOP on a pooled multiplexed connection would otherwise stay server-side.
        let _blocking_pool_slot = self.redis_blocking_pool().get().await?;
        let mut wait_connection = self.redis_blocking_pool().dedicated_connection().await?;
        let mut signal_stream =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .expect("signal error");
        let pop_future = async {
            tokio::select! {
                _ = signal_stream.recv() => {
                    Err(JobWorkerError::RuntimeError("interrupt direct waiting process".to_string()).into())
                },
                val = wait_connection.blpop::<String, Vec<Vec<u8>>>(c, (timeout.unwrap_or(0)/1000) as f64) => {
                    let r: Result<JobResult> = val
                        .map_err(|e| JobWorkerError::RedisError(e).into())
                        .and_then(|v| {
                            if v.is_empty() {
                                Err(JobWorkerError::RuntimeError("timeout".to_string()).into())
                            } else {
                                Self::deserialize_message::<JobResult>(&v[1])
                            }
                        });
                    r
                },
            }
        };

        let subscribe_future = async {
            if request_streaming {
                self.job_result_pubsub_repository()
                    .subscribe_result_stream(job_id, timeout)
                    .await
                    .inspect_err(|e| {
                        tracing::error!(
                            "subscribe_result_stream error: {:?}, job_id: {:?}",
                            e,
                            job_id
                        )
                    })
                    .ok()
            } else {
                None
            }
        };

        let (pop_result, subscribe_result) = tokio::join!(pop_future, subscribe_future);

        // Handle streaming request inconsistency: if streaming was requested but stream creation failed
        if request_streaming && subscribe_result.is_none() {
            tracing::warn!(
                "wait_for_result_queue_for_response: streaming requested but no stream available for job_id: {:?}",
                job_id
            );
        }

        match pop_result {
            Ok(r) => {
                // even if streaming was requested, to prevent HTTP/2 protocol errors
                let should_disable_stream = if let Some(ref data) = r.data {
                    use proto::jobworkerp::data::ResultStatus;
                    data.status != ResultStatus::Success as i32
                } else {
                    false
                };

                let final_stream = if should_disable_stream {
                    tracing::debug!(
                        "wait_for_result_queue_for_response: disabling stream for error result, job_id: {:?}, status: {:?}",
                        job_id,
                        r.data.as_ref().map(|d| d.status)
                    );
                    None
                } else {
                    subscribe_result
                };

                tracing::debug!(
                    "wait_for_result_queue_for_response: got res: {:?} {}",
                    r.id,
                    if final_stream.is_some() {
                        "with stream"
                    } else {
                        "without stream"
                    }
                );

                Ok((r, final_stream))
            }
            Err(e) => Err(e),
        }
    }
    // iterate queue and find job with id (heavy operation when queue is long)
    async fn find_from_queue(
        &self,
        channel: Option<&String>,
        priority: Priority,
        id: &JobId,
    ) -> Result<Option<Job>> {
        let limit = 1000;
        let c = Self::queue_channel_name(
            channel.unwrap_or(&Self::DEFAULT_CHANNEL_NAME.to_string()),
            Some(priority as i32).as_ref(),
        );
        let mut redis = self.redis_pool().get().await?;
        // measure length by LLEN, iterate list of redis by LRANGE by limit for find job with id
        let length = redis.llen(c.clone()).await?;
        let mut job = None;
        let mut i = 0;
        while i < length {
            let mut r = redis
                .lrange::<'_, String, Vec<Vec<u8>>>(c.clone(), i, i + limit)
                .await
                .map_err(JobWorkerError::RedisError)?;
            i += limit;
            while let Some(j) = r.pop() {
                let (j, _) = Self::deserialize_job_internal(&j)?;
                if j.id.as_ref().unwrap().value == id.value {
                    job = Some(j);
                    break;
                }
            }
            if job.is_some() {
                break;
            }
        }
        Ok(job)
    }
    // iterate queue and find job with id (heavy operation when queue is long)
    async fn find_multi_from_queue(
        &self,
        channel: Option<&str>,
        priority: Priority,
        ids: Option<&HashSet<i64>>,
    ) -> Result<Vec<Job>> {
        let limit = 1000;
        let c = Self::queue_channel_name(
            channel.unwrap_or(Self::DEFAULT_CHANNEL_NAME),
            Some(priority as i32).as_ref(),
        );
        let mut redis = self.redis_pool().get().await?;
        // measure length by LLEN, iterate list of redis by LRANGE by limit for find job with id
        let length = redis.llen(c.clone()).await?;
        let mut jobs = Vec::new();
        let mut i = 0;
        while i < length {
            let mut r = redis
                .lrange::<'_, String, Vec<Vec<u8>>>(c.clone(), i, i + limit)
                .await
                .map_err(JobWorkerError::RedisError)?;
            i += limit;
            while let Some(j) = r.pop() {
                let (j, _) = Self::deserialize_job_internal(&j)?;
                if ids.is_none_or(|ids| ids.contains(&j.id.as_ref().unwrap().value)) {
                    jobs.push(j);
                }
            }
        }
        Ok(jobs)
    }

    async fn delete_from_queue(
        &self,
        channel: Option<&String>,
        priority: Priority,
        job: &Job,
    ) -> Result<i32> {
        let c = Self::queue_channel_name(
            channel.unwrap_or(&Self::DEFAULT_CHANNEL_NAME.to_string()),
            Some(priority as i32).as_ref(),
        );
        let mut redis = self.redis_pool().get().await.unwrap();
        // The on-queue payload is a JobInternal; normal jobs are enqueued with
        // load_only=false, so wrap identically to match the stored bytes for LREM.
        let internal = JobInternal {
            job: Some(job.clone()),
            load_only: false,
        };
        redis
            .lrem::<'_, String, Vec<u8>, i32>(c, 0, Self::serialize_message(&internal)?)
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }

    async fn count_queue(&self, channel: Option<&String>, priority: Priority) -> Result<i64> {
        let c = Self::queue_channel_name(
            channel.unwrap_or(&Self::DEFAULT_CHANNEL_NAME.to_string()),
            Some(priority as i32).as_ref(),
        );
        let mut redis = self.redis_pool().get().await.unwrap();
        redis
            .llen(c)
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }
}

/// Redis implementation of JobQueueRepository with cancellation support
#[derive(Clone, Debug)]
pub struct RedisJobQueueRepositoryImpl {
    pub job_queue_config: Arc<JobQueueConfig>,
    pub redis_pool: &'static RedisPool,
    /// Redis pool for blocking operations like BLPOP.
    /// This pool has response_timeout disabled to allow indefinite waiting.
    pub redis_blocking_pool: &'static RedisPool,
    pub job_result_pubsub_repository: RedisJobResultPubSubRepositoryImpl,
}

impl RedisJobQueueRepositoryImpl {
    pub fn new(
        job_queue_config: Arc<JobQueueConfig>,
        redis_pool: &'static RedisPool,
        redis_blocking_pool: &'static RedisPool,
        redis_client: redis::Client,
    ) -> Self {
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(redis_client, job_queue_config.clone());

        Self {
            job_queue_config,
            redis_pool,
            redis_blocking_pool,
            job_result_pubsub_repository,
        }
    }
}

impl UseJobQueueConfig for RedisJobQueueRepositoryImpl {
    fn job_queue_config(&self) -> &JobQueueConfig {
        &self.job_queue_config
    }
}

impl UseRedisPool for RedisJobQueueRepositoryImpl {
    fn redis_pool(&self) -> &'static RedisPool {
        self.redis_pool
    }
}

impl UseRedisBlockingPool for RedisJobQueueRepositoryImpl {
    fn redis_blocking_pool(&self) -> &RedisPool {
        self.redis_blocking_pool
    }
}

impl jobworkerp_base::codec::UseProstCodec for RedisJobQueueRepositoryImpl {}
impl UseJobqueueAndCodec for RedisJobQueueRepositoryImpl {}

impl UseRedisJobResultPubSubRepository for RedisJobQueueRepositoryImpl {
    fn job_result_pubsub_repository(&self) -> &RedisJobResultPubSubRepositoryImpl {
        &self.job_result_pubsub_repository
    }
}

impl RedisJobQueueRepository for RedisJobQueueRepositoryImpl {}

#[async_trait]
impl JobQueueCancellationRepository for RedisJobQueueRepositoryImpl {
    /// Broadcast job cancellation notification to all workers using Redis Pub/Sub
    async fn broadcast_job_cancellation(&self, job_id: &JobId) -> Result<()> {
        const JOB_CANCELLATION_CHANNEL: &str = "job_cancellation_channel";

        let message = Self::serialize_message(job_id)?;
        let _: i32 = self
            .redis_pool()
            .get()
            .await?
            .publish(JOB_CANCELLATION_CHANNEL, message)
            .await
            .map_err(JobWorkerError::RedisError)?;

        tracing::info!(
            "Broadcasted cancellation for job {} to all workers via Redis Pub/Sub",
            job_id.value
        );
        Ok(())
    }

    /// Subscribe to job cancellation notifications with timeout and cleanup support
    ///
    /// **Leak prevention**: Job timeout + margin for automatic disconnection (when timeout > 0)
    /// **timeout=0 means unlimited**: No automatic timeout, waits until cleanup signal
    /// **Simple design**: No complex control needed, leverages redis-rs standard functionality
    async fn subscribe_job_cancellation_with_timeout(
        &self,
        callback: Box<dyn Fn(JobId) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static>,
        job_timeout_ms: u64, // Job timeout time (milliseconds), 0 means unlimited
        mut cleanup_receiver: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<()> {
        const JOB_CANCELLATION_CHANNEL: &str = "job_cancellation_channel";

        // timeout=0 means unlimited (no timeout), otherwise job timeout + 30 seconds margin
        let pubsub_timeout = if job_timeout_ms == 0 {
            None
        } else {
            Some(std::time::Duration::from_millis(job_timeout_ms + 30_000))
        };

        let mut pubsub = self
            .job_result_pubsub_repository
            .redis_client()
            .get_async_pubsub()
            .await?;

        pubsub.subscribe(JOB_CANCELLATION_CHANNEL).await?;

        tracing::debug!(
            "Started job cancellation subscription with {:?} timeout on channel: {}",
            pubsub_timeout
                .map(|d| format!("{} ms", d.as_millis()))
                .unwrap_or_else(|| "unlimited".to_string()),
            JOB_CANCELLATION_CHANNEL
        );

        use futures::StreamExt;
        let mut message_stream = pubsub.on_message();

        loop {
            tokio::select! {
                // Receive pubsub messages (with optional application-level timeout)
                msg_result = async {
                    match pubsub_timeout {
                        Some(timeout) => {
                            tokio::time::timeout(timeout, message_stream.next())
                                .await
                                .map_err(|_| ()) // Convert timeout error to Err(())
                        }
                        None => {
                            // No timeout - wait indefinitely
                            Ok(message_stream.next().await)
                        }
                    }
                } => {
                    match msg_result {
                        Ok(Some(message)) => {
                            match message.get_payload::<Vec<u8>>() {
                                Ok(payload_bytes) => {
                                    match Self::deserialize_message::<JobId>(&payload_bytes) {
                                        Ok(job_id) => {
                                            tracing::debug!("Received cancellation message for job {}", job_id.value);
                                            if let Err(e) = callback(job_id).await {
                                                tracing::error!("Cancellation callback error: {:?}", e);
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!("Failed to deserialize job ID from cancellation message: {:?}", e);
                                        }
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("Failed to get message payload from cancellation message: {:?}", e);
                                }
                            }
                        }
                        Ok(None) => {
                            // Pubsub stream ended
                            tracing::debug!("Pubsub connection ended");
                            break;
                        }
                        Err(()) => {
                            // Application-level timeout occurred
                            tracing::debug!("Pubsub connection timed out after {:?}", pubsub_timeout);
                            break;
                        }
                    }
                }
                // Manual cleanup signal
                _ = &mut cleanup_receiver => {
                    tracing::debug!("Received cleanup signal, terminating pubsub");
                    break;
                }
            }
        }

        // Pubsub is automatically dropped and connection released
        tracing::debug!("Job cancellation subscription terminated");
        Ok(())
    }
}

pub trait UseRedisJobQueueRepository {
    fn redis_job_queue_repository(&self) -> &RedisJobQueueRepositoryImpl;
}

#[cfg(test)]
// create test (functional test without mock)
mod test {
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::infra::JobQueueConfig;
    use crate::infra::job::rows::JobqueueAndCodec;
    use crate::infra::job_result::pubsub::redis::RedisJobResultPubSubRepositoryImpl;

    // create test of 'send_job()': store job with send_job() to redis and get job value from redis (by command)
    use super::*;
    use command_utils::util::datetime;
    use infra_utils::infra::redis::RedisConfig;
    use infra_utils::infra::redis::RedisPool;
    use infra_utils::infra::redis::UseRedisBlockingPool;
    use infra_utils::infra::redis::UseRedisPool;
    use infra_utils::infra::test::setup_test_redis_client;
    use infra_utils::infra::test::{setup_test_redis_blocking_pool, setup_test_redis_pool};
    use proto::jobworkerp::data::JobResultData;
    use proto::jobworkerp::data::ResultOutput;
    use proto::jobworkerp::data::{Job, JobData, JobId, ResultStatus, WorkerId};
    use redis::AsyncCommands;
    use std::time::Duration;

    async fn setup_wait_test_pool(
        url: String,
        blocking: bool,
        connection_timeout_msec: u64,
    ) -> Result<&'static RedisPool> {
        let pool = infra_utils::infra::redis::new_redis_pool(RedisConfig {
            username: None,
            password: None,
            url,
            pool_connection_timeout_msec: Some(connection_timeout_msec),
            pool_idle_timeout_msec: None,
            pool_max_lifetime_msec: None,
            pool_size: 1,
            pool_min_idle: None,
            blocking,
        })
        .await?;
        Ok(Box::leak(Box::new(pool)))
    }

    async fn blocked_blpop_count(client: &redis::Client) -> Result<usize> {
        let mut connection = client.get_multiplexed_async_connection().await?;
        let clients: String = redis::cmd("CLIENT")
            .arg("LIST")
            .query_async(&mut connection)
            .await?;
        Ok(clients
            .lines()
            .filter(|line| {
                line.split_ascii_whitespace()
                    .any(|field| field == "cmd=blpop")
            })
            .count())
    }

    async fn wait_for_blocked_blpop_count(client: &redis::Client, expected: usize) -> Result<()> {
        match tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if blocked_blpop_count(client).await? == expected {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(anyhow::anyhow!(
                "expected {expected} blocked BLPOP clients, found {}",
                blocked_blpop_count(client).await?
            )),
        }
    }

    struct RedisJobQueueRepositoryImpl {
        job_queue_config: Arc<JobQueueConfig>,
        pub redis_pool: &'static RedisPool,
        pub redis_blocking_pool: &'static RedisPool,
        job_result_pubsub_repository: RedisJobResultPubSubRepositoryImpl,
    }
    impl UseJobQueueConfig for RedisJobQueueRepositoryImpl {
        fn job_queue_config(&self) -> &JobQueueConfig {
            &self.job_queue_config
        }
    }
    impl UseRedisPool for RedisJobQueueRepositoryImpl {
        fn redis_pool(&self) -> &'static RedisPool {
            self.redis_pool
        }
    }
    impl UseRedisBlockingPool for RedisJobQueueRepositoryImpl {
        fn redis_blocking_pool(&self) -> &RedisPool {
            self.redis_blocking_pool
        }
    }
    impl jobworkerp_base::codec::UseProstCodec for RedisJobQueueRepositoryImpl {}
    impl UseJobqueueAndCodec for RedisJobQueueRepositoryImpl {}

    impl UseRedisJobResultPubSubRepository for RedisJobQueueRepositoryImpl {
        fn job_result_pubsub_repository(&self) -> &RedisJobResultPubSubRepositoryImpl {
            &self.job_result_pubsub_repository
        }
    }
    impl RedisJobQueueRepository for RedisJobQueueRepositoryImpl {}

    #[test]
    fn unknown_enqueue_error_retains_its_redis_source() {
        let source_message = "injected connection reset after write";
        let redis_error = redis::RedisError::from(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            source_message,
        ));

        let error = redis_enqueue_error(redis_error);

        assert!(error.downcast_ref::<RedisEnqueueOutcomeUnknown>().is_some());
        let redis_error = error
            .downcast_ref::<JobWorkerError>()
            .expect("the original Redis error wrapper must remain in the error chain");
        assert!(matches!(
            redis_error,
            JobWorkerError::RedisError(error)
                if error.to_string().contains(source_message)
        ));
    }

    #[tokio::test]
    async fn redis_pool_acquisition_error_has_no_unknown_enqueue_marker() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("redis://{}", listener.local_addr()?);
        drop(listener);

        let redis_pool = setup_wait_test_pool(url.clone(), false, 100).await?;
        let job_queue_config = Arc::new(JobQueueConfig::default());
        let redis_client = redis::Client::open(url)?;
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(redis_client, job_queue_config.clone());
        let repo = RedisJobQueueRepositoryImpl {
            job_queue_config,
            redis_pool,
            redis_blocking_pool: redis_pool,
            job_result_pubsub_repository,
        };

        let error = repo.enqueue_job(None, &Job::default()).await.unwrap_err();

        assert!(error.downcast_ref::<RedisEnqueueOutcomeUnknown>().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn redis_rejected_queue_write_has_no_unknown_enqueue_marker() -> Result<()> {
        let redis_pool = setup_test_redis_pool().await;
        let redis_client = setup_test_redis_client()?;
        let job_queue_config = Arc::new(JobQueueConfig::default());
        let repo = RedisJobQueueRepositoryImpl {
            job_queue_config: job_queue_config.clone(),
            redis_pool,
            redis_blocking_pool: setup_test_redis_blocking_pool().await,
            job_result_pubsub_repository: RedisJobResultPubSubRepositoryImpl::new(
                redis_client,
                job_queue_config,
            ),
        };
        let channel = format!("wrongtype-queue-{}", datetime::now_millis());
        let queue_key = RedisJobQueueRepositoryImpl::queue_channel_name(channel.clone(), None);
        let mut conn = redis_pool.get().await?;
        conn.set::<_, _, ()>(&queue_key, "not a job queue").await?;

        let enqueued = repo.enqueue_job(Some(&channel), &Job::default()).await;
        let requeued = repo
            .requeue_job_with_load_only(Some(&channel), &Job::default(), false)
            .await;
        conn.del::<_, i64>(&queue_key).await?;

        for error in [enqueued.unwrap_err(), requeued.unwrap_err()] {
            assert!(
                error.downcast_ref::<RedisEnqueueOutcomeUnknown>().is_none(),
                "an error reply means Redis did not apply the write: {error:?}"
            );
            assert!(matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::RedisError(redis_error))
                    if redis_error.code() == Some("WRONGTYPE")
            ));
        }
        Ok(())
    }

    #[tokio::test]
    async fn send_job_test() -> Result<()> {
        let redis_pool = setup_test_redis_pool().await;
        let redis_blocking_pool = setup_test_redis_blocking_pool().await;
        let redis_client = setup_test_redis_client()?;
        let job_queue_config = Arc::new(JobQueueConfig {
            expire_job_result_seconds: 10,
            fetch_interval: 1000,
            channel_capacity: 10000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: 3600,
        });
        // clear queue before test
        redis_pool
            .get()
            .await?
            .del::<'_, String, i64>(RedisJobQueueRepositoryImpl::queue_channel_name(
                RedisJobQueueRepositoryImpl::DEFAULT_CHANNEL_NAME,
                Some(&1),
            ))
            .await?;
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(redis_client, job_queue_config.clone());
        let repo = RedisJobQueueRepositoryImpl {
            job_queue_config,
            redis_pool,
            redis_blocking_pool,
            job_result_pubsub_repository,
        };
        let args = JobqueueAndCodec::serialize_message(&proto::TestArgs {
            args: vec!["test".to_string()],
        })?;
        let job = Job {
            id: None,
            data: Some(JobData {
                worker_id: Some(WorkerId { value: 1 }),
                args,
                uniq_key: Some("test".to_string()),
                enqueue_time: datetime::now_millis(),
                grabbed_until_time: None,
                run_after_time: 0i64,
                retried: 0,
                priority: 1,
                timeout: 1000,
                streaming_type: 0,
                using: None,
                overrides: None,
            }),
            metadata: HashMap::new(),
        };
        let r = repo.enqueue_job(None, &job).await?;
        assert_eq!(r, 1);
        let mut conn = redis_pool.get().await?;
        let res: Vec<Vec<u8>> = conn
            .lrange(
                RedisJobQueueRepositoryImpl::queue_channel_name(
                    RedisJobQueueRepositoryImpl::DEFAULT_CHANNEL_NAME,
                    Some(&1),
                ),
                0,
                -1,
            )
            .await
            .map_err(JobWorkerError::RedisError)?;
        assert_eq!(res.len(), 1);
        Ok(())
    }
    // create test of 'send_result()': store job result with send_result() to redis and get job result value from wait_for_result_data_directly()
    #[tokio::test]
    async fn send_result_test() -> Result<()> {
        let redis_pool = setup_test_redis_pool().await;
        let redis_blocking_pool = setup_test_redis_blocking_pool().await;
        let redis_client = setup_test_redis_client()?;
        let job_queue_config = Arc::new(JobQueueConfig {
            expire_job_result_seconds: 10,
            fetch_interval: 1000,
            channel_capacity: 10000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: 3600,
        });
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(redis_client, job_queue_config.clone());
        let repo = RedisJobQueueRepositoryImpl {
            job_queue_config,
            redis_pool,
            redis_blocking_pool,
            job_result_pubsub_repository,
        };
        let job_result_id = JobResultId { value: 111 };
        let job_id = JobId { value: 1 };
        let job_result_data = JobResultData {
            job_id: Some(job_id),
            status: ResultStatus::Success as i32,
            output: Some(ResultOutput {
                items: "test".as_bytes().to_owned(),
            }),
            timeout: 2000,
            enqueue_time: datetime::now_millis() - 10000,
            run_after_time: datetime::now_millis() - 10000,
            start_time: datetime::now_millis() - 1000,
            end_time: datetime::now_millis(),
            ..Default::default()
        };
        // let r = repo.send_result_direct(job_result_data.clone()).await?;
        // assert!(r);
        // let res = repo.wait_for_result_data_for_response(&job_id).await?;
        let r = repo
            .enqueue_result_direct(&job_result_id, &job_result_data)
            .await?;
        assert!(r);
        let res = repo
            .wait_for_result_queue_for_response(&job_id, None, false)
            .await?;
        assert_eq!(res.0.data.unwrap(), job_result_data);
        assert!(res.1.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn result_wait_cancellation_releases_redis_block_and_preserves_results() -> Result<()> {
        let url = std::env::var("TEST_REDIS_URL")
            .unwrap_or_else(|_| "redis://127.0.0.1:6379".to_string());
        let client = redis::Client::open(url.clone())?;
        let redis_pool = setup_wait_test_pool(url.clone(), false, 2_000).await?;
        let redis_blocking_pool = setup_wait_test_pool(url, true, 2_000).await?;
        let job_queue_config = Arc::new(JobQueueConfig {
            expire_job_result_seconds: 10,
            fetch_interval: 1000,
            channel_capacity: 10000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: 3600,
        });
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(client.clone(), job_queue_config.clone());
        let repo = Arc::new(RedisJobQueueRepositoryImpl {
            job_queue_config,
            redis_pool,
            redis_blocking_pool,
            job_result_pubsub_repository,
        });
        let baseline = blocked_blpop_count(&client).await?;
        let mut next_job_id = 7_400_000_000_000_000_000_i64
            + (command_utils::util::datetime::now_millis() % 100_000_000);

        for _ in 0..3 {
            let job_id = JobId { value: next_job_id };
            next_job_id += 1;
            let repo_for_wait = repo.clone();
            let waiter = tokio::spawn(async move {
                repo_for_wait
                    .wait_for_result_queue_for_response(&job_id, None, false)
                    .await
            });

            wait_for_blocked_blpop_count(&client, baseline + 1).await?;
            waiter.abort();
            assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
            wait_for_blocked_blpop_count(&client, baseline).await?;

            let mut pooled_connection = redis_blocking_pool.get().await?;
            let pong: String =
                tokio::time::timeout(Duration::from_secs(2), pooled_connection.ping()).await??;
            assert_eq!(pong, "PONG");
            drop(pooled_connection);

            // Once the abandoned BLPOP is gone, a later result for the same job must
            // remain available rather than being consumed by the canceled waiter.
            let late_data = JobResultData {
                job_id: Some(job_id),
                status: ResultStatus::Success as i32,
                ..Default::default()
            };
            repo.enqueue_result_direct(
                &JobResultId {
                    value: job_id.value,
                },
                &late_data,
            )
            .await?;
            let mut connection = client.get_multiplexed_async_connection().await?;
            let queued: usize = connection
                .llen(RedisJobQueueRepositoryImpl::result_queue_name(&job_id))
                .await?;
            assert_eq!(
                queued, 1,
                "the canceled waiter must not consume a later result"
            );
            let (late_result, stream) = tokio::time::timeout(
                Duration::from_secs(2),
                repo.wait_for_result_queue_for_response(&job_id, None, false),
            )
            .await??;
            assert_eq!(late_result.data, Some(late_data));
            assert!(stream.is_none());
        }

        let first_waiter_job_id = JobId { value: next_job_id };
        next_job_id += 1;
        let first_repo = repo.clone();
        let first_waiter = tokio::spawn(async move {
            first_repo
                .wait_for_result_queue_for_response(&first_waiter_job_id, None, false)
                .await
        });
        wait_for_blocked_blpop_count(&client, baseline + 1).await?;

        let second_waiter_job_id = JobId { value: next_job_id };
        next_job_id += 1;
        let second_repo = repo.clone();
        let second_waiter = tokio::spawn(async move {
            second_repo
                .wait_for_result_queue_for_response(&second_waiter_job_id, None, false)
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(blocked_blpop_count(&client).await?, baseline + 1);

        first_waiter.abort();
        assert!(first_waiter.await.is_err_and(|error| error.is_cancelled()));
        wait_for_blocked_blpop_count(&client, baseline + 1).await?;
        second_waiter.abort();
        assert!(second_waiter.await.is_err_and(|error| error.is_cancelled()));
        wait_for_blocked_blpop_count(&client, baseline).await?;

        let result_job_id = JobId { value: next_job_id };
        next_job_id += 1;
        let repo_for_wait = repo.clone();
        let waiter = tokio::spawn(async move {
            repo_for_wait
                .wait_for_result_queue_for_response(&result_job_id, None, false)
                .await
        });
        wait_for_blocked_blpop_count(&client, baseline + 1).await?;

        let expected_data = JobResultData {
            job_id: Some(result_job_id),
            status: ResultStatus::Success as i32,
            output: Some(ResultOutput {
                items: b"result after cancellation".to_vec(),
            }),
            ..Default::default()
        };
        repo.enqueue_result_direct(
            &JobResultId {
                value: result_job_id.value,
            },
            &expected_data,
        )
        .await?;
        let (result, stream) = tokio::time::timeout(Duration::from_secs(3), waiter).await???;
        assert_eq!(result.data, Some(expected_data));
        assert!(stream.is_none());

        wait_for_blocked_blpop_count(&client, baseline).await?;
        let timeout_job_id = JobId { value: next_job_id };
        let timeout_result = repo
            .wait_for_result_queue_for_response(&timeout_job_id, Some(1_000), false)
            .await;
        let timeout_error = match timeout_result {
            Err(error) => error,
            Ok(_) => panic!("result wait should time out"),
        };
        assert!(timeout_error.to_string().contains("timeout"));
        wait_for_blocked_blpop_count(&client, baseline).await?;

        Ok(())
    }

    #[tokio::test]
    async fn test_job_cancellation_protobuf_pubsub() -> Result<()> {
        use super::super::JobQueueCancellationRepository;
        use futures::future::BoxFuture;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let redis_pool = setup_test_redis_pool().await;
        let redis_blocking_pool = setup_test_redis_blocking_pool().await;
        let redis_client = setup_test_redis_client()?;
        let job_queue_config = Arc::new(JobQueueConfig {
            expire_job_result_seconds: 10,
            fetch_interval: 1000,
            channel_capacity: 10000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: 3600,
        });
        let job_result_pubsub_repository =
            RedisJobResultPubSubRepositoryImpl::new(redis_client, job_queue_config.clone());
        let repo = Arc::new(super::RedisJobQueueRepositoryImpl {
            job_queue_config,
            redis_pool,
            redis_blocking_pool,
            job_result_pubsub_repository,
        });

        // Test job ID
        let test_job_id = JobId { value: 67891 };

        // Set up receiver to capture the cancellation message
        let received_job_ids = Arc::new(Mutex::new(Vec::new()));
        let received_job_ids_clone = received_job_ids.clone();

        let callback: Box<dyn Fn(JobId) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static> =
            Box::new(move |job_id: JobId| {
                let received_job_ids = received_job_ids_clone.clone();
                Box::pin(async move {
                    received_job_ids.lock().await.push(job_id);
                    Ok(())
                }) as BoxFuture<'static, Result<()>>
            });

        let (tx, rx) = tokio::sync::oneshot::channel();
        // Start subscription (spawn to avoid blocking)
        let repo_clone = repo.clone();
        let subscription_handle = tokio::spawn(async move {
            repo_clone
                .subscribe_job_cancellation_with_timeout(callback, 1000, rx)
                .await
        });

        // Small delay to ensure subscription is active
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        // Broadcast cancellation
        repo.broadcast_job_cancellation(&test_job_id).await?;

        // Wait for message to be processed
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        let received = received_job_ids.lock().await;
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].value, test_job_id.value);

        // Cleanup: stop subscription
        let _ = tx.send(());
        let _ = subscription_handle.await;

        tracing::info!(
            "Successfully sent and received JobId via protobuf in Redis Pub/Sub cancellation"
        );
        Ok(())
    }
}
