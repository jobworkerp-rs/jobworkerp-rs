pub mod event;
pub mod feed;
pub mod function_set;
pub mod job;
pub mod job_result;
pub mod module;
pub mod resource;
pub mod runner;
#[cfg(any(test, feature = "test-utils"))]
pub mod test_redis_proxy;
pub mod worker;
pub mod worker_instance;

use anyhow::Result;
use command_utils::util::{
    datetime,
    id_generator::{self, IDGenerator, MockIdGenerator},
};
use debug_stub_derive::DebugStub;
use infra_utils::infra::{rdb::RdbConfig, redis::RedisConfig};
use jobworkerp_base::{error::JobWorkerError, job_status_config::JobStatusConfig};
use proto::jobworkerp::data::{Job, JobData};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use self::resource::{load_db_config_from_env, load_redis_config_from_env};

#[derive(Clone, DebugStub)]
pub struct IdGeneratorWrapper {
    #[debug_stub = "IDGenerator"]
    id_generator: Arc<Mutex<IDGenerator>>,
}

impl IdGeneratorWrapper {
    pub fn new() -> Self {
        IdGeneratorWrapper {
            id_generator: Arc::new(Mutex::new(id_generator::new_generator_by_ip())),
        }
    }
    // for test
    pub fn new_mock() -> Self {
        IdGeneratorWrapper {
            id_generator: Arc::new(Mutex::new(IDGenerator::Mock(MockIdGenerator::new()))),
        }
    }
    // thread safe
    pub fn generate_id(&self) -> Result<i64> {
        self.id_generator
            .lock()
            .map_err(|e| JobWorkerError::GenerateIdError(e.to_string()).into())
            .and_then(|mut g| g.generate())
    }
    pub fn get_id_generator(&mut self) -> Arc<Mutex<IDGenerator>> {
        self.id_generator.clone()
    }
}

impl Default for IdGeneratorWrapper {
    fn default() -> Self {
        Self::new()
    }
}

pub trait UseIdGenerator {
    fn id_generator(&self) -> &IdGeneratorWrapper;
}

#[derive(Deserialize, Clone, Debug)]
pub struct JobQueueConfig {
    /// Seconds to retain completed Direct or ListenAfter job results.
    /// Active result subscriptions are not bounded by this retention period.
    pub expire_job_result_seconds: u32,
    /// msec for periodic or run_after job
    pub fetch_interval: u32,
    /// max number of messages each in-memory channel can hold (use Standalone mode only)
    #[serde(alias = "channel_buffer_size", default = "default_channel_capacity")]
    pub channel_capacity: usize,
    /// capacity for pubsub broadcast channels (result notification), kept small
    /// since each channel typically sends only one message
    #[serde(default = "default_pubsub_channel_capacity")]
    pub pubsub_channel_capacity: usize,
    /// max number of named channels the stretto cache can hold (Standalone mode only).
    /// Limits concurrent broadcast/mpmc channels (e.g., simultaneous DIRECT response
    /// jobs waiting for results). When exceeded, stretto may evict older channels.
    #[serde(default = "default_max_channels")]
    pub max_channels: usize,
    /// capacity for the cancellation broadcast channel (Standalone mode only).
    /// Must be large enough to buffer cancel signals until all workers consume them.
    #[serde(default = "default_cancel_channel_capacity")]
    pub cancel_channel_capacity: usize,
    /// Seconds to keep the client-streaming input of a job: input sent before
    /// the runner registers, and the closed mark that rejects input arriving
    /// after the feed ended. Use `feed_retention()`.
    #[serde(
        default = "default_feed_retention_seconds",
        deserialize_with = "deserialize_feed_retention_seconds"
    )]
    pub feed_retention_seconds: u64,
}

fn default_channel_capacity() -> usize {
    10_000
}

fn default_pubsub_channel_capacity() -> usize {
    128
}

fn default_max_channels() -> usize {
    10_000
}

fn default_cancel_channel_capacity() -> usize {
    1_000
}

/// Default of `JobQueueConfig.feed_retention_seconds`.
pub const DEFAULT_FEED_RETENTION_SECONDS: u64 = 3600;

fn default_feed_retention_seconds() -> u64 {
    DEFAULT_FEED_RETENTION_SECONDS
}

/// Upper bound of the feed retention: Redis rejects an EXPIRE whose deadline
/// overflows, and a year is far beyond any wait for a runner to start.
pub const MAX_FEED_RETENTION_SECONDS: u64 = 365 * 24 * 60 * 60;

/// Out-of-range values are replaced instead of failing the load: the job
/// queue config is loaded with `unwrap_or_default`, which would silently reset
/// every field. 0 would drop the input at once (a Redis EXPIRE of 0 deletes
/// the key).
fn deserialize_feed_retention_seconds<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let seconds = <u64 as Deserialize>::deserialize(deserializer)?;
    if seconds == 0 {
        tracing::warn!(
            "JOB_QUEUE_FEED_RETENTION_SECONDS must be positive; using {}",
            DEFAULT_FEED_RETENTION_SECONDS
        );
        return Ok(DEFAULT_FEED_RETENTION_SECONDS);
    }
    if seconds > MAX_FEED_RETENTION_SECONDS {
        tracing::warn!(
            "JOB_QUEUE_FEED_RETENTION_SECONDS exceeds the maximum; using {MAX_FEED_RETENTION_SECONDS}"
        );
        return Ok(MAX_FEED_RETENTION_SECONDS);
    }
    Ok(seconds)
}

impl Default for JobQueueConfig {
    fn default() -> Self {
        tracing::info!("Use default JobQueueConfig.");
        Self {
            expire_job_result_seconds: 24 * 60 * 60, // 1day
            fetch_interval: 1000,                    // 1sec
            channel_capacity: 10_000,
            pubsub_channel_capacity: 128,
            max_channels: 10_000,
            cancel_channel_capacity: 1_000,
            feed_retention_seconds: default_feed_retention_seconds(),
        }
    }
}

impl JobQueueConfig {
    pub fn feed_retention(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.feed_retention_seconds)
    }
}

pub fn load_job_queue_config_from_env() -> Result<JobQueueConfig> {
    envy::prefixed("JOB_QUEUE_")
        .from_env::<JobQueueConfig>()
        .map_err(|e| {
            JobWorkerError::RuntimeError(format!("cannot read redis config from env: {e:?}")).into()
        })
}

/// Safety buffer added to job timeout for TTL (5 minutes in milliseconds)
const JOB_TTL_SAFETY_BUFFER_MS: u64 = 300_000;

pub trait UseJobQueueConfig {
    fn job_queue_config(&self) -> &JobQueueConfig;

    // determine not enqueue immediately
    fn is_run_after_job_data(&self, data: &JobData) -> bool {
        data.run_after_time > datetime::now_millis() + self.job_queue_config().fetch_interval as i64
    }
    fn is_run_after_job(&self, job: &Job) -> bool {
        job.data
            .as_ref()
            .map(|d| self.is_run_after_job_data(d))
            .unwrap_or(false)
    }

    /// Calculate TTL for job cache/Redis storage.
    /// For timeout=0 (unlimited), uses `expire_job_result_seconds` from config as max TTL.
    /// If `expire_job_result_seconds` is also 0, returns None (no expiration).
    /// For other timeouts, adds a 5-minute safety buffer.
    fn calculate_job_ttl(&self, timeout_ms: u64) -> Option<Duration> {
        if timeout_ms == 0 {
            let expire_seconds = self.job_queue_config().expire_job_result_seconds;
            if expire_seconds == 0 {
                None
            } else {
                Some(Duration::from_secs(expire_seconds as u64))
            }
        } else {
            Some(Duration::from_millis(timeout_ms + JOB_TTL_SAFETY_BUFFER_MS))
        }
    }
}

pub struct InfraConfigModule {
    pub redis_config: Option<RedisConfig>,
    pub rdb_config: Option<RdbConfig>,
    pub job_queue_config: Arc<JobQueueConfig>,
    pub job_status_config: Arc<JobStatusConfig>,
}

impl InfraConfigModule {
    pub fn new_by_env() -> Self {
        Self {
            redis_config: load_redis_config_from_env().ok(),
            rdb_config: load_db_config_from_env().ok(),
            job_queue_config: Arc::new(load_job_queue_config_from_env().unwrap()),
            job_status_config: Arc::new(JobStatusConfig::from_env()),
        }
    }
}
// using from other test
#[cfg(any(test, feature = "test-utils"))]
pub mod test {
    use super::{InfraConfigModule, JobQueueConfig};
    use once_cell::sync::Lazy;
    use std::sync::Arc;

    /// Database settings for a jobworkerp binary that a test starts as a child
    /// process. The child is built with the features of the test, so a
    /// `mysql` build has to use the test MySQL, whose schema is prepared here
    /// first. With SQLite the child creates its own file and needs nothing.
    pub async fn rdb_env_for_child_process() -> Vec<(&'static str, String)> {
        #[cfg(feature = "mysql")]
        {
            use infra_utils::infra::rdb::RdbConfigTrait;
            use infra_utils::infra::test::{MYSQL_CONFIG, setup_test_rdb_from};
            setup_test_rdb_from(concat!(env!("CARGO_MANIFEST_DIR"), "/sql/migrations/mysql")).await;
            vec![("MYSQL_URL", MYSQL_CONFIG.rdb_url())]
        }
        #[cfg(not(feature = "mysql"))]
        {
            Vec::new()
        }
    }

    pub static JOB_QUEUE_CONFIG: Lazy<JobQueueConfig> = Lazy::new(|| JobQueueConfig {
        expire_job_result_seconds: 60,
        fetch_interval: 1000,
        channel_capacity: 10_000,
        pubsub_channel_capacity: 128,
        max_channels: 10_000,
        cancel_channel_capacity: 1_000,
        feed_retention_seconds: 3600,
    });

    #[cfg(feature = "mysql")]
    pub fn new_for_test_config_rdb() -> InfraConfigModule {
        use infra_utils::infra::test::{MYSQL_CONFIG, REDIS_CONFIG};
        use jobworkerp_base::JOB_STATUS_CONFIG;

        InfraConfigModule {
            rdb_config: Some(MYSQL_CONFIG.clone()),
            redis_config: Some(REDIS_CONFIG.clone()),
            job_queue_config: Arc::new(JOB_QUEUE_CONFIG.clone()),
            job_status_config: Arc::new(JOB_STATUS_CONFIG.clone()),
        }
    }
    #[cfg(not(feature = "mysql"))]
    pub fn new_for_test_config_rdb() -> InfraConfigModule {
        use infra_utils::infra::test::{REDIS_CONFIG, SQLITE_CONFIG};
        use jobworkerp_base::JOB_STATUS_CONFIG;

        // Disable WAL for tests to ensure cross-process visibility
        // SAFETY: called in test setup before spawning threads
        unsafe { std::env::set_var("SQLITE_DISABLE_WAL", "1") };

        InfraConfigModule {
            rdb_config: Some(SQLITE_CONFIG.clone()),
            redis_config: Some(REDIS_CONFIG.clone()),
            job_queue_config: Arc::new(JOB_QUEUE_CONFIG.clone()),
            job_status_config: Arc::new(JOB_STATUS_CONFIG.clone()),
        }
    }
}

#[cfg(test)]
mod job_queue_config_tests {
    use super::{JobQueueConfig, MAX_FEED_RETENTION_SECONDS};
    use std::time::Duration;

    /// Loads the config from the required variables plus `vars`.
    fn from_env(vars: &[(&str, &str)]) -> JobQueueConfig {
        let vars = REQUIRED
            .iter()
            .chain(vars)
            .map(|(k, v)| (k.to_string(), v.to_string()));
        envy::prefixed("JOB_QUEUE_")
            .from_iter::<_, JobQueueConfig>(vars)
            .unwrap()
    }

    const REQUIRED: [(&str, &str); 2] = [
        ("JOB_QUEUE_EXPIRE_JOB_RESULT_SECONDS", "60"),
        ("JOB_QUEUE_FETCH_INTERVAL", "1000"),
    ];

    #[test]
    fn feed_retention_defaults_to_an_hour() {
        assert_eq!(from_env(&[]).feed_retention(), Duration::from_secs(3600));
        assert_eq!(
            JobQueueConfig::default().feed_retention(),
            Duration::from_secs(3600)
        );
    }

    #[test]
    fn feed_retention_reads_the_env_and_replaces_zero_with_the_default() {
        let config = from_env(&[("JOB_QUEUE_FEED_RETENTION_SECONDS", "120")]);
        assert_eq!(config.feed_retention(), Duration::from_secs(120));

        let zero = from_env(&[("JOB_QUEUE_FEED_RETENTION_SECONDS", "0")]);
        assert_eq!(zero.feed_retention(), Duration::from_secs(3600));
    }

    #[test]
    fn feed_retention_is_capped_at_a_year() {
        assert_eq!(MAX_FEED_RETENTION_SECONDS, 365 * 24 * 60 * 60);
        for seconds in [
            MAX_FEED_RETENTION_SECONDS,
            MAX_FEED_RETENTION_SECONDS + 1,
            u64::MAX,
        ] {
            let config = from_env(&[("JOB_QUEUE_FEED_RETENTION_SECONDS", &seconds.to_string())]);
            assert_eq!(
                config.feed_retention(),
                Duration::from_secs(MAX_FEED_RETENTION_SECONDS),
                "{seconds}"
            );
        }
    }

    #[test]
    fn the_removed_dispatch_timeout_is_ignored() {
        let config = from_env(&[("JOB_QUEUE_FEED_DISPATCH_TIMEOUT", "5000")]);
        assert_eq!(config.feed_retention(), Duration::from_secs(3600));
    }
}
