use anyhow::Result;
use async_trait::async_trait;
use infra_utils::infra::redis::RedisPool;
use jobworkerp_base::error::JobWorkerError;
use prost::Message;
use proto::jobworkerp::data::{HostStatus, WorkerInstance, WorkerInstanceData, WorkerInstanceId};
use redis::{AsyncCommands, cmd};
use std::collections::BTreeMap;
use std::io::Cursor;

use super::{ExpiredWorkerInstance, WorkerInstanceRecoveryRepository, WorkerInstanceRepository};

/// Redis-based implementation for Scalable configuration
///
/// # Behavior in Scalable Configuration
/// - Heartbeat updates `last_heartbeat` for active state tracking
/// - `find_all_active()` filters instances by heartbeat timeout
/// - `delete_expired()` removes instances with old heartbeats
/// - Handles crashed worker detection via heartbeat timeout
#[derive(Clone, Debug)]
pub struct RedisWorkerInstanceRepository {
    redis_pool: &'static RedisPool,
}

impl RedisWorkerInstanceRepository {
    // Registry keys are intentionally not backward-compatible with the legacy
    // WORKER_INSTANCE hash because worker instances are deployed atomically.
    const REGISTRY_KEY: &'static str = "WORKER_INSTANCE_REGISTRY:{worker-instance}";
    const HEARTBEAT_KEY: &'static str = "WORKER_INSTANCE_HEARTBEAT:{worker-instance}";
    // Host status changes with every heartbeat, while recovery compares the
    // registry record byte for byte, so the status cannot live in the record.
    const STATUS_KEY: &'static str = "WORKER_INSTANCE_STATUS:{worker-instance}";

    fn recovery_lock_key(id: i64) -> String {
        format!("WORKER_INSTANCE_RECOVERY_LOCK:{{worker-instance}}:{id}")
    }

    pub fn new(redis_pool: &'static RedisPool) -> Self {
        Self { redis_pool }
    }

    fn serialize(instance: &WorkerInstance) -> Result<Vec<u8>> {
        let mut buf = Vec::with_capacity(instance.encoded_len());
        instance
            .encode(&mut buf)
            .map_err(|e| anyhow::anyhow!("encode error: {}", e))?;
        Ok(buf)
    }

    fn deserialize(buf: &[u8]) -> Result<WorkerInstance> {
        WorkerInstance::decode(&mut Cursor::new(buf))
            .map_err(|e| anyhow::anyhow!("decode error: {}", e))
    }

    async fn heartbeat_value(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .redis_pool
            .get()
            .await?
            .hget(Self::HEARTBEAT_KEY, id)
            .await
            .map_err(JobWorkerError::RedisError)?)
    }

    async fn redis_now_millis(&self) -> Result<i64> {
        let mut connection = self.redis_pool.get().await?;
        let (seconds, microseconds): (i64, i64) = cmd("TIME")
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(seconds * 1000 + microseconds / 1000)
    }

    fn with_heartbeat(mut instance: WorkerInstance, heartbeat: Option<i64>) -> WorkerInstance {
        if let (Some(data), Some(heartbeat)) = (instance.data.as_mut(), heartbeat) {
            data.last_heartbeat = heartbeat;
        }
        instance
    }

    async fn status_value(&self, id: i64) -> Result<Option<Vec<u8>>> {
        Ok(self
            .redis_pool
            .get()
            .await?
            .hget(Self::STATUS_KEY, id)
            .await
            .map_err(JobWorkerError::RedisError)?)
    }

    /// A status that cannot be decoded is dropped rather than failing the
    /// read: it only describes load and is replaced by the next heartbeat.
    fn with_status(mut instance: WorkerInstance, status: Option<&[u8]>) -> WorkerInstance {
        if let (Some(data), Some(buf)) = (instance.data.as_mut(), status) {
            match HostStatus::decode(buf) {
                Ok(status) => data.host_status = Some(status),
                Err(e) => tracing::warn!("ignoring an undecodable worker host status: {e}"),
            }
        }
        instance
    }
}

#[async_trait]
impl WorkerInstanceRepository for RedisWorkerInstanceRepository {
    async fn upsert(&self, id: &WorkerInstanceId, data: &WorkerInstanceData) -> Result<bool> {
        let instance = WorkerInstance {
            id: Some(*id),
            data: Some(data.clone()),
        };

        let script = r#"
            if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 1 then return 0 end
            if redis.call('EXISTS', KEYS[3]) == 1 then return -1 end
            local time = redis.call('TIME')
            local now = time[1] * 1000 + math.floor(time[2] / 1000)
            redis.call('HSET', KEYS[1], ARGV[1], ARGV[2])
            redis.call('HSET', KEYS[2], ARGV[1], now)
            -- A new record starts without a status: one left by an earlier
            -- registration under the same ID describes a different process.
            redis.call('HDEL', KEYS[4], ARGV[1])
            return 1
        "#;
        let mut connection = self.redis_pool.get().await?;
        let result: i64 = cmd("EVAL")
            .arg(script)
            .arg(4)
            .arg(Self::REGISTRY_KEY)
            .arg(Self::HEARTBEAT_KEY)
            .arg(Self::recovery_lock_key(id.value))
            .arg(Self::STATUS_KEY)
            .arg(id.value)
            .arg(Self::serialize(&instance)?)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        if result == -1 {
            return Err(anyhow::anyhow!(
                "worker instance is protected by a recovery lock: {}",
                id.value
            ));
        }

        tracing::debug!(
            "upsert worker instance to redis: id={}, result={}",
            id.value,
            result
        );
        Ok(result == 0)
    }

    async fn update_heartbeat(
        &self,
        id: &WorkerInstanceId,
        host_status: Option<&HostStatus>,
    ) -> Result<bool> {
        let script = r#"
            if redis.call('HEXISTS', KEYS[1], ARGV[1]) == 0 then return 0 end
            if redis.call('HEXISTS', KEYS[2], ARGV[1]) == 0 then return 0 end
            if redis.call('EXISTS', KEYS[3]) == 1 then return -1 end
            local time = redis.call('TIME')
            redis.call('HSET', KEYS[2], ARGV[1], time[1] * 1000 + math.floor(time[2] / 1000))
            if ARGV[2] == '1' then redis.call('HSET', KEYS[4], ARGV[1], ARGV[3]) end
            return 1
        "#;
        let (has_status, status) = match host_status {
            Some(status) => ("1", status.encode_to_vec()),
            None => ("0", Vec::new()),
        };
        let mut connection = self.redis_pool.get().await?;
        let result: i64 = cmd("EVAL")
            .arg(script)
            .arg(4)
            .arg(Self::REGISTRY_KEY)
            .arg(Self::HEARTBEAT_KEY)
            .arg(Self::recovery_lock_key(id.value))
            .arg(Self::STATUS_KEY)
            .arg(id.value)
            .arg(has_status)
            .arg(status)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(result == 1)
    }

    async fn delete(&self, id: &WorkerInstanceId) -> Result<bool> {
        // The heartbeat and status go even without a record: an older
        // worker's recovery removes the record but not the status it does not
        // know about.
        let mut connection = self.redis_pool.get().await?;
        let (deleted,): (i32,) = redis::pipe()
            .atomic()
            .hdel(Self::REGISTRY_KEY, id.value)
            .hdel(Self::HEARTBEAT_KEY, id.value)
            .ignore()
            .hdel(Self::STATUS_KEY, id.value)
            .ignore()
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        tracing::debug!(
            "delete worker instance from redis: id={}, deleted={}",
            id.value,
            deleted > 0
        );
        Ok(deleted > 0)
    }

    async fn find(&self, id: &WorkerInstanceId) -> Result<Option<WorkerInstance>> {
        let data: Option<Vec<u8>> = self
            .redis_pool
            .get()
            .await?
            .hget(Self::REGISTRY_KEY, id.value)
            .await
            .map_err(JobWorkerError::RedisError)?;

        match data {
            Some(buf) => {
                let instance = Self::with_heartbeat(
                    Self::deserialize(&buf)?,
                    self.heartbeat_value(id.value).await?,
                );
                let status = self.status_value(id.value).await?;
                Ok(Some(Self::with_status(instance, status.as_deref())))
            }
            None => Ok(None),
        }
    }

    async fn find_all(&self) -> Result<Vec<WorkerInstance>> {
        let all: BTreeMap<i64, Vec<u8>> = self
            .redis_pool
            .get()
            .await?
            .hgetall(Self::REGISTRY_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;

        let statuses: BTreeMap<i64, Vec<u8>> = self
            .redis_pool
            .get()
            .await?
            .hgetall(Self::STATUS_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;

        let mut instances = Vec::with_capacity(all.len());
        for (id, buf) in all {
            let instance =
                Self::with_heartbeat(Self::deserialize(&buf)?, self.heartbeat_value(id).await?);
            instances.push(Self::with_status(
                instance,
                statuses.get(&id).map(Vec::as_slice),
            ));
        }
        Ok(instances)
    }

    async fn find_all_active(&self, timeout_millis: i64) -> Result<Vec<WorkerInstance>> {
        let now = self.redis_now_millis().await?;
        let cutoff = now - timeout_millis;

        let all = self.find_all().await?;

        Ok(all
            .into_iter()
            .filter(|inst| {
                inst.data
                    .as_ref()
                    .map(|d| d.last_heartbeat >= cutoff)
                    .unwrap_or(false)
            })
            .collect())
    }

    async fn delete_expired(&self, timeout_millis: i64) -> Result<u32> {
        let now = self.redis_now_millis().await?;
        let cutoff = now - timeout_millis;

        let all = self.find_all().await?;
        let expired_ids: Vec<i64> = all
            .iter()
            .filter(|inst| {
                inst.data
                    .as_ref()
                    .map(|d| d.last_heartbeat < cutoff)
                    .unwrap_or(true)
            })
            .filter_map(|inst| inst.id.as_ref().map(|id| id.value))
            .collect();

        if expired_ids.is_empty() {
            return Ok(0);
        }

        let mut deleted = 0u32;
        for id in expired_ids {
            if self.delete(&WorkerInstanceId { value: id }).await? {
                deleted += 1;
                tracing::info!("deleted expired worker instance: id={}", id);
            }
        }

        Ok(deleted)
    }
}

#[async_trait]
impl WorkerInstanceRecoveryRepository for RedisWorkerInstanceRepository {
    async fn find_expired_for_recovery(
        &self,
        timeout_millis: i64,
    ) -> Result<Vec<ExpiredWorkerInstance>> {
        let cutoff = self.redis_now_millis().await? - timeout_millis;
        let mut connection = self.redis_pool.get().await?;
        let registry: BTreeMap<i64, Vec<u8>> = connection
            .hgetall(Self::REGISTRY_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;
        let heartbeats: BTreeMap<i64, i64> = connection
            .hgetall(Self::HEARTBEAT_KEY)
            .await
            .map_err(JobWorkerError::RedisError)?;

        registry
            .into_iter()
            .filter_map(|(id, registry_value)| {
                let heartbeat = heartbeats.get(&id).copied()?;
                (heartbeat < cutoff).then_some((registry_value, heartbeat))
            })
            .map(|(registry_value, observed_heartbeat_millis)| {
                let instance = Self::with_heartbeat(
                    Self::deserialize(&registry_value)?,
                    Some(observed_heartbeat_millis),
                );
                Ok(ExpiredWorkerInstance {
                    instance,
                    observed_heartbeat_millis,
                    registry_value,
                })
            })
            .collect()
    }

    async fn delete_expired_observed(
        &self,
        expired: &ExpiredWorkerInstance,
        timeout_millis: i64,
    ) -> Result<bool> {
        let instance_id = expired
            .instance
            .id
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("expired worker instance has no ID"))?
            .value;
        let script = r#"
            local record = redis.call('HGET', KEYS[1], ARGV[1])
            local heartbeat = redis.call('HGET', KEYS[2], ARGV[1])
            if not record or not heartbeat or record ~= ARGV[2] or heartbeat ~= ARGV[3] then return 0 end
            local time = redis.call('TIME')
            local now = time[1] * 1000 + math.floor(time[2] / 1000)
            if now - tonumber(heartbeat) < tonumber(ARGV[4]) then return 0 end
            redis.call('HDEL', KEYS[1], ARGV[1])
            redis.call('HDEL', KEYS[2], ARGV[1])
            redis.call('HDEL', KEYS[3], ARGV[1])
            return 1
        "#;
        let mut connection = self.redis_pool.get().await?;
        let deleted: i64 = cmd("EVAL")
            .arg(script)
            .arg(3)
            .arg(Self::REGISTRY_KEY)
            .arg(Self::HEARTBEAT_KEY)
            .arg(Self::STATUS_KEY)
            .arg(instance_id)
            .arg(&expired.registry_value)
            .arg(expired.observed_heartbeat_millis)
            .arg(timeout_millis)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(deleted == 1)
    }

    async fn try_lock_expired(
        &self,
        expired: &ExpiredWorkerInstance,
        timeout_millis: i64,
        recovery_id: &str,
        lock_ttl_millis: i64,
    ) -> Result<bool> {
        let instance_id = expired
            .instance
            .id
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("expired worker instance has no ID"))?
            .value;
        let script = r#"
            local record = redis.call('HGET', KEYS[1], ARGV[1])
            local heartbeat = redis.call('HGET', KEYS[2], ARGV[1])
            if not record or not heartbeat then return 0 end
            if record ~= ARGV[2] or heartbeat ~= ARGV[3] then return 0 end
            local time = redis.call('TIME')
            local now = time[1] * 1000 + math.floor(time[2] / 1000)
            if now - tonumber(heartbeat) < tonumber(ARGV[4]) then return 0 end
            return redis.call('SET', KEYS[3], ARGV[5], 'PX', ARGV[6], 'NX') and 1 or 0
        "#;
        let mut connection = self.redis_pool.get().await?;
        let locked: i64 = cmd("EVAL")
            .arg(script)
            .arg(3)
            .arg(Self::REGISTRY_KEY)
            .arg(Self::HEARTBEAT_KEY)
            .arg(Self::recovery_lock_key(instance_id))
            .arg(instance_id)
            .arg(&expired.registry_value)
            .arg(expired.observed_heartbeat_millis)
            .arg(timeout_millis)
            .arg(recovery_id)
            .arg(lock_ttl_millis)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(locked == 1)
    }

    async fn refresh_recovery_lock(
        &self,
        instance_id: i64,
        recovery_id: &str,
        lock_ttl_millis: i64,
    ) -> Result<bool> {
        let script = r#"
            if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
            return redis.call('PEXPIRE', KEYS[1], ARGV[2])
        "#;
        let mut connection = self.redis_pool.get().await?;
        let refreshed: i64 = cmd("EVAL")
            .arg(script)
            .arg(1)
            .arg(Self::recovery_lock_key(instance_id))
            .arg(recovery_id)
            .arg(lock_ttl_millis)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(refreshed == 1)
    }

    async fn release_recovery_lock(&self, instance_id: i64, recovery_id: &str) -> Result<bool> {
        let script = r#"
            if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
            return redis.call('DEL', KEYS[1])
        "#;
        let mut connection = self.redis_pool.get().await?;
        let released: i64 = cmd("EVAL")
            .arg(script)
            .arg(1)
            .arg(Self::recovery_lock_key(instance_id))
            .arg(recovery_id)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(released == 1)
    }

    async fn delete_expired_owned(
        &self,
        expired: &ExpiredWorkerInstance,
        timeout_millis: i64,
        recovery_id: &str,
    ) -> Result<bool> {
        let instance_id = expired
            .instance
            .id
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("expired worker instance has no ID"))?
            .value;
        let script = r#"
            if redis.call('GET', KEYS[3]) ~= ARGV[1] then return 0 end
            local record = redis.call('HGET', KEYS[1], ARGV[2])
            local heartbeat = redis.call('HGET', KEYS[2], ARGV[2])
            if not record or not heartbeat or record ~= ARGV[3] or heartbeat ~= ARGV[4] then return 0 end
            local time = redis.call('TIME')
            local now = time[1] * 1000 + math.floor(time[2] / 1000)
            if now - tonumber(heartbeat) < tonumber(ARGV[5]) then return 0 end
            redis.call('HDEL', KEYS[1], ARGV[2])
            redis.call('HDEL', KEYS[2], ARGV[2])
            redis.call('DEL', KEYS[3])
            redis.call('HDEL', KEYS[4], ARGV[2])
            return 1
        "#;
        let mut connection = self.redis_pool.get().await?;
        let deleted: i64 = cmd("EVAL")
            .arg(script)
            .arg(4)
            .arg(Self::REGISTRY_KEY)
            .arg(Self::HEARTBEAT_KEY)
            .arg(Self::recovery_lock_key(instance_id))
            .arg(Self::STATUS_KEY)
            .arg(recovery_id)
            .arg(instance_id)
            .arg(&expired.registry_value)
            .arg(expired.observed_heartbeat_millis)
            .arg(timeout_millis)
            .query_async(&mut *connection)
            .await
            .map_err(JobWorkerError::RedisError)?;
        Ok(deleted == 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use command_utils::util::datetime;
    use proto::jobworkerp::data::ChannelConfig;
    #[cfg(feature = "test-utils")]
    use proto::jobworkerp::data::{HostInfo, HostStatus};

    fn create_test_data(
        ip: &str,
        hostname: Option<&str>,
        channels: Vec<(&str, u32)>,
        registered_at: i64,
        last_heartbeat: i64,
    ) -> WorkerInstanceData {
        WorkerInstanceData {
            ip_address: ip.to_string(),
            hostname: hostname.map(String::from),
            channels: channels
                .into_iter()
                .map(|(name, concurrency)| ChannelConfig {
                    name: name.to_string(),
                    concurrency,
                })
                .collect(),
            registered_at,
            last_heartbeat,
            rdb_status_index_recovery_version: 0,
            host_info: None,
            host_status: None,
        }
    }

    #[cfg(feature = "test-utils")]
    mod redis_integration_tests {
        use super::*;

        async fn setup_repo() -> RedisWorkerInstanceRepository {
            let pool = infra_utils::infra::test::setup_test_redis_pool().await;
            RedisWorkerInstanceRepository::new(pool)
        }

        async fn cleanup_repo(repo: &RedisWorkerInstanceRepository) {
            // Clean up all test data
            let all = repo.find_all().await.unwrap();
            for inst in all {
                if let Some(id) = inst.id {
                    let _ = repo.delete(&id).await;
                }
            }
        }

        async fn set_heartbeat(
            repo: &RedisWorkerInstanceRepository,
            id: &WorkerInstanceId,
            heartbeat_millis: i64,
        ) {
            let mut connection = repo.redis_pool.get().await.unwrap();
            let _: usize = connection
                .hset(
                    RedisWorkerInstanceRepository::HEARTBEAT_KEY,
                    id.value,
                    heartbeat_millis,
                )
                .await
                .unwrap();
        }

        #[tokio::test]
        async fn test_upsert_and_find() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let id = WorkerInstanceId { value: 100001 };
            let now = datetime::now_millis();
            let data = create_test_data(
                "192.168.1.100",
                Some("test-host"),
                vec![("default", 4)],
                now,
                now,
            );

            // Repository contract returns false when a registry entry is created.
            let result = repo.upsert(&id, &data).await.unwrap();
            assert!(!result, "First upsert should create the registry entry");

            // Find should return the instance
            let found = repo.find(&id).await.unwrap();
            assert!(found.is_some());
            let inst = found.unwrap();
            assert_eq!(inst.id.unwrap().value, 100001);
            assert_eq!(inst.data.as_ref().unwrap().ip_address, "192.168.1.100");

            // A duplicate registration preserves the initial static record.
            let result2 = repo.upsert(&id, &data).await.unwrap();
            assert!(result2, "Second upsert should report an existing entry");

            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn test_update_heartbeat() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let id = WorkerInstanceId { value: 100002 };
            let old_time = datetime::now_millis() - 10000;
            let data = create_test_data(
                "192.168.1.101",
                None,
                vec![("default", 2)],
                old_time,
                old_time,
            );

            repo.upsert(&id, &data).await.unwrap();

            // Update heartbeat
            let updated = repo.update_heartbeat(&id, None).await.unwrap();
            assert!(updated);

            // Verify heartbeat was updated
            let found = repo.find(&id).await.unwrap().unwrap();
            let new_heartbeat = found.data.as_ref().unwrap().last_heartbeat;
            assert!(new_heartbeat > old_time);

            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn recovery_lock_requires_the_observed_expired_record() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let id = WorkerInstanceId { value: 100003 };
            let now = datetime::now_millis();
            repo.upsert(
                &id,
                &create_test_data("192.168.1.103", None, vec![("default", 1)], now, now),
            )
            .await
            .unwrap();
            let timeout_millis = 5_000;
            set_heartbeat(&repo, &id, now - 10_000).await;

            let expired = repo
                .find_expired_for_recovery(timeout_millis)
                .await
                .unwrap();
            assert_eq!(expired.len(), 1);
            let observed = &expired[0];
            assert!(
                repo.try_lock_expired(observed, timeout_millis, "recovery-a", 30_000)
                    .await
                    .unwrap()
            );
            assert!(!repo.update_heartbeat(&id, None).await.unwrap());
            assert!(
                !repo
                    .release_recovery_lock(id.value, "different-recovery")
                    .await
                    .unwrap()
            );
            assert!(
                repo.delete_expired_owned(observed, timeout_millis, "recovery-a")
                    .await
                    .unwrap()
            );
            assert!(repo.find(&id).await.unwrap().is_none());
        }

        #[tokio::test]
        async fn nonparticipating_expired_instance_is_deleted_without_a_recovery_lock() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let id = WorkerInstanceId { value: 100004 };
            let now = datetime::now_millis();
            repo.upsert(
                &id,
                &create_test_data("192.168.1.104", None, vec![("default", 1)], now, now),
            )
            .await
            .unwrap();
            let timeout_millis = 5_000;
            set_heartbeat(&repo, &id, now - 10_000).await;

            let expired = repo
                .find_expired_for_recovery(timeout_millis)
                .await
                .unwrap();
            assert_eq!(expired.len(), 1);
            assert!(
                repo.delete_expired_observed(&expired[0], timeout_millis)
                    .await
                    .unwrap()
            );
            assert!(repo.find(&id).await.unwrap().is_none());
        }

        async fn registry_value(repo: &RedisWorkerInstanceRepository, id: i64) -> Option<Vec<u8>> {
            let mut connection = repo.redis_pool.get().await.unwrap();
            connection
                .hget(RedisWorkerInstanceRepository::REGISTRY_KEY, id)
                .await
                .unwrap()
        }

        async fn stored_status(repo: &RedisWorkerInstanceRepository, id: i64) -> Option<Vec<u8>> {
            let mut connection = repo.redis_pool.get().await.unwrap();
            connection
                .hget(RedisWorkerInstanceRepository::STATUS_KEY, id)
                .await
                .unwrap()
        }

        async fn store_status(repo: &RedisWorkerInstanceRepository, id: i64, status: &HostStatus) {
            let mut connection = repo.redis_pool.get().await.unwrap();
            let _: usize = connection
                .hset(
                    RedisWorkerInstanceRepository::STATUS_KEY,
                    id,
                    status.encode_to_vec(),
                )
                .await
                .unwrap();
        }

        fn status(running_jobs: u32) -> HostStatus {
            HostStatus {
                memory_available_bytes: 2048,
                running_jobs,
                updated_at: datetime::now_millis(),
                ..Default::default()
            }
        }

        #[tokio::test]
        async fn host_status_is_kept_apart_from_the_registry_record() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let id = WorkerInstanceId { value: 100050 };
            let now = datetime::now_millis();
            let mut data = create_test_data("192.168.1.50", None, vec![("default", 1)], now, now);
            data.host_info = Some(HostInfo {
                os_name: "Linux".to_string(),
                cpu_cores: 8,
                ..Default::default()
            });
            repo.upsert(&id, &data).await.unwrap();
            let record = registry_value(&repo, id.value).await;

            assert!(repo.update_heartbeat(&id, Some(&status(2))).await.unwrap());
            assert!(repo.update_heartbeat(&id, Some(&status(5))).await.unwrap());
            // A heartbeat without a status leaves the last one in place.
            assert!(repo.update_heartbeat(&id, None).await.unwrap());

            assert_eq!(registry_value(&repo, id.value).await, record);
            let found = repo.find(&id).await.unwrap().unwrap().data.unwrap();
            assert_eq!(found.host_info.unwrap().cpu_cores, 8);
            assert_eq!(found.host_status.unwrap().running_jobs, 5);
            let listed = repo.find_all().await.unwrap();
            assert_eq!(
                listed[0]
                    .data
                    .as_ref()
                    .unwrap()
                    .host_status
                    .as_ref()
                    .unwrap()
                    .running_jobs,
                5
            );

            assert!(repo.delete(&id).await.unwrap());
            assert_eq!(stored_status(&repo, id.value).await, None);
        }

        #[tokio::test]
        async fn a_new_registration_starts_without_a_status_left_from_before() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let id = WorkerInstanceId { value: 100055 };
            store_status(&repo, id.value, &status(9)).await;

            let now = datetime::now_millis();
            repo.upsert(
                &id,
                &create_test_data("192.168.1.55", None, vec![("default", 1)], now, now),
            )
            .await
            .unwrap();
            let found = repo.find(&id).await.unwrap().unwrap().data.unwrap();
            assert_eq!(found.host_status, None);
            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn deleting_clears_a_status_left_without_its_record() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let id = WorkerInstanceId { value: 100054 };
            store_status(&repo, id.value, &status(1)).await;

            assert!(!repo.delete(&id).await.unwrap(), "there was no record");
            assert_eq!(stored_status(&repo, id.value).await, None);
        }

        #[tokio::test]
        async fn host_status_does_not_block_recovery_and_goes_with_the_instance() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;
            let timeout_millis = 5_000;
            let now = datetime::now_millis();
            let ids = [100051, 100052, 100053].map(|value| WorkerInstanceId { value });
            for id in &ids {
                repo.upsert(
                    id,
                    &create_test_data("192.168.1.51", None, vec![("default", 1)], now, now),
                )
                .await
                .unwrap();
                assert!(repo.update_heartbeat(id, Some(&status(1))).await.unwrap());
                set_heartbeat(&repo, id, now - 10_000).await;
            }
            let expired = repo
                .find_expired_for_recovery(timeout_millis)
                .await
                .unwrap();
            let observed = |id: &WorkerInstanceId| {
                expired
                    .iter()
                    .find(|e| e.instance.id.as_ref() == Some(id))
                    .unwrap()
                    .clone()
            };

            assert!(
                repo.delete_expired_observed(&observed(&ids[0]), timeout_millis)
                    .await
                    .unwrap()
            );
            assert_eq!(stored_status(&repo, ids[0].value).await, None);

            let owned = observed(&ids[1]);
            assert!(
                repo.try_lock_expired(&owned, timeout_millis, "recovery-b", 30_000)
                    .await
                    .unwrap()
            );
            assert!(
                repo.delete_expired_owned(&owned, timeout_millis, "recovery-b")
                    .await
                    .unwrap()
            );
            assert_eq!(stored_status(&repo, ids[1].value).await, None);

            assert_eq!(repo.delete_expired(timeout_millis).await.unwrap(), 1);
            assert_eq!(stored_status(&repo, ids[2].value).await, None);
        }

        #[tokio::test]
        async fn test_update_heartbeat_not_found() {
            let repo = setup_repo().await;

            let id = WorkerInstanceId { value: 999999 };
            let updated = repo.update_heartbeat(&id, None).await.unwrap();
            assert!(!updated);
        }

        #[tokio::test]
        async fn test_delete() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let id = WorkerInstanceId { value: 100003 };
            let now = datetime::now_millis();
            let data = create_test_data("192.168.1.102", None, vec![], now, now);

            repo.upsert(&id, &data).await.unwrap();

            // Delete should return true
            let deleted = repo.delete(&id).await.unwrap();
            assert!(deleted);

            // Find should return None
            let found = repo.find(&id).await.unwrap();
            assert!(found.is_none());

            // Delete again should return false
            let deleted_again = repo.delete(&id).await.unwrap();
            assert!(!deleted_again);
        }

        #[tokio::test]
        async fn test_find_all() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let now = datetime::now_millis();

            // Insert multiple instances
            for i in 1..=3 {
                let id = WorkerInstanceId { value: 100010 + i };
                let data = create_test_data(
                    &format!("192.168.1.{}", 100 + i),
                    Some(&format!("host-{}", i)),
                    vec![("default", 4)],
                    now,
                    now,
                );
                repo.upsert(&id, &data).await.unwrap();
            }

            let all = repo.find_all().await.unwrap();
            assert_eq!(all.len(), 3);

            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn test_find_all_active_timeout() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let now = datetime::now_millis();
            let timeout_millis: i64 = 5000; // 5 seconds

            // Active instance (recent heartbeat)
            let active_id = WorkerInstanceId { value: 100020 };
            let active_data = create_test_data("192.168.1.200", None, vec![], now, now);
            repo.upsert(&active_id, &active_data).await.unwrap();

            // Expired instance (old heartbeat)
            let expired_id = WorkerInstanceId { value: 100021 };
            let expired_data = create_test_data(
                "192.168.1.201",
                None,
                vec![],
                now - 10000,
                now - 10000, // 10 seconds ago
            );
            repo.upsert(&expired_id, &expired_data).await.unwrap();
            set_heartbeat(&repo, &expired_id, now - 10_000).await;

            // Find active only
            let active = repo.find_all_active(timeout_millis).await.unwrap();
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].id.as_ref().unwrap().value, 100020);

            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn test_delete_expired() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let now = datetime::now_millis();
            let timeout_millis: i64 = 5000;

            // Active instance
            let active_id = WorkerInstanceId { value: 100030 };
            let active_data = create_test_data("192.168.1.210", None, vec![], now, now);
            repo.upsert(&active_id, &active_data).await.unwrap();

            // Expired instances
            for i in 1..=2 {
                let id = WorkerInstanceId { value: 100030 + i };
                let data = create_test_data(
                    &format!("192.168.1.{}", 210 + i),
                    None,
                    vec![],
                    now - 10000,
                    now - 10000,
                );
                repo.upsert(&id, &data).await.unwrap();
                set_heartbeat(&repo, &id, now - 10_000).await;
            }

            // Before delete
            let all_before = repo.find_all().await.unwrap();
            assert_eq!(all_before.len(), 3);

            // Delete expired
            let deleted = repo.delete_expired(timeout_millis).await.unwrap();
            assert_eq!(deleted, 2);

            // After delete
            let all_after = repo.find_all().await.unwrap();
            assert_eq!(all_after.len(), 1);
            assert_eq!(all_after[0].id.as_ref().unwrap().value, 100030);

            cleanup_repo(&repo).await;
        }

        #[tokio::test]
        async fn test_serialize_deserialize() {
            let now = datetime::now_millis();
            let instance = WorkerInstance {
                id: Some(WorkerInstanceId { value: 12345 }),
                data: Some(create_test_data(
                    "10.0.0.1",
                    Some("test"),
                    vec![("ch1", 2), ("ch2", 4)],
                    now,
                    now,
                )),
            };

            let buf = RedisWorkerInstanceRepository::serialize(&instance).unwrap();
            let decoded = RedisWorkerInstanceRepository::deserialize(&buf).unwrap();

            assert_eq!(decoded.id.unwrap().value, 12345);
            let data = decoded.data.unwrap();
            assert_eq!(data.ip_address, "10.0.0.1");
            assert_eq!(data.hostname, Some("test".to_string()));
            assert_eq!(data.channels.len(), 2);
        }

        #[tokio::test]
        async fn test_get_channel_aggregation() {
            let repo = setup_repo().await;
            cleanup_repo(&repo).await;

            let now = datetime::now_millis();

            // Add two instances with overlapping channels
            let id1 = WorkerInstanceId { value: 100040 };
            let data1 = create_test_data(
                "192.168.1.40",
                Some("host-40"),
                vec![("", 4), ("priority", 2)],
                now,
                now,
            );
            repo.upsert(&id1, &data1).await.unwrap();

            let id2 = WorkerInstanceId { value: 100041 };
            let data2 = create_test_data("192.168.1.41", Some("host-41"), vec![("", 8)], now, now);
            repo.upsert(&id2, &data2).await.unwrap();

            // Get aggregation
            let agg = repo.get_channel_aggregation(90000).await.unwrap();

            // Check default channel
            let default_agg = agg.get("").unwrap();
            assert_eq!(default_agg.total_concurrency, 4 + 8);
            assert_eq!(default_agg.active_instances, 2);

            // Check priority channel
            let priority_agg = agg.get("priority").unwrap();
            assert_eq!(priority_agg.total_concurrency, 2);
            assert_eq!(priority_agg.active_instances, 1);

            cleanup_repo(&repo).await;
        }
    }
}
