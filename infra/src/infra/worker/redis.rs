use super::event::UseWorkerPublish;
use super::temp::{TempWorkerEntry, TempWorkerRecord};
use crate::infra::job::rows::UseJobqueueAndCodec;
use anyhow::Result;
use async_trait::async_trait;
use debug_stub_derive::DebugStub;
use infra_utils::infra::redis::{RedisPool, UseRedisClient, UseRedisPool};
use jobworkerp_base::{codec::UseProstCodec, error::JobWorkerError};
use proto::jobworkerp::data::{Worker, WorkerId};
use redis::AsyncCommands;
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

/// Records the start of a temp worker's job only while the temp worker exists.
static MARK_TEMP_STARTED: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then return 0 end
redis.call('HSET', KEYS[2], ARGV[1], ARGV[2])
return 1
"#,
    )
});

/// Worker records in Redis.
///
/// Persistent workers (stored in the RDB) are cached one by one under their
/// own keys, each with its own expiry, so a stale value written while the
/// worker was being changed ends by the expiry. Temporary workers have no RDB
/// record: they live only in one hash without expiry, so that a long job can
/// still find its worker, and are removed by `delete_temp` (after their job,
/// or by the reaper for the ones left behind). The start time of their job is
/// written later by the worker, so it is kept in a second hash.
#[async_trait]
pub trait RedisWorkerRepository: UseRedisPool + UseWorkerPublish + Sync + 'static
where
    Self: Send + 'static,
{
    const BY_ID_KEY_PREFIX: &'static str = "WORKER_BY_ID:";
    const BY_NAME_KEY_PREFIX: &'static str = "WORKER_BY_NAME:";
    // Not TEMP_WORKER_BY_ID, which held plain `Worker` values: a key of its own
    // keeps the two formats from being read as each other.
    const TEMP_KEY: &'static str = "TEMP_WORKER_RECORD_BY_ID";
    const TEMP_STARTED_KEY: &'static str = "TEMP_WORKER_STARTED_AT";

    fn expire_sec(&self) -> Option<usize>;

    fn by_id_key(id: &WorkerId) -> String {
        format!("{}{}", Self::BY_ID_KEY_PREFIX, id.value)
    }

    fn by_name_key(name: &str) -> String {
        format!("{}{}", Self::BY_NAME_KEY_PREFIX, name)
    }

    /// Cache a persistent worker under its id and its name.
    async fn cache(&self, worker: &Worker) -> Result<()> {
        self.cache_all(std::slice::from_ref(worker)).await
    }

    /// Cache persistent workers under their ids and names in one round trip.
    async fn cache_all(&self, workers: &[Worker]) -> Result<()> {
        let mut pipe = redis::pipe();
        for worker in workers {
            let (Some(id), Some(data)) = (worker.id.as_ref(), worker.data.as_ref()) else {
                continue;
            };
            let value = Self::serialize_message(worker)?;
            for key in [Self::by_id_key(id), Self::by_name_key(&data.name)] {
                match self.expire_sec() {
                    Some(ex) => pipe.set_ex(key, &value, ex as u64).ignore(),
                    None => pipe.set(key, &value).ignore(),
                };
            }
        }
        pipe.query_async::<()>(&mut *self.redis_pool().get().await?)
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }

    async fn find_cached(&self, id: &WorkerId) -> Result<Option<Worker>> {
        self.get_worker(Self::by_id_key(id)).await
    }

    async fn find_cached_by_name(&self, name: &str) -> Result<Option<Worker>> {
        self.get_worker(Self::by_name_key(name)).await
    }

    /// Drop the cache of persistent workers: their ids and every given name
    /// (the old and the new one when a worker was renamed).
    async fn uncache(&self, ids: &[WorkerId], names: &[&str]) -> Result<()> {
        let keys: Vec<String> = ids
            .iter()
            .map(Self::by_id_key)
            .chain(names.iter().map(|n| Self::by_name_key(n)))
            .collect();
        if keys.is_empty() {
            return Ok(());
        }
        self.redis_pool()
            .get()
            .await?
            .del::<_, ()>(keys)
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }

    async fn upsert_temp(&self, record: &TempWorkerRecord) -> Result<()> {
        let Some(id) = record.worker_id() else {
            return Ok(());
        };
        self.redis_pool()
            .get()
            .await?
            .hset::<_, _, _, ()>(Self::TEMP_KEY, id.value, Self::serialize_message(record)?)
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }

    async fn find_temp(&self, id: &WorkerId) -> Result<Option<Worker>> {
        let res: Option<Vec<u8>> = self
            .redis_pool()
            .get()
            .await?
            .hget(Self::TEMP_KEY, id.value)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(res
            .map(|v| Self::deserialize_message::<TempWorkerRecord>(&v))
            .transpose()?
            .and_then(|record| record.worker))
    }

    async fn find_all_temp(&self) -> Result<Vec<Worker>> {
        Ok(self
            .find_all_temp_records()
            .await?
            .into_values()
            .filter_map(|record| record.worker)
            .collect())
    }

    async fn find_all_temp_entries(&self) -> Result<Vec<TempWorkerEntry>> {
        let records = self.find_all_temp_records().await?;
        let started: HashMap<i64, i64> = self
            .redis_pool()
            .get()
            .await?
            .hgetall(Self::TEMP_STARTED_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(records
            .into_iter()
            .map(|(id, record)| TempWorkerEntry {
                record,
                started_at: started.get(&id).copied(),
            })
            .collect())
    }

    async fn find_all_temp_records(&self) -> Result<BTreeMap<i64, TempWorkerRecord>> {
        let tree: BTreeMap<i64, Vec<u8>> = self
            .redis_pool()
            .get()
            .await?
            .hgetall(Self::TEMP_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(tree
            .into_iter()
            .flat_map(|(id, v)| {
                Self::deserialize_message::<TempWorkerRecord>(&v).map(|record| (id, record))
            })
            .collect())
    }

    async fn find_temp_entry(&self, id: &WorkerId) -> Result<Option<TempWorkerEntry>> {
        let (record, started_at): (Option<Vec<u8>>, Option<i64>) = redis::pipe()
            .hget(Self::TEMP_KEY, id.value)
            .hget(Self::TEMP_STARTED_KEY, id.value)
            .query_async(&mut *self.redis_pool().get().await?)
            .await
            .map_err(JobWorkerError::RedisError)?;
        record
            .map(|v| {
                Ok(TempWorkerEntry {
                    record: Self::deserialize_message::<TempWorkerRecord>(&v)?,
                    started_at,
                })
            })
            .transpose()
    }

    /// Record when the job of a temp worker started running. Returns false
    /// (and records nothing) when the temp worker no longer exists.
    async fn mark_temp_started(&self, id: &WorkerId, started_at: i64) -> Result<bool> {
        let applied: i32 = MARK_TEMP_STARTED
            .key(Self::TEMP_KEY)
            .key(Self::TEMP_STARTED_KEY)
            .arg(id.value)
            .arg(started_at)
            .invoke_async(&mut *self.redis_pool().get().await?)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(applied == 1)
    }

    async fn delete_temp(&self, id: &WorkerId) -> Result<bool> {
        let (deleted, _): (i64, i64) = redis::pipe()
            .atomic()
            .hdel(Self::TEMP_KEY, id.value)
            .hdel(Self::TEMP_STARTED_KEY, id.value)
            .query_async(&mut *self.redis_pool().get().await?)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(deleted > 0)
    }

    async fn delete_all_temp(&self) -> Result<()> {
        self.redis_pool()
            .get()
            .await?
            .del::<_, ()>(&[Self::TEMP_KEY, Self::TEMP_STARTED_KEY])
            .await
            .map_err(|e| JobWorkerError::RedisError(e).into())
    }

    async fn get_worker(&self, key: String) -> Result<Option<Worker>> {
        let res: Option<Vec<u8>> = self
            .redis_pool()
            .get()
            .await?
            .get(key)
            .await
            .map_err(JobWorkerError::RedisError)?;
        res.map(|v| Self::deserialize_message::<Worker>(&v))
            .transpose()
    }
}

#[derive(Clone, DebugStub)]
pub struct RedisWorkerRepositoryImpl {
    #[debug_stub = "&`static RedisPool"]
    pub redis_pool: &'static RedisPool,
    pub redis_client: redis::Client, // for pubsub
    pub timeout_sec: Option<usize>,
}

impl RedisWorkerRepositoryImpl {
    pub fn new(
        redis_pool: &'static RedisPool,
        redis_client: redis::Client,
        timeout_sec: Option<usize>,
    ) -> Self {
        Self {
            redis_pool,
            redis_client,
            timeout_sec,
        }
    }
}

impl UseRedisPool for RedisWorkerRepositoryImpl {
    fn redis_pool(&self) -> &'static RedisPool {
        self.redis_pool
    }
}
impl UseRedisClient for RedisWorkerRepositoryImpl {
    fn redis_client(&self) -> &redis::Client {
        &self.redis_client
    }
}

impl UseProstCodec for RedisWorkerRepositoryImpl {}
impl UseJobqueueAndCodec for RedisWorkerRepositoryImpl {}
impl UseWorkerPublish for RedisWorkerRepositoryImpl {}

impl RedisWorkerRepository for RedisWorkerRepositoryImpl {
    fn expire_sec(&self) -> Option<usize> {
        self.timeout_sec
    }
}

pub trait UseRedisWorkerRepository {
    fn redis_worker_repository(&self) -> &RedisWorkerRepositoryImpl;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infra::worker::temp::TempWorkerJob;
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
    use proto::TestRunnerSettings;
    use proto::jobworkerp::data::RetryPolicy;
    use proto::jobworkerp::data::{JobId, QueueType, ResponseType, RunnerId, WorkerData, WorkerId};

    async fn repo(timeout_sec: Option<usize>) -> Result<RedisWorkerRepositoryImpl> {
        Ok(RedisWorkerRepositoryImpl {
            redis_pool: infra_utils::infra::test::setup_test_redis_pool().await,
            redis_client: infra_utils::infra::test::setup_test_redis_client()?,
            timeout_sec,
        })
    }

    fn worker(id: i64, name: &str) -> Result<Worker> {
        Ok(Worker {
            id: Some(WorkerId { value: id }),
            data: Some(WorkerData {
                name: name.to_string(),
                description: "hoge2".to_string(),
                runner_id: Some(RunnerId { value: 2 }),
                runner_settings: ProstMessageCodec::serialize_message(&TestRunnerSettings {
                    name: name.to_string(),
                })?,
                retry_policy: Some(RetryPolicy {
                    r#type: 5,
                    interval: 6,
                    max_interval: 7,
                    max_retry: 8,
                    basis: 9.0,
                }),
                periodic_interval: 11,
                channel: Some("hoge9".to_string()),
                queue_type: QueueType::DbOnly as i32,
                response_type: ResponseType::NoResult as i32,
                store_success: true,
                store_failure: true,
                use_static: false,
                broadcast_results: false,
            }),
        })
    }

    async fn pttl(repo: &RedisWorkerRepositoryImpl, key: String) -> Result<i64> {
        Ok(repo.redis_pool().get().await?.pttl(key).await?)
    }

    #[tokio::test]
    async fn cached_workers_are_found_by_id_and_name_until_uncached() -> Result<()> {
        let repo = repo(Some(10)).await?;
        let id = WorkerId { value: 9_100_001 };
        repo.uncache(&[id], &["redis_test_a", "redis_test_b"])
            .await?;

        let first = worker(id.value, "redis_test_a")?;
        repo.cache(&first).await?;
        assert_eq!(repo.find_cached(&id).await?, Some(first.clone()));
        assert_eq!(repo.find_cached_by_name("redis_test_a").await?, Some(first));

        // Renamed: the old name is dropped together with the id.
        let renamed = worker(id.value, "redis_test_b")?;
        repo.uncache(&[id], &["redis_test_a"]).await?;
        repo.cache(&renamed).await?;
        assert_eq!(repo.find_cached(&id).await?, Some(renamed.clone()));
        assert_eq!(repo.find_cached_by_name("redis_test_a").await?, None);

        repo.uncache(&[id], &["redis_test_b"]).await?;
        assert_eq!(repo.find_cached(&id).await?, None);
        assert_eq!(repo.find_cached_by_name("redis_test_b").await?, None);
        Ok(())
    }

    // Each cached worker expires on its own: caching other workers must not
    // extend it, so a stale value written during a change ends by its expiry.
    #[tokio::test]
    async fn caching_other_workers_does_not_extend_an_expiry() -> Result<()> {
        let repo = repo(Some(30)).await?;
        let first = worker(9_100_011, "redis_test_ttl_first")?;
        repo.cache(&first).await?;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        for i in 0..3 {
            repo.cache(&worker(9_100_012 + i, &format!("redis_test_ttl_{i}"))?)
                .await?;
        }
        let remaining = pttl(
            &repo,
            RedisWorkerRepositoryImpl::by_id_key(&WorkerId { value: 9_100_011 }),
        )
        .await?;
        assert!((1..30_000).contains(&remaining), "pttl={remaining}");
        Ok(())
    }

    // Redis removes the keys at their expiry; waiting for it would only test
    // Redis, so the expiry set on both keys is checked instead.
    #[tokio::test]
    async fn a_stale_cached_worker_ends_by_its_expiry() -> Result<()> {
        let repo = repo(Some(10)).await?;
        let id = WorkerId { value: 9_100_021 };
        repo.cache(&worker(id.value, "redis_test_stale")?).await?;
        assert!(repo.find_cached(&id).await?.is_some());
        for key in [
            RedisWorkerRepositoryImpl::by_id_key(&id),
            RedisWorkerRepositoryImpl::by_name_key("redis_test_stale"),
        ] {
            let remaining = pttl(&repo, key.clone()).await?;
            assert!((1..=10_000).contains(&remaining), "{key}: pttl={remaining}");
        }
        repo.uncache(&[id], &["redis_test_stale"]).await?;
        Ok(())
    }

    #[tokio::test]
    async fn cached_workers_without_an_expiry_are_kept() -> Result<()> {
        let repo = repo(None).await?;
        let id = WorkerId { value: 9_100_022 };
        repo.cache(&worker(id.value, "redis_test_no_expiry")?)
            .await?;
        let remaining = pttl(&repo, RedisWorkerRepositoryImpl::by_id_key(&id)).await;
        repo.uncache(&[id], &["redis_test_no_expiry"]).await?;
        assert_eq!(remaining?, -1, "no expiry");
        Ok(())
    }

    fn temp_record(id: i64, name: &str) -> Result<TempWorkerRecord> {
        Ok(TempWorkerRecord::new(
            worker(id, name)?,
            TempWorkerJob {
                job_id: JobId { value: id + 1 },
                timeout: 30_000,
                streaming: true,
            },
            1_700_000_000_000,
        ))
    }

    fn entry_of(entries: &[TempWorkerEntry], id: &WorkerId) -> Option<TempWorkerEntry> {
        entries
            .iter()
            .find(|e| e.record.worker_id().as_ref() == Some(id))
            .cloned()
    }

    #[tokio::test]
    async fn temp_workers_have_no_expiry_and_are_kept_apart() -> Result<()> {
        let repo = repo(Some(10)).await?;
        let record = temp_record(9_100_031, "__redis_test_temp")?;
        let temp = record.worker.clone().unwrap();
        let id = temp.id.unwrap();
        repo.upsert_temp(&record).await?;
        assert_eq!(repo.find_temp(&id).await?, Some(temp.clone()));
        assert!(repo.find_all_temp().await?.contains(&temp));
        // Not a cached persistent worker.
        assert_eq!(repo.find_cached(&id).await?, None);
        assert_eq!(
            pttl(&repo, RedisWorkerRepositoryImpl::TEMP_KEY.to_string()).await?,
            -1
        );

        assert!(repo.delete_temp(&id).await?);
        assert_eq!(repo.find_temp(&id).await?, None);
        assert!(!repo.delete_temp(&id).await?);
        Ok(())
    }

    #[tokio::test]
    async fn temp_worker_entries_carry_their_job_and_start_time() -> Result<()> {
        let repo = repo(Some(10)).await?;
        let record = temp_record(9_100_041, "__redis_test_entry")?;
        let id = record.worker.as_ref().unwrap().id.unwrap();
        repo.delete_temp(&id).await?;
        repo.upsert_temp(&record).await?;

        let entry = entry_of(&repo.find_all_temp_entries().await?, &id).unwrap();
        assert_eq!(entry.record, record);
        assert_eq!(entry.started_at, None);

        // Written when the job starts, and again when a retry starts.
        assert!(repo.mark_temp_started(&id, 1_700_000_001_000).await?);
        assert!(repo.mark_temp_started(&id, 1_700_000_002_000).await?);
        let entry = entry_of(&repo.find_all_temp_entries().await?, &id).unwrap();
        assert_eq!(entry.started_at, Some(1_700_000_002_000));

        assert!(repo.delete_temp(&id).await?);
        assert_eq!(entry_of(&repo.find_all_temp_entries().await?, &id), None);
        let started: Option<i64> = repo
            .redis_pool()
            .get()
            .await?
            .hget(RedisWorkerRepositoryImpl::TEMP_STARTED_KEY, id.value)
            .await?;
        assert_eq!(started, None, "the start time is removed with the record");
        Ok(())
    }

    // A job may start after its temp worker was reaped; the start time must
    // not outlive the record, since nothing else would ever remove it.
    #[tokio::test]
    async fn a_start_is_not_recorded_for_a_removed_temp_worker() -> Result<()> {
        let repo = repo(Some(10)).await?;
        let id = WorkerId { value: 9_100_051 };
        repo.delete_temp(&id).await?;
        assert!(!repo.mark_temp_started(&id, 1_700_000_001_000).await?);
        let started: Option<i64> = repo
            .redis_pool()
            .get()
            .await?
            .hget(RedisWorkerRepositoryImpl::TEMP_STARTED_KEY, id.value)
            .await?;
        assert_eq!(started, None);
        Ok(())
    }
}
