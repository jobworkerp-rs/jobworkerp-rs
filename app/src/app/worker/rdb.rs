use anyhow::Result;
use async_trait::async_trait;
use dashmap::DashMap;
use infra::infra::module::rdb::{RdbChanRepositoryModule, UseRdbChanRepositoryModule};
use infra::infra::worker::pubsub::UseChanWorkerPubSubRepository;
use infra::infra::worker::rdb::{RdbWorkerRepository, UseRdbWorkerRepository};
use infra::infra::{IdGeneratorWrapper, UseIdGenerator};
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::moka::{MokaCacheImpl, UseMokaCache};
use proto::jobworkerp::data::{Worker, WorkerData, WorkerId};
use std::{future::Future, sync::Arc};

use crate::app::runner::rdb::RdbRunnerAppImpl;
use crate::app::runner::{
    RunnerApp, RunnerDataWithDescriptor, UseRunnerApp, UseRunnerAppParserWithCache,
    UseRunnerParserWithCache,
};

use super::super::{StorageConfig, UseStorageConfig};
use super::{
    TempWorkerEntry, TempWorkerJob, TempWorkerRecord, WorkerApp, WorkerAppCacheHelper,
    is_unique_violation, temp_worker_data, validate_persistent_worker_name,
};

async fn cache_temp_worker_after_moka<V, F, Fut>(
    temp_worker_cache: &DashMap<i64, V>,
    worker_id: WorkerId,
    worker: V,
    cache_worker: F,
) -> Result<()>
where
    F: FnOnce(V) -> Fut + Send,
    Fut: Future<Output = Result<V>> + Send,
{
    let worker = cache_worker(worker).await?;
    temp_worker_cache.insert(worker_id.value, worker);
    Ok(())
}

#[derive(Clone, Debug)]
pub struct RdbWorkerAppImpl {
    storage_config: Arc<StorageConfig>,
    id_generator: Arc<IdGeneratorWrapper>,
    memory_cache: MokaCacheImpl<Arc<String>, Worker>,
    list_memory_cache: MokaCacheImpl<Arc<String>, Vec<Worker>>,
    /// Dedicated cache for temporary workers without TTL.
    /// MokaCache has a unified TTL for all entries, so temporary workers may be evicted
    /// before long-running jobs complete. This DashMap stores temporary workers permanently
    /// until explicitly deleted via delete_temp().
    temp_worker_cache: Arc<DashMap<i64, TempWorkerEntry>>,
    repositories: Arc<RdbChanRepositoryModule>,
    descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    runner_app: Arc<RdbRunnerAppImpl>,
}

impl RdbWorkerAppImpl {
    pub fn new(
        storage_config: Arc<StorageConfig>,
        id_generator: Arc<IdGeneratorWrapper>,
        moka_config: &memory_utils::cache::moka::MokaCacheConfig,
        repositories: Arc<RdbChanRepositoryModule>,
        descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
        runner_app: Arc<RdbRunnerAppImpl>,
    ) -> Self {
        let memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(moka_config);
        let list_memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(moka_config);
        Self {
            storage_config,
            id_generator,
            memory_cache,
            list_memory_cache,
            temp_worker_cache: Arc::new(DashMap::new()),
            repositories,
            descriptor_cache,
            runner_app,
        }
    }
}

#[async_trait]
impl WorkerApp for RdbWorkerAppImpl {
    async fn create(&self, worker: &WorkerData) -> Result<WorkerId> {
        validate_persistent_worker_name(&worker.name)?;
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        self.validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?;

        let db = self.rdb_worker_repository().db_pool();
        let mut tx = db.begin().await.map_err(JobWorkerError::DBError)?;
        let wid = self
            .rdb_worker_repository()
            .create(&mut *tx, worker)
            .await?;
        tx.commit().await.map_err(JobWorkerError::DBError)?;
        // clear name cache (and list cache)
        self.clear_cache_by_name(&worker.name).await;
        // Notify worker change for consistency with hybrid mode (HybridWorkerAppImpl).
        // No runner pool exists yet at creation time, but subscribers also use this
        // for cache invalidation and future extensibility.
        let _ = self
            .chan_worker_pubsub_repository()
            .publish_worker_changed(&wid, worker)
            .inspect_err(|e| tracing::error!("failed to publish worker changed: {:?}", e));
        Ok(wid)
    }

    async fn create_temp(&self, worker: WorkerData, job: TempWorkerJob) -> Result<Worker> {
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        self.validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?;

        let wdata = temp_worker_data(worker);
        let wid = WorkerId {
            value: self.id_generator.generate_id()?,
        };
        let worker = Worker {
            id: Some(wid),
            data: Some(wdata),
        };

        // Populate the expiring cache first so cancellation cannot leave a
        // permanent temporary-worker entry in the TTL-free fallback map.
        let entry = TempWorkerEntry {
            record: TempWorkerRecord::new(
                worker.clone(),
                job,
                command_utils::util::datetime::now_millis(),
            ),
            started_at: None,
        };
        let cached = worker.clone();
        cache_temp_worker_after_moka(&self.temp_worker_cache, wid, entry, |entry| async move {
            self.create_cache(&wid, &cached).await?;
            Ok(entry)
        })
        .await?;
        // not broadcast to runner (single instance for rdb only)
        Ok(worker)
    }

    async fn find_all_temp_entries(&self) -> Result<Vec<TempWorkerEntry>> {
        Ok(self
            .temp_worker_cache
            .iter()
            .map(|e| e.value().clone())
            .collect())
    }

    async fn find_temp_entry(&self, id: &WorkerId) -> Result<Option<TempWorkerEntry>> {
        Ok(self
            .temp_worker_cache
            .get(&id.value)
            .map(|e| e.value().clone()))
    }

    async fn mark_temp_started(&self, id: &WorkerId, started_at: i64) -> Result<bool> {
        Ok(self
            .temp_worker_cache
            .get_mut(&id.value)
            .map(|mut entry| entry.started_at = Some(started_at))
            .is_some())
    }

    async fn upsert_by_name(&self, worker: &WorkerData) -> Result<WorkerId> {
        validate_persistent_worker_name(&worker.name)?;
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        self.validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?;

        // update-first: try UPDATE WHERE name = ?
        if let Some(wid) = self.rdb_worker_repository().update_by_name(worker).await? {
            self.clear_cache(&wid).await;
            self.clear_cache_by_name(&worker.name).await;
            let _ = self
                .chan_worker_pubsub_repository()
                .publish_worker_changed(&wid, worker)
                .inspect_err(|e| tracing::error!("failed to publish worker changed: {:?}", e));
            return Ok(wid);
        }

        // not updated (no existing row, or identical data on MySQL): try INSERT
        match self.create(worker).await {
            Ok(wid) => Ok(wid),
            Err(e) => {
                if is_unique_violation(&e) {
                    // UNIQUE constraint violation: identical data existed (MySQL path)
                    let existing = self
                        .rdb_worker_repository()
                        .find_by_name(&worker.name)
                        .await?
                        .ok_or_else(|| {
                            JobWorkerError::RuntimeError(format!(
                                "worker not found after conflict: name={}",
                                worker.name
                            ))
                        })?;
                    Ok(existing.id.ok_or_else(|| {
                        JobWorkerError::RuntimeError("worker has no id after conflict".to_string())
                    })?)
                } else {
                    Err(e)
                }
            }
        }
    }

    async fn update(&self, id: &WorkerId, worker: &Option<WorkerData>) -> Result<bool> {
        if let Some(w) = worker {
            validate_persistent_worker_name(&w.name)?;
            let wsid = w.runner_id.ok_or_else(|| {
                JobWorkerError::InvalidParameter("runner_id is required".to_string())
            })?;
            self.validate_runner_settings_data(&wsid, w.runner_settings.as_slice())
                .await?;
            // A rename leaves the cache under the old name answering for it.
            let old_name = self.find(id).await?.and_then(|w| w.data).map(|d| d.name);

            let pool = self.rdb_worker_repository().db_pool();
            let mut tx = pool.begin().await.map_err(JobWorkerError::DBError)?;
            self.rdb_worker_repository().update(&mut *tx, id, w).await?;
            tx.commit().await.map_err(JobWorkerError::DBError)?;

            // clear memory cache (XXX without limit offset cache)
            self.clear_worker_cache(Some(id), Some(&w.name)).await;
            if let Some(old_name) = old_name.filter(|n| *n != w.name) {
                self.clear_cache_by_name(&old_name).await;
            }
            // notify worker change for runner pool release in standalone mode
            let _ = self
                .chan_worker_pubsub_repository()
                .publish_worker_changed(id, w)
                .inspect_err(|e| tracing::error!("failed to publish worker changed: {:?}", e));
            Ok(true)
        } else {
            // empty data, only clear id cache
            self.clear_cache(id).await;
            Ok(false)
        }
    }

    async fn delete(&self, id: &WorkerId) -> Result<bool> {
        let deleted = self.find(id).await?.and_then(|w| w.data);
        let res = if let Some(wd) = deleted.as_ref() {
            self.rdb_worker_repository().delete(id).await?;
            self.clear_worker_cache(Some(id), Some(&wd.name)).await;
            Ok(true)
        } else {
            Ok(false)
        };
        // notify worker deletion for runner pool release in standalone mode
        // (sent regardless of worker existence; worker side checks whether action is needed)
        let _ = self
            .chan_worker_pubsub_repository()
            .publish_worker_deleted(id, deleted.as_ref())
            .inspect_err(|e| tracing::error!("failed to publish worker deleted: {:?}", e));
        res
    }

    // Delete a temp worker from memory cache only (not from RDB).
    // No pubsub notification needed: create_temp forces use_static=false,
    // so no runner pool is created for them (see RunnerFactoryWithPoolMap::add_and_get_runner).
    async fn delete_temp(&self, id: &WorkerId) -> Result<bool> {
        // Remove from TTL-free temp_worker_cache
        let removed = self.temp_worker_cache.remove(&id.value);

        // Get worker name for cache clearing
        let worker_name = removed
            .as_ref()
            .and_then(|(_, e)| e.record.worker_data().map(|d| d.name.clone()));
        let existed = removed.is_some();

        // Clear MokaCache (id cache and name cache)
        self.clear_cache(id).await;
        if let Some(name) = worker_name {
            self.clear_cache_by_name(&name).await;
        }

        Ok(existed)
    }

    async fn delete_all(&self) -> Result<bool> {
        let res = self.rdb_worker_repository().delete_all().await?;
        self.temp_worker_cache.clear();
        self.clear_cache_all().await;
        // notify all workers deleted for runner pool release in standalone mode
        let _ = self
            .chan_worker_pubsub_repository()
            .publish_worker_all_deleted()
            .inspect_err(|e| tracing::error!("failed to publish worker all deleted: {:?}", e));
        Ok(res)
    }

    async fn release_static_worker(&self, id: &WorkerId) -> Result<bool> {
        let worker = self.find(id).await?.ok_or_else(|| {
            JobWorkerError::NotFound(format!("worker not found: id={}", id.value))
        })?;
        let wd = worker.data.as_ref().ok_or_else(|| {
            JobWorkerError::NotFound(format!("worker data not found: id={}", id.value))
        })?;
        if !wd.use_static {
            return Err(JobWorkerError::FailedPrecondition(format!(
                "worker is not static: id={}",
                id.value
            ))
            .into());
        }
        tracing::info!("release static worker: id={}", id.value);
        // Reuse publish_worker_changed to trigger runner pool deletion on subscribers.
        // Subscribers treat any worker_changed event by deleting the runner pool for that worker_id.
        let _ = self
            .chan_worker_pubsub_repository()
            .publish_worker_changed(id, wd)
            .inspect_err(|e| tracing::error!("failed to publish worker changed: {:?}", e));
        Ok(true)
    }

    async fn release_static_worker_by_name(&self, name: &str) -> Result<bool> {
        let worker = self.find_by_name(name).await?.ok_or_else(|| {
            JobWorkerError::NotFound(format!("worker not found by name: {}", name))
        })?;
        let wid = worker.id.as_ref().ok_or_else(|| {
            JobWorkerError::NotFound(format!("worker id not found for name: {}", name))
        })?;
        self.release_static_worker(wid).await
    }

    async fn release_all_static_workers(&self) -> Result<bool> {
        tracing::info!("release all static workers");
        let _ = self
            .chan_worker_pubsub_repository()
            .publish_worker_all_deleted()
            .inspect_err(|e| tracing::error!("failed to publish worker all deleted: {:?}", e));
        Ok(true)
    }

    async fn find_data_by_name(&self, name: &str) -> Result<Option<WorkerData>>
    where
        Self: Send + 'static,
    {
        self.find_by_name(name)
            .await
            .map(|w| w.and_then(|wd| wd.data))
    }

    async fn find_by_name(&self, name: &str) -> Result<Option<Worker>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_name_cache_key(name));
        self.memory_cache
            .with_cache_if_some(&k, || async {
                self.rdb_worker_repository().find_by_name(name).await
            })
            .await
    }

    async fn find(&self, id: &WorkerId) -> Result<Option<Worker>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_cache_key(id));
        let cached = self
            .memory_cache
            .with_cache_if_some(&k, || async { self.rdb_worker_repository().find(id).await })
            .await?;

        if cached.is_some() {
            return Ok(cached);
        }

        // Fallback to temp_worker_cache if MokaCache expired
        Ok(self
            .temp_worker_cache
            .get(&id.value)
            .and_then(|entry| entry.record.worker.clone()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn find_list(
        &self,
        runner_types: Vec<i32>,
        channel: Option<String>,
        limit: Option<i32>,
        offset: Option<i64>,
        name_filter: Option<String>,
        is_periodic: Option<bool>,
        runner_ids: Vec<i64>,
        sort_by: Option<proto::jobworkerp::data::WorkerSortField>,
        ascending: Option<bool>,
    ) -> Result<Vec<Worker>>
    where
        Self: Send + 'static,
    {
        // not cache with offset limit
        // let k = Arc::new(Self::find_list_cache_key(limit, offset));
        // self.memory_cache
        //     .with_cache(&k, None, || async {
        // not use rdb in normal case
        self.rdb_worker_repository()
            .find_list(
                runner_types,
                channel,
                limit,
                offset,
                name_filter,
                is_periodic,
                runner_ids,
                sort_by,
                ascending,
            )
            .await
        // })
        // .await
    }

    // The RDB dispatcher picks the workers of a channel from this list, so it
    // holds every persistent worker (from the RDB) and every temp worker: a
    // temp worker can hold DB_ONLY jobs too.
    async fn find_all_worker_list(&self) -> Result<Vec<Worker>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_all_list_cache_key());
        let mut workers = self
            .list_memory_cache
            .with_cache(&k, || async {
                self.rdb_worker_repository()
                    .find_list(vec![], None, None, None, None, None, vec![], None, None)
                    .await
            })
            .await?;
        workers.extend(
            self.temp_worker_cache
                .iter()
                .filter_map(|e| e.record.worker.clone()),
        );
        Ok(workers)
    }
    async fn count(&self) -> Result<i64>
    where
        Self: Send + 'static,
    {
        self.rdb_worker_repository().count().await
    }

    async fn count_by(
        &self,
        runner_types: Vec<i32>,
        channel: Option<String>,
        name_filter: Option<String>,
        is_periodic: Option<bool>,
        runner_ids: Vec<i64>,
    ) -> Result<i64>
    where
        Self: Send + 'static,
    {
        self.rdb_worker_repository()
            .count_by(runner_types, channel, name_filter, is_periodic, runner_ids)
            .await
    }

    async fn count_by_channel(&self) -> Result<Vec<(String, i64)>>
    where
        Self: Send + 'static,
    {
        self.rdb_worker_repository().count_by_channel().await
    }
    // for pubsub (XXX common logic...)
    async fn clear_cache_by(&self, id: Option<&WorkerId>, name: Option<&String>) -> Result<()> {
        self.clear_worker_cache(id, name.map(String::as_str)).await;
        Ok(())
    }
}
impl UseRdbChanRepositoryModule for RdbWorkerAppImpl {
    fn rdb_repository_module(&self) -> &RdbChanRepositoryModule {
        &self.repositories
    }
}

impl UseStorageConfig for RdbWorkerAppImpl {
    fn storage_config(&self) -> &StorageConfig {
        &self.storage_config
    }
}
impl UseIdGenerator for RdbWorkerAppImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}

impl WorkerAppCacheHelper for RdbWorkerAppImpl {
    fn memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Worker> {
        &self.memory_cache
    }
    fn list_memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Vec<Worker>> {
        &self.list_memory_cache
    }
}
impl UseRunnerApp for RdbWorkerAppImpl {
    fn runner_app(&self) -> Arc<dyn RunnerApp> {
        self.runner_app.clone()
    }
}
impl UseRunnerParserWithCache for RdbWorkerAppImpl {
    fn descriptor_cache(&self) -> &MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor> {
        &self.descriptor_cache
    }
}

impl UseRunnerAppParserWithCache for RdbWorkerAppImpl {}

#[cfg(test)]
mod tests {
    use super::cache_temp_worker_after_moka;
    use crate::app::StorageConfig;
    use crate::app::runner::RunnerApp;
    use crate::app::runner::rdb::RdbRunnerAppImpl;
    use crate::app::worker::WorkerApp;
    use crate::app::worker::rdb::RdbWorkerAppImpl;
    use crate::module::test::TEST_PLUGIN_DIR;
    use anyhow::Result;
    use dashmap::DashMap;
    use infra::infra::IdGeneratorWrapper;
    use infra::infra::job::rows::JobqueueAndCodec;
    use infra::infra::module::rdb::test::setup_test_rdb_module;
    use infra_utils::infra::test::TEST_RUNTIME;
    use memory_utils::cache::moka::MokaCacheImpl;
    use proto::jobworkerp::data::{RunnerId, StorageType, Worker, WorkerData, WorkerId};
    use std::sync::Arc;
    use std::time::Duration;

    async fn create_test_app(use_mock_id: bool) -> Result<RdbWorkerAppImpl> {
        let rdb_module = Arc::new(setup_test_rdb_module(false).await);

        // Mock id generator or use real one
        let id_generator = if use_mock_id {
            Arc::new(IdGeneratorWrapper::new_mock())
        } else {
            Arc::new(IdGeneratorWrapper::new())
        };

        // Memory cache configuration
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_secs(60)),
        };

        let descriptor_cache = Arc::new(MokaCacheImpl::new(&moka_config));
        let storage_config = Arc::new(StorageConfig {
            r#type: StorageType::Standalone,
            restore_at_startup: Some(false),
        });

        let runner_app = RdbRunnerAppImpl::new(
            TEST_PLUGIN_DIR.to_string(),
            storage_config.clone(),
            &moka_config,
            rdb_module.clone(),
            descriptor_cache.clone(),
        );
        runner_app.load_runner().await?;

        let worker_app = RdbWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            rdb_module,
            descriptor_cache,
            Arc::new(runner_app),
        );

        Ok(worker_app)
    }

    #[test]
    fn invalid_builtin_settings_are_rejected() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            crate::app::worker::assert_invalid_builtin_settings_are_rejected(&app).await
        })
    }

    #[test]
    fn only_the_static_workers_of_a_runner_are_released() -> Result<()> {
        use infra::infra::worker::pubsub::UseChanWorkerPubSubRepository;
        use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let worker = |name: &str, use_static: bool| WorkerData {
                name: name.to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                use_static,
                ..Default::default()
            };
            let kept = app.create(&worker("release_of_static", true)).await?;
            app.create(&worker("release_of_fresh", false)).await?;
            let mut released = app.chan_worker_pubsub_repository().subscribe().await;

            app.release_static_workers_of(&RunnerId { value: 1 }).await;

            let message = tokio::time::timeout(Duration::from_secs(5), released.recv()).await??;
            let notified: Worker = ProstMessageCodec::deserialize_message(&message)?;
            assert_eq!(notified.id, Some(kept));
            assert!(released.try_recv().is_err(), "only the static worker");
            Ok(())
        })
    }

    #[test]
    fn test_integrated() -> Result<()> {
        // Test creating multiple workers, finding them, updating one, and deleting one
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            let w1 = WorkerData {
                name: "test_rdb_1".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let w2 = WorkerData {
                name: "test_rdb_2".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let w3 = WorkerData {
                name: "test_rdb_3".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };

            let id1 = app.create(&w1).await?;
            let id2 = app.create(&w2).await?;
            let id3 = app.create(&w3).await?;

            assert!(id1.value > 0);
            assert_eq!(id2.value, id1.value + 1);
            assert_eq!(id3.value, id2.value + 1);

            // Find worker list and verify count
            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(list.len(), 3);
            assert_eq!(app.count().await?, 3);

            // Update a worker
            let w4 = WorkerData {
                name: "test_rdb_updated".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let res = app.update(&id1, &Some(w4.clone())).await?;
            assert!(res);

            let found = app.find(&id1).await?;
            assert!(found.is_some());
            let worker_data = found.and_then(|w| w.data);
            assert!(worker_data.is_some());
            assert_eq!(worker_data.unwrap().name, w4.name);

            let found_by_name = app.find_by_name("test_rdb_updated").await?;
            assert!(found_by_name.is_some());

            let deleted = app.delete(&id1).await?;
            assert!(deleted);

            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(list.len(), 2);
            assert_eq!(app.count().await?, 2);

            // Cleanup
            let _ = app.delete_all().await?;

            Ok(())
        })
    }

    #[test]
    fn test_upsert_by_name() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            let w1 = WorkerData {
                name: "test_upsert_rdb".to_string(),
                description: "original".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };

            // First upsert: should create
            let id1 = app.upsert_by_name(&w1).await?;
            assert!(id1.value > 0);

            let found = app.find(&id1).await?;
            assert!(found.is_some());
            assert_eq!(
                found.as_ref().unwrap().data.as_ref().unwrap().description,
                "original"
            );

            // Second upsert with same name but different data: should update, same id
            let w2 = WorkerData {
                name: "test_upsert_rdb".to_string(),
                description: "updated".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let id2 = app.upsert_by_name(&w2).await?;
            assert_eq!(id1.value, id2.value);

            let found = app.find(&id2).await?;
            assert_eq!(
                found.as_ref().unwrap().data.as_ref().unwrap().description,
                "updated"
            );

            // Third upsert with identical data: should succeed without error
            let id3 = app.upsert_by_name(&w2).await?;
            assert_eq!(id1.value, id3.value);

            // Cleanup
            let _ = app.delete_all().await?;

            Ok(())
        })
    }

    #[test]
    fn test_create_temp() -> Result<()> {
        // Test creating a temporary worker, finding it, and deleting it
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            let temp_worker = WorkerData {
                name: "temp_rdb_worker".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };

            let id = app
                .create_temp(temp_worker.clone(), crate::app::worker::test_temp_job())
                .await?
                .id
                .unwrap();
            assert!(id.value > 0);

            // Find the worker
            let found = app.find(&id).await?;
            assert!(found.is_some());
            let worker_data = found.and_then(|w| w.data);
            assert!(worker_data.is_some());
            assert!(
                worker_data
                    .as_ref()
                    .unwrap()
                    .name
                    .starts_with(&format!("__{}_", temp_worker.name))
            );

            let deleted = app.delete_temp(&id).await?;
            assert!(deleted);

            let not_found = app.find(&id).await?;
            assert!(not_found.is_none());

            Ok(())
        })
    }

    #[test]
    fn cancelling_temp_worker_cache_creation_leaves_no_fallback_entry() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let temp_worker_cache = Arc::new(DashMap::new());
            let worker_id = WorkerId { value: 9_901 };
            let worker = Worker {
                id: Some(worker_id),
                data: Some(WorkerData::default()),
            };
            let (cache_started_tx, cache_started_rx) = tokio::sync::oneshot::channel();
            let cache = temp_worker_cache.clone();
            let task = tokio::spawn(async move {
                cache_temp_worker_after_moka(&cache, worker_id, worker, move |worker| async move {
                    let _worker = worker;
                    let _ = cache_started_tx.send(());
                    std::future::pending::<Result<Worker>>().await
                })
                .await
            });
            cache_started_rx.await?;
            task.abort();
            let _ = task.await;

            assert!(!temp_worker_cache.contains_key(&worker_id.value));
            Ok(())
        })
    }

    async fn create_test_app_with_short_ttl() -> Result<RdbWorkerAppImpl> {
        let rdb_module = Arc::new(setup_test_rdb_module(false).await);
        let id_generator = Arc::new(IdGeneratorWrapper::new());

        // Very short TTL for testing cache expiration behavior
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_millis(100)),
        };

        let descriptor_cache = Arc::new(MokaCacheImpl::new(&moka_config));
        let storage_config = Arc::new(StorageConfig {
            r#type: StorageType::Standalone,
            restore_at_startup: Some(false),
        });

        let runner_app = RdbRunnerAppImpl::new(
            TEST_PLUGIN_DIR.to_string(),
            storage_config.clone(),
            &moka_config,
            rdb_module.clone(),
            descriptor_cache.clone(),
        );
        runner_app.load_runner().await?;

        let worker_app = RdbWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            rdb_module,
            descriptor_cache,
            Arc::new(runner_app),
        );

        Ok(worker_app)
    }

    #[test]
    fn temp_worker_is_recorded_with_its_job_and_start() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            crate::app::worker::assert_temp_worker_is_recorded_with_its_job(
                &app,
                RunnerId { value: 1 },
            )
            .await
        })
    }

    #[test]
    fn test_create_temp_survives_cache_ttl() -> Result<()> {
        // Test that temporary workers survive MokaCache TTL expiration
        TEST_RUNTIME.block_on(async {
            let app = create_test_app_with_short_ttl().await?;
            let runner_settings = Vec::<u8>::new();

            let temp_worker = WorkerData {
                name: "temp_ttl_worker".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };

            let id = app
                .create_temp(temp_worker.clone(), crate::app::worker::test_temp_job())
                .await?
                .id
                .unwrap();
            assert!(id.value > 0);

            // Wait for MokaCache TTL to expire (100ms + buffer)
            tokio::time::sleep(Duration::from_millis(200)).await;

            // Worker should still be found via temp_worker_cache fallback
            let found = app.find(&id).await?;
            assert!(
                found.is_some(),
                "temporary worker should survive MokaCache TTL expiration"
            );

            let worker_data = found.and_then(|w| w.data);
            assert!(worker_data.is_some());
            assert!(
                worker_data
                    .as_ref()
                    .unwrap()
                    .name
                    .starts_with(&format!("__{}_", temp_worker.name))
            );

            // delete_temp should still work after TTL expiration
            let deleted = app.delete_temp(&id).await?;
            assert!(deleted);

            // After deletion, worker should not be found
            let not_found = app.find(&id).await?;
            assert!(not_found.is_none());

            Ok(())
        })
    }

    // A worker stored with the default channel reads back as `channel: None`
    // (the storage read boundary maps the default name to absence). The RDB
    // dispatcher resolves the default channel to its literal name via
    // `channel_concurrency_pair`, so `find_worker_ids_by_channel` must still
    // match a `None`-channel worker against the default channel name; otherwise
    // periodic / run_after / DbOnly jobs on the default channel never dispatch.
    #[test]
    fn find_worker_ids_by_channel_matches_default_channel_worker() -> Result<()> {
        use infra::infra::job::rows::UseJobqueueAndCodec;
        let default_channel = JobqueueAndCodec::DEFAULT_CHANNEL_NAME.to_string();

        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            // Default-channel worker (channel omitted -> None in the domain).
            let default_worker = WorkerData {
                name: "default-channel-dispatch".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                channel: None,
                ..Default::default()
            };
            // Custom-channel worker that must not be matched by the default name.
            let custom_worker = WorkerData {
                name: "custom-channel-dispatch".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                channel: Some("custom-dispatch-channel".to_string()),
                ..Default::default()
            };

            let default_id = app.create(&default_worker).await?;
            let custom_id = app.create(&custom_worker).await?;

            // The dispatcher queries by the literal default channel name.
            let default_ids = app.find_worker_ids_by_channel(&default_channel).await?;
            assert!(
                default_ids.contains(&default_id),
                "default-channel worker must be dispatchable under the default channel name"
            );
            assert!(
                !default_ids.contains(&custom_id),
                "custom-channel worker must not match the default channel"
            );

            let custom_ids = app
                .find_worker_ids_by_channel(&"custom-dispatch-channel".to_string())
                .await?;
            assert_eq!(custom_ids, vec![custom_id]);

            Ok(())
        })
    }

    // Temp worker names are told apart by their prefix, so persistent workers
    // may not take it, and nothing is written when one tries.
    #[test]
    fn test_persistent_worker_names_cannot_take_the_temp_prefix() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let named = |name: &str| WorkerData {
                name: name.to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            assert!(app.create(&named("__reserved")).await.is_err());
            assert!(app.upsert_by_name(&named("__reserved")).await.is_err());
            assert!(app.find_by_name("__reserved").await?.is_none());

            let id = app.create(&named("_single")).await?;
            app.create(&named("in__middle")).await?;
            assert!(app.update(&id, &Some(named("__renamed"))).await.is_err());
            assert_eq!(
                app.find(&id).await?.and_then(|w| w.data).map(|d| d.name),
                Some("_single".to_string())
            );

            let temp_id = app
                .create_temp(named("temp"), crate::app::worker::test_temp_job())
                .await?
                .id
                .unwrap();
            let temp_name = app
                .find(&temp_id)
                .await?
                .and_then(|w| w.data)
                .map(|d| d.name);
            assert!(
                temp_name
                    .as_deref()
                    .is_some_and(|n| n.starts_with("__temp_")),
                "{temp_name:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn test_renamed_worker_is_not_found_by_its_old_name() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let named = |name: &str| WorkerData {
                name: name.to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let id = app.create(&named("standalone_old")).await?;
            assert!(app.find_by_name("standalone_old").await?.is_some());
            app.update(&id, &Some(named("standalone_new"))).await?;
            assert!(app.find_by_name("standalone_old").await?.is_none());
            assert_eq!(
                app.find_by_name("standalone_new").await?.and_then(|w| w.id),
                Some(id)
            );
            Ok(())
        })
    }

    #[test]
    fn test_delete_all_removes_temp_workers_too() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let temp_id = app
                .create_temp(
                    WorkerData {
                        name: "deleted_with_all".to_string(),
                        runner_id: Some(RunnerId { value: 1 }),
                        ..Default::default()
                    },
                    crate::app::worker::test_temp_job(),
                )
                .await?
                .id
                .unwrap();
            app.delete_all().await?;
            assert!(app.find(&temp_id).await?.is_none());
            Ok(())
        })
    }

    // A temp worker can hold DB_ONLY jobs, which only the RDB dispatcher runs,
    // so it must be listed for its channel like a persistent worker.
    #[test]
    fn find_worker_ids_by_channel_includes_temp_workers() -> Result<()> {
        use infra::infra::job::rows::UseJobqueueAndCodec;
        use proto::jobworkerp::data::QueueType;
        let default_channel = JobqueueAndCodec::DEFAULT_CHANNEL_NAME.to_string();

        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let persistent_id = app
                .create(&WorkerData {
                    name: "listed-persistent".to_string(),
                    runner_id: Some(RunnerId { value: 1 }),
                    ..Default::default()
                })
                .await?;
            // Read once so that a stale list would be cached.
            let _ = app.find_worker_ids_by_channel(&default_channel).await?;
            let temp_id = app
                .create_temp(
                    WorkerData {
                        name: "listed-db-only-temp".to_string(),
                        runner_id: Some(RunnerId { value: 1 }),
                        queue_type: QueueType::DbOnly as i32,
                        ..Default::default()
                    },
                    crate::app::worker::test_temp_job(),
                )
                .await?
                .id
                .unwrap();

            let ids = app.find_worker_ids_by_channel(&default_channel).await?;
            assert!(
                ids.contains(&persistent_id),
                "persistent worker missing: {ids:?}"
            );
            assert!(ids.contains(&temp_id), "temp worker missing: {ids:?}");
            Ok(())
        })
    }
}
