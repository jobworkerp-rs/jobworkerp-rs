use anyhow::Result;
use async_trait::async_trait;
use infra::infra::job::rows::UseJobqueueAndCodec;
use infra::infra::module::HybridRepositoryModule;
use infra::infra::module::rdb::{RdbChanRepositoryModule, UseRdbChanRepositoryModule};
use infra::infra::module::redis::{RedisRepositoryModule, UseRedisRepositoryModule};
use infra::infra::worker::event::UseWorkerPublish;
use infra::infra::worker::rdb::{RdbWorkerRepository, UseRdbWorkerRepository};
use infra::infra::worker::redis::{RedisWorkerRepository, UseRedisWorkerRepository};
use infra::infra::{IdGeneratorWrapper, UseIdGenerator};
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::moka::{MokaCacheConfig, MokaCacheImpl, UseMokaCache};
use proto::jobworkerp::data::{Worker, WorkerData, WorkerId};
use std::sync::Arc;

// use crate::app::worker::builtin::{BuiltinWorker, BuiltinWorkerTrait};

use crate::app::runner::{
    RunnerApp, RunnerDataWithDescriptor, UseRunnerApp, UseRunnerAppParserWithCache,
    UseRunnerParserWithCache,
};

use super::super::{StorageConfig, UseStorageConfig};
use super::{
    TempWorkerEntry, TempWorkerJob, TempWorkerRecord, WorkerApp, WorkerAppCacheHelper,
    is_temp_worker_name, is_unique_violation, temp_worker_data, validate_persistent_worker_name,
};

#[derive(Clone, Debug)]
pub struct HybridWorkerAppImpl {
    storage_config: Arc<StorageConfig>,
    id_generator: Arc<IdGeneratorWrapper>,
    moka_cache: MokaCacheImpl<Arc<String>, Worker>,
    list_memory_cache: MokaCacheImpl<Arc<String>, Vec<Worker>>,
    temp_list_memory_cache: MokaCacheImpl<Arc<String>, Vec<Worker>>,
    repositories: Arc<HybridRepositoryModule>,
    descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    runner_app: Arc<dyn RunnerApp + 'static>,
}

impl HybridWorkerAppImpl {
    pub fn new(
        storage_config: Arc<StorageConfig>,
        id_generator: Arc<IdGeneratorWrapper>,
        moka_config: &MokaCacheConfig,
        repositories: Arc<HybridRepositoryModule>,
        descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
        runner_app: Arc<dyn RunnerApp + 'static>,
    ) -> Self {
        let list_memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(moka_config);
        let temp_list_memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(moka_config);

        let memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(moka_config);
        Self {
            storage_config,
            id_generator,
            moka_cache: memory_cache,
            list_memory_cache,
            temp_list_memory_cache,
            repositories,
            descriptor_cache,
            runner_app,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn find_list_cache_key(
        runner_types: &[i32],
        channel: Option<&String>,
        limit: Option<i32>,
        offset: Option<i64>,
        name_filter: Option<&String>,
        is_periodic: Option<bool>,
        runner_ids: &[i64],
        sort_by: Option<proto::jobworkerp::data::WorkerSortField>,
        ascending: Option<bool>,
    ) -> String {
        let mut key = "worker_list:".to_string();
        if !runner_types.is_empty() {
            // sort and distinct runner types
            let runner_types = runner_types
                .iter()
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>();
            key.push_str(
                &runner_types
                    .iter()
                    .map(|t| t.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            );
            key.push(':');
        }
        if let Some(c) = channel {
            key.push_str(c);
            key.push(':');
        }
        if let Some(l) = limit {
            key.push_str(&l.to_string());
            key.push(':');
        }
        if let Some(o) = offset {
            key.push_str(&o.to_string());
        } else {
            key.push('0');
        }
        key.push(':');
        if let Some(nf) = name_filter {
            key.push_str(nf);
        }
        key.push(':');
        if let Some(is_per) = is_periodic {
            key.push_str(&is_per.to_string());
        }
        key.push(':');
        if !runner_ids.is_empty() {
            // sort and distinct runner ids
            let runner_ids = runner_ids.iter().collect::<std::collections::BTreeSet<_>>();
            key.push_str(
                &runner_ids
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        key.push(':');
        if let Some(sb) = sort_by {
            key.push_str(&(sb as i32).to_string());
        }
        key.push(':');
        if let Some(asc) = ascending {
            key.push_str(&asc.to_string());
        }
        key
    }
}

// TODO now, hybrid repository (or redis?) version only
#[async_trait]
impl WorkerApp for HybridWorkerAppImpl {
    async fn create(&self, worker: &WorkerData) -> Result<WorkerId> {
        validate_persistent_worker_name(&worker.name)?;
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        let _ = self
            .validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?
            .ok_or_else(|| {
                JobWorkerError::InvalidParameter("runner settings not provided".to_string())
            })?;
        let wdata = worker.clone();
        let wid = {
            let db = self.rdb_worker_repository().db_pool();
            let mut tx = db.begin().await.map_err(JobWorkerError::DBError)?;
            let id = self
                .rdb_worker_repository()
                .create(&mut *tx, &wdata)
                .await?;
            tx.commit().await.map_err(JobWorkerError::DBError)?;
            id
        };
        tracing::debug!("created worker: {:?}", wid);
        // Nothing is cached until it is read; a name entry left by a deleted
        // worker of the same name must not answer for this one.
        let _ = self
            .redis_worker_repository()
            .uncache(&[], &[worker.name.as_str()])
            .await;
        self.clear_worker_cache(Some(&wid), Some(&worker.name))
            .await;
        let _ = self
            .redis_worker_repository()
            .publish_worker_changed(&wid, &wdata)
            .await;
        Ok(wid)
    }

    async fn create_temp(&self, worker: WorkerData, job: TempWorkerJob) -> Result<Worker> {
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        let _ = self
            .validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?
            .ok_or_else(|| {
                JobWorkerError::InvalidParameter("runner settings not provided".to_string())
            })?;
        let wdata = temp_worker_data(worker);
        let wid = WorkerId {
            value: self.id_generator().generate_id()?,
        };
        tracing::debug!("create temp worker: {:?}", wid);
        let w = Worker {
            id: Some(wid),
            data: Some(wdata.clone()),
        };
        self.redis_worker_repository()
            .upsert_temp(&TempWorkerRecord::new(
                w.clone(),
                job,
                command_utils::util::datetime::now_millis(),
            ))
            .await?;
        // Its name makes this clear only the temp worker list, here and in the
        // processes notified below.
        self.clear_worker_cache(Some(&wid), Some(&wdata.name)).await;
        let _ = self
            .redis_worker_repository()
            .publish_worker_changed(&wid, &wdata)
            .await;
        Ok(w)
    }

    async fn find_all_temp_entries(&self) -> Result<Vec<TempWorkerEntry>> {
        self.redis_worker_repository().find_all_temp_entries().await
    }

    async fn find_temp_entry(&self, id: &WorkerId) -> Result<Option<TempWorkerEntry>> {
        self.redis_worker_repository().find_temp_entry(id).await
    }

    async fn mark_temp_started(&self, id: &WorkerId, started_at: i64) -> Result<bool> {
        self.redis_worker_repository()
            .mark_temp_started(id, started_at)
            .await
    }

    async fn upsert_by_name(&self, worker: &WorkerData) -> Result<WorkerId> {
        validate_persistent_worker_name(&worker.name)?;
        let wsid = worker
            .runner_id
            .ok_or_else(|| JobWorkerError::InvalidParameter("runner_id is required".to_string()))?;
        let _ = self
            .validate_runner_settings_data(&wsid, worker.runner_settings.as_slice())
            .await?
            .ok_or_else(|| {
                JobWorkerError::InvalidParameter("runner settings not provided".to_string())
            })?;

        // update-first: try UPDATE WHERE name = ?
        if let Some(wid) = self.rdb_worker_repository().update_by_name(worker).await? {
            let _ = self
                .redis_worker_repository()
                .uncache(&[wid], &[worker.name.as_str()])
                .await;
            self.clear_worker_cache(Some(&wid), Some(&worker.name))
                .await;
            let _ = self
                .redis_worker_repository()
                .publish_worker_changed(&wid, worker)
                .await;
            return Ok(wid);
        }

        // not updated: try INSERT (delegates to create which handles rdb + redis + pubsub)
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
            if let Some(Worker {
                id: _,
                data: Some(owdat),
            }) = self.find(id).await?
            {
                let wsid = w.runner_id.or(owdat.runner_id).ok_or_else(|| {
                    JobWorkerError::InvalidParameter("runner_id is required".to_string())
                })?;
                let _ = self
                    .validate_runner_settings_data(&wsid, w.runner_settings.as_slice())
                    .await?
                    .ok_or_else(|| {
                        JobWorkerError::InvalidParameter("runner settings not provided".to_string())
                    })?;
                let wdata = w.clone();
                // use rdb
                let pool = self.rdb_worker_repository().db_pool();
                let mut tx = pool.begin().await.map_err(JobWorkerError::DBError)?;
                self.rdb_worker_repository()
                    .update(&mut *tx, id, &wdata)
                    .await?;
                tx.commit().await.map_err(JobWorkerError::DBError)?;

                // Both names: the cache keyed by the old name would still
                // answer for this worker after a rename.
                let _ = self
                    .redis_worker_repository()
                    .uncache(&[*id], &[owdat.name.as_str(), w.name.as_str()])
                    .await;
                self.clear_worker_cache(Some(id), Some(&owdat.name)).await;
                if owdat.name != w.name {
                    self.clear_cache_by_name(&w.name).await;
                    // Lets the notified processes drop the old name as well.
                    let _ = self
                        .redis_worker_repository()
                        .publish_worker_changed(id, &owdat)
                        .await;
                }

                let _ = self
                    .redis_worker_repository()
                    .publish_worker_changed(id, &wdata)
                    .await;

                Ok(true)
            } else {
                Err(JobWorkerError::NotFound(format!("worker not found: id={}", id.value)).into())
            }
        } else {
            // empty data, only clear cache
            self.clear_cache(id).await;
            Ok(false)
        }
    }

    async fn delete(&self, id: &WorkerId) -> Result<bool> {
        let deleted = self.find(id).await?.and_then(|w| w.data);
        let res = if let Some(wd) = deleted.as_ref() {
            let _ = self.rdb_worker_repository().delete(id).await?;
            let _ = self
                .redis_worker_repository()
                .uncache(&[*id], &[wd.name.as_str()])
                .await;
            self.clear_worker_cache(Some(id), Some(&wd.name)).await;
            Ok(true)
        } else {
            Ok(false)
        };
        let _ = self
            .redis_worker_repository()
            .publish_worker_deleted(id, deleted.as_ref())
            .await;
        res
    }

    // Delete a temp worker from Redis and clear in-memory cache (not from RDB).
    // No pubsub notification needed: create_temp forces use_static=false,
    // so no runner pool is created for them (see RunnerFactoryWithPoolMap::add_and_get_runner).
    async fn delete_temp(&self, id: &WorkerId) -> Result<bool> {
        let result = self.redis_worker_repository().delete_temp(id).await?;
        self.clear_temp_worker_cache(id).await;
        Ok(result)
    }

    async fn delete_all(&self) -> Result<bool> {
        let workers = self
            .rdb_worker_repository()
            .find_list(vec![], None, None, None, None, None, vec![], None, None)
            .await?;
        let res = self.rdb_worker_repository().delete_all().await?;
        let ids: Vec<WorkerId> = workers.iter().filter_map(|w| w.id).collect();
        let names: Vec<&str> = workers
            .iter()
            .filter_map(|w| w.data.as_ref().map(|d| d.name.as_str()))
            .collect();
        let _ = self.redis_worker_repository().uncache(&ids, &names).await;
        let _ = self.redis_worker_repository().delete_all_temp().await;
        self.clear_cache_all().await;
        let _ = self
            .redis_worker_repository()
            .publish_worker_all_deleted()
            .await;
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
            .redis_worker_repository()
            .publish_worker_changed(id, wd)
            .await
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
            .redis_worker_repository()
            .publish_worker_all_deleted()
            .await
            .inspect_err(|e| tracing::error!("failed to publish worker all deleted: {:?}", e));
        Ok(true)
    }

    async fn find(&self, id: &WorkerId) -> Result<Option<Worker>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_cache_key(id));
        tracing::debug!("find worker: {}, cache key: {}", id.value, k);
        self.moka_cache
            .with_cache_if_some(&k, || async {
                tracing::trace!("not find from memory");
                let redis = self.redis_worker_repository();
                match redis.find_cached(id).await {
                    Ok(Some(w)) => return Ok(Some(w)),
                    Ok(None) => {}
                    Err(err) => tracing::warn!("not find from redis by error: {}", err),
                }
                match redis.find_temp(id).await {
                    Ok(Some(w)) => return Ok(Some(w)),
                    Ok(None) => {}
                    Err(err) => tracing::warn!("not find temp worker by error: {}", err),
                }
                let found = self.rdb_worker_repository().find(id).await?;
                if let Some(w) = found.as_ref() {
                    let _ = redis.cache(w).await;
                }
                Ok(found)
            })
            .await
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
        // Temp workers are never looked up by name and have no RDB record.
        if is_temp_worker_name(name) {
            return Ok(None);
        }
        let k = Arc::new(Self::find_name_cache_key(name));
        tracing::debug!("find worker: {}, cache key: {}", name, k);
        self.moka_cache
            .with_cache_if_some(&k, || async {
                tracing::debug!("not find from memory");
                let redis = self.redis_worker_repository();
                match redis.find_cached_by_name(name).await {
                    Ok(Some(w)) => return Ok(Some(w)),
                    Ok(None) => {}
                    Err(err) => tracing::warn!("not find from redis by error: {}", err),
                }
                let found = self.rdb_worker_repository().find_by_name(name).await?;
                if let Some(w) = found.as_ref() {
                    let _ = redis.cache(w).await;
                }
                Ok(found)
            })
            .await
    }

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
        let k = Arc::new(Self::find_list_cache_key(
            runner_types.as_slice(),
            channel.as_ref(),
            limit,
            offset,
            name_filter.as_ref(),
            is_periodic,
            runner_ids.as_slice(),
            sort_by,
            ascending,
        ));
        self.list_memory_cache()
            .with_cache(&k, || async move {
                tracing::debug!("worker list from rdb: ({:?}, {:?})", limit, offset);
                // fallback to rdb if rdb is enabled
                let list = self
                    .rdb_worker_repository()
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
                    .await?;
                let _ = self.redis_worker_repository().cache_all(&list).await;
                Ok(list)
            })
            .await
    }

    // The RDB dispatcher picks the workers of a channel from this list, so it
    // holds every persistent worker (from the RDB) and every temp worker.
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
        // Unreadable temp workers must not hold back the persistent ones, and
        // the failure is not cached.
        let temp_workers = self
            .temp_list_memory_cache
            .with_cache(&k, || async {
                self.redis_worker_repository().find_all_temp().await
            })
            .await
            .unwrap_or_else(|err| {
                tracing::warn!("temp workers not found by error: {:?}", err);
                vec![]
            });
        workers.extend(temp_workers);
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
        // Delegate to RDB repository for filtering queries
        self.rdb_worker_repository()
            .count_by(runner_types, channel, name_filter, is_periodic, runner_ids)
            .await
    }

    async fn count_by_channel(&self) -> Result<Vec<(String, i64)>>
    where
        Self: Send + 'static,
    {
        // Delegate to RDB repository for channel statistics
        self.rdb_worker_repository().count_by_channel().await
    }

    // for pubsub (XXX common logic...)
    async fn clear_cache_by(&self, id: Option<&WorkerId>, name: Option<&String>) -> Result<()> {
        self.clear_worker_cache(id, name.map(String::as_str)).await;
        Ok(())
    }
}
impl UseRdbChanRepositoryModule for HybridWorkerAppImpl {
    fn rdb_repository_module(&self) -> &RdbChanRepositoryModule {
        &self.repositories.rdb_chan_module
    }
}

impl UseStorageConfig for HybridWorkerAppImpl {
    fn storage_config(&self) -> &StorageConfig {
        &self.storage_config
    }
}
impl UseIdGenerator for HybridWorkerAppImpl {
    fn id_generator(&self) -> &IdGeneratorWrapper {
        &self.id_generator
    }
}

impl UseRedisRepositoryModule for HybridWorkerAppImpl {
    fn redis_repository_module(&self) -> &RedisRepositoryModule {
        &self.repositories.redis_module
    }
}
impl jobworkerp_base::codec::UseProstCodec for HybridWorkerAppImpl {}
impl UseJobqueueAndCodec for HybridWorkerAppImpl {}

impl UseRunnerApp for HybridWorkerAppImpl {
    fn runner_app(&self) -> Arc<dyn RunnerApp> {
        self.runner_app.clone()
    }
}
impl UseRunnerParserWithCache for HybridWorkerAppImpl {
    fn descriptor_cache(&self) -> &MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor> {
        &self.descriptor_cache
    }
}

impl UseRunnerAppParserWithCache for HybridWorkerAppImpl {}

#[async_trait]
impl WorkerAppCacheHelper for HybridWorkerAppImpl {
    fn memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Worker> {
        &self.moka_cache
    }
    fn list_memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Vec<Worker>> {
        &self.list_memory_cache
    }
    async fn clear_temp_list_cache(&self) {
        let _ = self.temp_list_memory_cache.clear().await;
    }
}
// create test
#[cfg(test)]
mod tests {
    use crate::app::StorageConfig;
    use crate::app::runner::RunnerApp;
    use crate::app::runner::hybrid::HybridRunnerAppImpl;
    use crate::app::worker::hybrid::HybridWorkerAppImpl;
    use crate::app::worker::{WorkerApp, WorkerAppCacheHelper};
    use crate::module::test::TEST_PLUGIN_DIR;
    use anyhow::Result;
    use infra::infra::IdGeneratorWrapper;
    use infra::infra::job::rows::{JobqueueAndCodec, UseJobqueueAndCodec};
    use infra::infra::module::HybridRepositoryModule;
    use infra::infra::module::rdb::test::setup_test_rdb_module;
    use infra::infra::module::redis::test::setup_test_redis_module;
    use infra::infra::worker::redis::{RedisWorkerRepository, UseRedisWorkerRepository};
    use infra_utils::infra::test::TEST_RUNTIME;
    use memory_utils::cache::moka::MokaCacheImpl;
    use memory_utils::cache::moka::UseMokaCache;
    use proto::jobworkerp::data::{RunnerId, StorageType, WorkerData};
    use std::sync::Arc;
    use std::time::Duration;

    async fn create_test_app(use_mock_id: bool) -> Result<HybridWorkerAppImpl> {
        let rdb_module = setup_test_rdb_module(false).await;
        let redis_module = setup_test_redis_module().await;
        let repositories = Arc::new(HybridRepositoryModule {
            redis_module,
            rdb_chan_module: rdb_module,
        });
        // mock id generator (generate 1 until called set method)
        let id_generator = if use_mock_id {
            Arc::new(IdGeneratorWrapper::new_mock())
        } else {
            Arc::new(IdGeneratorWrapper::new())
        };
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_secs(10)),
        };
        let descriptor_cache = Arc::new(MokaCacheImpl::new(&moka_config));
        let storage_config = Arc::new(StorageConfig {
            r#type: StorageType::Scalable,
            restore_at_startup: Some(false),
        });
        let runner_app = HybridRunnerAppImpl::new(
            TEST_PLUGIN_DIR.to_string(),
            storage_config.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache.clone(),
            id_generator.clone(),
        );
        runner_app.load_runner().await?;
        let worker_app = HybridWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            repositories.clone(),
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
    fn test_integrated() -> Result<()> {
        // test create 3 workers and find list and update 1 worker and find list and delete 1 worker and find list
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();
            let w1 = WorkerData {
                name: "test1".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let w2 = WorkerData {
                name: "test2".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let w3 = WorkerData {
                name: "test3".to_string(),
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
            // find list
            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(list.len(), 3);
            assert_eq!(app.count().await?, 3);
            // update
            let w4 = WorkerData {
                name: "test4".to_string(),
                runner_settings: runner_settings.clone(),
                // runner_id: Some(RunnerId { value: 10000 }),
                ..Default::default()
            };
            let res = app.update(&id1, &Some(w4.clone())).await?;
            assert!(res);

            let f = app.find(&id1).await?;
            assert!(f.is_some());
            let fd = f.and_then(|w| w.data);
            assert!(fd.is_some());
            assert_eq!(fd.unwrap().name, w4.name);
            // find list
            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(list.len(), 3);
            assert_eq!(app.count().await?, 3);
            // delete
            let res = app.delete(&id1).await?;
            assert!(res);
            // find list
            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(app.count().await?, 2);
            assert_eq!(list.len(), 2);
            Ok(())
        })
    }

    #[test]
    fn test_upsert_by_name() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            let w1 = WorkerData {
                name: "test_upsert_hybrid".to_string(),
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
                name: "test_upsert_hybrid".to_string(),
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
    fn test_create_temp() -> Result<()> {
        // Test creating a temporary worker, finding it, and deleting it
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();
            let temp_worker = WorkerData {
                name: "temp_worker".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };

            let id = app
                .create_temp(temp_worker, crate::app::worker::test_temp_job())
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
                    .starts_with("__temp_worker_")
            );

            let deleted = app.delete_temp(&id).await?;
            assert!(deleted);

            let not_found = app.find(&id).await?;
            assert!(not_found.is_none());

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

    // The RDB dispatcher picks the workers of a channel from this list, so a
    // worker created through RDB must be in it while temp workers sit in Redis.
    #[test]
    fn test_created_worker_is_listed_with_temp_workers_present() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let persistent = WorkerData {
                name: "listed_periodic".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                periodic_interval: 60_000,
                ..Default::default()
            };
            let id = app.create(&persistent).await?;
            let temp = WorkerData {
                name: "listed_temp".to_string(),
                runner_id: Some(RunnerId { value: 1 }),
                ..Default::default()
            };
            let temp_id = app
                .create_temp(temp, crate::app::worker::test_temp_job())
                .await?
                .id
                .unwrap();

            let ids = app
                .find_worker_ids_by_channel(&JobqueueAndCodec::DEFAULT_CHANNEL_NAME.to_string())
                .await?;
            assert!(ids.contains(&id), "persistent worker missing: {ids:?}");
            assert!(ids.contains(&temp_id), "temp worker missing: {ids:?}");
            Ok(())
        })
    }

    fn command_worker(name: &str) -> WorkerData {
        WorkerData {
            name: name.to_string(),
            runner_id: Some(RunnerId { value: 1 }),
            ..Default::default()
        }
    }

    // Temp workers come and go with every workflow task; their changes must
    // not make the processes reread the persistent workers from the RDB.
    #[test]
    fn test_temp_worker_changes_keep_the_persistent_list() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let key = Arc::new(HybridWorkerAppImpl::find_all_list_cache_key());
            let persistent_id = app.create(&command_worker("kept_list")).await?;
            let _ = app.find_all_worker_list().await?;
            assert!(app.list_memory_cache().find_cache(&key).await.is_some());

            let temp_id = app
                .create_temp(
                    command_worker("kept_list_temp"),
                    crate::app::worker::test_temp_job(),
                )
                .await?
                .id
                .unwrap();
            let temp_name = app.find(&temp_id).await?.and_then(|w| w.data).unwrap().name;
            assert!(app.list_memory_cache().find_cache(&key).await.is_some());
            assert!(app.temp_list_memory_cache.find_cache(&key).await.is_none());
            // As a process notified of the temp worker does.
            app.clear_cache_by(Some(&temp_id), Some(&temp_name)).await?;
            assert!(app.list_memory_cache().find_cache(&key).await.is_some());
            let ids = app
                .find_worker_ids_by_channel(&JobqueueAndCodec::DEFAULT_CHANNEL_NAME.to_string())
                .await?;
            assert!(
                ids.contains(&persistent_id) && ids.contains(&temp_id),
                "{ids:?}"
            );

            // A persistent worker's change does drop it.
            app.clear_cache_by(Some(&persistent_id), Some(&"kept_list".to_string()))
                .await?;
            assert!(app.list_memory_cache().find_cache(&key).await.is_none());
            Ok(())
        })
    }

    #[test]
    fn test_found_workers_are_cached_one_by_one() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let redis = app.redis_worker_repository();
            let id1 = app.create(&command_worker("cached_one")).await?;
            let id2 = app.create(&command_worker("cached_two")).await?;
            assert_eq!(redis.find_cached(&id1).await?, None);

            app.find(&id1).await?;
            app.find_by_name("cached_two").await?;
            assert!(redis.find_cached(&id1).await?.is_some());
            assert!(redis.find_cached_by_name("cached_one").await?.is_some());
            assert!(redis.find_cached_by_name("cached_two").await?.is_some());

            // Renamed while the id entry is gone: the old name still goes.
            redis.uncache(&[id1], &[]).await?;
            app.update(&id1, &Some(command_worker("cached_one_renamed")))
                .await?;
            assert_eq!(redis.find_cached(&id1).await?, None);
            assert_eq!(redis.find_cached_by_name("cached_one").await?, None);
            assert!(app.find_by_name("cached_one").await?.is_none());
            // The other worker is untouched.
            assert!(redis.find_cached_by_name("cached_two").await?.is_some());

            app.delete(&id2).await?;
            assert_eq!(redis.find_cached(&id2).await?, None);
            assert_eq!(redis.find_cached_by_name("cached_two").await?, None);
            Ok(())
        })
    }

    // Another process learns of a rename or a deletion only through pubsub;
    // the events carry the names it has to drop.
    #[test]
    fn test_renames_and_deletions_reach_another_process() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let writer = create_test_app(false).await?;
            let reader = create_test_app(false).await?;
            let id = writer.create(&command_worker("moved")).await?;
            assert!(reader.find_by_name("moved").await?.is_some());

            writer
                .update(&id, &Some(command_worker("moved_to")))
                .await?;
            // The two events of a rename: the old definition, then the new one.
            reader
                .clear_cache_by(Some(&id), Some(&"moved".to_string()))
                .await?;
            reader
                .clear_cache_by(Some(&id), Some(&"moved_to".to_string()))
                .await?;
            assert!(reader.find_by_name("moved").await?.is_none());
            assert!(reader.find_by_name("moved_to").await?.is_some());

            writer.delete(&id).await?;
            reader
                .clear_cache_by(Some(&id), Some(&"moved_to".to_string()))
                .await?;
            assert!(reader.find_by_name("moved_to").await?.is_none());
            assert!(reader.find(&id).await?.is_none());
            Ok(())
        })
    }

    #[test]
    fn test_count_and_delete_all_cover_persistent_and_temp_workers() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let redis = app.redis_worker_repository();
            let id1 = app.create(&command_worker("counted_one")).await?;
            app.create(&command_worker("counted_two")).await?;
            let temp_id = app
                .create_temp(
                    command_worker("counted_temp"),
                    crate::app::worker::test_temp_job(),
                )
                .await?
                .id
                .unwrap();
            app.find(&id1).await?;
            // Only persistent workers are counted, as in Standalone.
            assert_eq!(app.count().await?, 2);

            app.delete_all().await?;
            assert_eq!(redis.find_cached(&id1).await?, None);
            assert_eq!(redis.find_cached_by_name("counted_one").await?, None);
            assert_eq!(redis.find_temp(&temp_id).await?, None);
            assert_eq!(app.count().await?, 0);
            Ok(())
        })
    }

    // LLM tool calls run a registered worker through a temp copy; the copy
    // must neither pool its runner nor take over the registered name.
    #[test]
    fn test_temp_copy_of_a_registered_worker_leaves_it_alone() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let registered = WorkerData {
                use_static: true,
                ..command_worker("registered")
            };
            let id = app.create(&registered).await?;
            let copy_id = app
                .create_temp(registered.clone(), crate::app::worker::test_temp_job())
                .await?
                .id
                .unwrap();

            let copy = app.find(&copy_id).await?.and_then(|w| w.data).unwrap();
            assert!(copy.name.starts_with("__registered_"), "{}", copy.name);
            assert!(!copy.use_static);
            assert_eq!(
                app.find_by_name("registered").await?.and_then(|w| w.id),
                Some(id)
            );
            assert_eq!(
                app.redis_worker_repository()
                    .find_cached_by_name("registered")
                    .await?
                    .and_then(|w| w.id),
                Some(id)
            );
            Ok(())
        })
    }

    #[test]
    fn test_upsert_use_static_find_list() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let app = create_test_app(false).await?;
            let runner_settings = Vec::<u8>::new();

            // Create worker with use_static=true via upsert_by_name
            let w1 = WorkerData {
                name: "test_static_worker".to_string(),
                description: "static worker".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                use_static: true,
                ..Default::default()
            };
            let id1 = app.upsert_by_name(&w1).await?;
            assert!(id1.value > 0);

            // Create worker with use_static=false
            let w2 = WorkerData {
                name: "test_non_static_worker".to_string(),
                description: "non-static worker".to_string(),
                runner_settings: runner_settings.clone(),
                runner_id: Some(RunnerId { value: 1 }),
                use_static: false,
                ..Default::default()
            };
            let id2 = app.upsert_by_name(&w2).await?;
            assert!(id2.value > 0);

            // FindList should return both workers
            let list = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(list.len(), 2, "Expected 2 workers, got {}", list.len());

            // Verify the static worker is in the list and has use_static=true
            let static_worker = list.iter().find(|w| w.id == Some(id1)).unwrap();
            assert!(
                static_worker.data.as_ref().unwrap().use_static,
                "use_static should be true"
            );

            // Verify the non-static worker is in the list
            let non_static_worker = list.iter().find(|w| w.id == Some(id2)).unwrap();
            assert!(
                !non_static_worker.data.as_ref().unwrap().use_static,
                "use_static should be false"
            );

            // Re-upsert with same data (idempotency check)
            let id3 = app.upsert_by_name(&w1).await?;
            assert_eq!(id1.value, id3.value);

            // FindList should still return both workers
            let list2 = app
                .find_list(vec![], None, None, None, None, None, vec![], None, None)
                .await?;
            assert_eq!(
                list2.len(),
                2,
                "Expected 2 workers after re-upsert, got {}",
                list2.len()
            );

            // find by id should also work
            let found = app.find(&id1).await?;
            assert!(found.is_some());
            assert!(found.unwrap().data.unwrap().use_static);

            // Cleanup
            let _ = app.delete_all().await?;

            Ok(())
        })
    }
}
