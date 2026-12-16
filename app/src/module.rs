pub mod background;

use crate::app::function::FunctionAppImpl;
use crate::app::function::function_set::FunctionSetAppImpl;
use crate::app::job::JobApp;
use crate::app::job::hybrid::HybridJobAppImpl;
use crate::app::job::rdb_chan::RdbChanJobAppImpl;
use crate::app::job_result::JobResultApp;
use crate::app::job_result::hybrid::HybridJobResultAppImpl;
use crate::app::job_result::rdb::RdbJobResultAppImpl;
use crate::app::plugin_install::path::InstallDir;
use crate::app::runner::hybrid::HybridRunnerAppImpl;
use crate::app::runner::rdb::RdbRunnerAppImpl;
use crate::app::runner::{RunnerApp, RunnerDataWithDescriptor};
use crate::app::worker::WorkerApp;
use crate::app::worker::hybrid::HybridWorkerAppImpl;
use crate::app::worker::rdb::RdbWorkerAppImpl;
use crate::app::{StorageConfig, WorkerConfig};
use anyhow::Result;
use infra::infra::job::queue::redis::UseRedisJobQueueRepository;
use infra::infra::job::queue::{JobQueueCancellationRepository, UseJobQueueCancellationRepository};
use infra::infra::job::status::{JobProcessingStatusRepository, UseJobProcessingStatusRepository};
use infra::infra::module::rdb::RdbChanRepositoryModule;
use infra::infra::module::{HybridRepositoryModule, RedisRdbOptionalRepositoryModule};
use infra::infra::{IdGeneratorWrapper, JobQueueConfig};
use jobworkerp_base::job_status_config::JobStatusConfig;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_runner::runner::factory::RunnerSpecFactory;
use memory_utils::cache::moka::{MokaCacheConfig, MokaCacheImpl};
use proto::jobworkerp::data::StorageType;
use std::env;
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_USER_AGENT: &str = "simple-workflow";

pub fn load_storage_config() -> StorageConfig {
    envy::prefixed("STORAGE_")
        .from_env::<StorageConfig>()
        .unwrap_or_default()
}
/// `PLUGINS_RUNNER_DIR`: comma-separated directories whose plugin files are
/// loaded at startup (default: the working directory).
pub fn plugins_runner_dir_from_env() -> String {
    env::var("PLUGINS_RUNNER_DIR").unwrap_or("./".to_string())
}

pub fn load_worker_config() -> WorkerConfig {
    envy::prefixed("WORKER_")
        .from_env::<WorkerConfig>()
        .unwrap_or_default()
}

/// Create WorkflowLoader with default HTTP client configuration
pub fn create_workflow_loader() -> Result<infra::workflow::WorkflowLoader> {
    let http_client = web_utils::reqwest::ReqwestClient::new(
        Some(DEFAULT_USER_AGENT),
        Some(std::time::Duration::from_secs(30)), // 30s timeout
        Some(std::time::Duration::from_secs(10)), // 10s connect timeout
        Some(2),                                  // 2 retries
    )?;
    infra::workflow::WorkflowLoader::new(http_client)
}

#[derive(Clone, Debug)]
pub struct AppConfigModule {
    pub storage_config: Arc<StorageConfig>,
    pub worker_config: Arc<WorkerConfig>,
    pub job_queue_config: Arc<JobQueueConfig>,
    pub runner_factory: Arc<RunnerSpecFactory>,
}
impl AppConfigModule {
    pub fn new_by_env(runner_factory: Arc<RunnerSpecFactory>) -> Self {
        Self {
            storage_config: Arc::new(load_storage_config()),
            worker_config: Arc::new(load_worker_config()),
            // XXX check dependency(infra config?)
            job_queue_config: Arc::new(
                infra::infra::load_job_queue_config_from_env().unwrap_or_default(),
            ),
            runner_factory,
        }
    }
    // shortcut method
    pub fn storage_type(&self) -> StorageType {
        self.storage_config.r#type
    }
    // shortcut method
    // pub fn use_redis_only(&self) -> bool {
    //     self.storage_config.r#type == StorageType::Redis
    // }
}

#[derive(Clone, Debug)]
pub struct AppModule {
    pub config_module: Arc<AppConfigModule>,
    pub repositories: Arc<RedisRdbOptionalRepositoryModule>,
    pub worker_app: Arc<dyn WorkerApp + 'static>,
    pub job_app: Arc<dyn JobApp + 'static>,
    pub job_result_app: Arc<dyn JobResultApp + 'static>,
    pub runner_app: Arc<dyn RunnerApp + 'static>,
    pub function_set_app: Arc<FunctionSetAppImpl>,
    pub function_app: Arc<FunctionAppImpl>,
    pub descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    pub workflow_loader: Arc<infra::workflow::WorkflowLoader>,
    /// Shared ChanFeedSenderStore for Standalone mode (None in Scalable mode)
    pub feed_sender_store: Option<Arc<infra::infra::feed::chan::ChanFeedSenderStore>>,
    /// Feed publisher for both modes (used by EnqueueWithClientStream)
    pub feed_publisher: Arc<dyn infra::infra::feed::FeedPublisher>,
}

impl AppModule {
    const DEFAULT_CACHE_TTL_SEC: u64 = 60 * 60; // 1 hour
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config_module: Arc<AppConfigModule>,
        repositories: Arc<RedisRdbOptionalRepositoryModule>,
        worker_app: Arc<dyn WorkerApp + 'static>,
        job_app: Arc<dyn JobApp + 'static>,
        job_result_app: Arc<dyn JobResultApp + 'static>,
        runner_app: Arc<dyn RunnerApp + 'static>,
        function_set_app: Arc<FunctionSetAppImpl>, // not dyn (1 impl, trait)
        function_app: Arc<FunctionAppImpl>,
        descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
        workflow_loader: Arc<infra::workflow::WorkflowLoader>,
        feed_sender_store: Option<Arc<infra::infra::feed::chan::ChanFeedSenderStore>>,
        feed_publisher: Arc<dyn infra::infra::feed::FeedPublisher>,
    ) -> Self {
        Self {
            config_module,
            repositories,
            worker_app,
            job_app,
            job_result_app,
            runner_app,
            function_set_app,
            function_app,
            descriptor_cache,
            workflow_loader,
            feed_sender_store,
            feed_publisher,
        }
    }
    pub async fn new_by_env(config_module: Arc<AppConfigModule>) -> Result<Self> {
        // TODO from env
        //TODO recover redis records from rdb if option is enabled
        // TODO: modularize memory cache in infra layer if infra also needs to use memory cache
        let mc_config = envy::prefixed("MEMORY_CACHE_")
            .from_env::<memory_utils::cache::stretto::MemoryCacheConfig>()
            .unwrap_or_default();
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: mc_config.num_counters,
            ttl: Some(Duration::from_secs(
                std::env::var("MEMORY_CACHE_TTL_SEC")
                    .ok()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(Self::DEFAULT_CACHE_TTL_SEC),
            )),
        };
        let descriptor_moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: mc_config.num_counters,
            ttl: None, // no ttl for descriptor cache
        };
        let plugin_dir = plugins_runner_dir_from_env();
        let plugin_install_dir =
            PluginInstallConfig::dir_from_env().map(|dir| InstallDir::resolve(&dir));
        let job_status_config = Arc::new(JobStatusConfig::from_env());
        let job_queue_config = config_module.job_queue_config.clone();
        let id_generator = Arc::new(IdGeneratorWrapper::new());
        let descriptor_cache = Arc::new(MokaCacheImpl::new(&descriptor_moka_config));
        match config_module.storage_type() {
            StorageType::Standalone => {
                let repositories = Arc::new(
                    RdbChanRepositoryModule::new_by_env(
                        job_queue_config.clone(),
                        job_status_config,
                        config_module.runner_factory.clone(),
                        id_generator.clone(),
                    )
                    .await,
                );
                let runner_app = Arc::new(
                    RdbRunnerAppImpl::new(
                        plugin_dir.clone(),
                        config_module.storage_config.clone(),
                        &moka_config,
                        repositories.clone(),
                        descriptor_cache.clone(),
                    )
                    .with_plugin_install_dir(plugin_install_dir),
                );
                let worker_app = Arc::new(RdbWorkerAppImpl::new(
                    config_module.storage_config.clone(),
                    id_generator.clone(),
                    &moka_config,
                    repositories.clone(),
                    descriptor_cache.clone(),
                    runner_app.clone(),
                ));
                let job_result_app = Arc::new(RdbJobResultAppImpl::new(
                    config_module.storage_config.clone(),
                    id_generator.clone(),
                    repositories.clone(),
                    worker_app.clone(),
                ));
                let job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository> =
                    Arc::new(repositories.chan_job_queue_repository.clone());

                let feed_sender_store =
                    Arc::new(infra::infra::feed::chan::ChanFeedSenderStore::new(
                        config_module.job_queue_config.feed_retention(),
                    ));
                let job_app = Arc::new(RdbChanJobAppImpl::new(
                    config_module.clone(),
                    id_generator.clone(),
                    repositories.clone(),
                    worker_app.clone(),
                    job_queue_cancellation_repository,
                    repositories
                        .rdb_job_processing_status_index_repository
                        .clone(),
                ));
                let workflow_loader = Arc::new(create_workflow_loader()?);
                let function_app = Arc::new(FunctionAppImpl::new(
                    runner_app.clone(),
                    worker_app.clone(),
                    job_app.clone(),
                    job_result_app.clone(),
                    id_generator.clone(),
                    descriptor_cache.clone(),
                    config_module.runner_factory.clone(),
                    &mc_config,
                    (*config_module.job_queue_config).clone(),
                    (*config_module.worker_config).clone(),
                    workflow_loader.clone(),
                ));
                let function_set_app = Arc::new(FunctionSetAppImpl::new(
                    repositories.function_set_repository.clone(),
                    &MokaCacheConfig {
                        num_counters: mc_config.num_counters,
                        ttl: Some(Duration::from_secs(60)),
                    },
                    function_app.clone(),
                ));
                let feed_publisher_for_module: Arc<dyn infra::infra::feed::FeedPublisher> =
                    feed_sender_store.clone();
                Ok(AppModule {
                    config_module,
                    repositories: Arc::new(RedisRdbOptionalRepositoryModule::from(repositories)),
                    worker_app,
                    job_app,
                    job_result_app,
                    runner_app,
                    function_set_app,
                    function_app,
                    descriptor_cache,
                    workflow_loader,
                    feed_sender_store: Some(feed_sender_store),
                    feed_publisher: feed_publisher_for_module,
                })
            }
            // TODO not used now (remove or implement later)
            // StorageType::RedisOnly => {
            //     let repositories = Arc::new(
            //         RedisRepositoryModule::new_by_env(
            //             None,
            //             id_generator.clone(),
            //             config_module.runner_factory.clone(),
            //         )
            //         .await,
            //     );
            //     let runner_app = Arc::new(RedisRunnerAppImpl::new(
            //         config_module.storage_config.clone(),
            //         id_generator.clone(),
            //         &mc_config,
            //         repositories.clone(),
            //         descriptor_cache.clone(),
            //     ));
            //     let worker_app = Arc::new(RedisWorkerAppImpl::new(
            //         config_module.storage_config.clone(),
            //         id_generator.clone(),
            //         memory_utils::cache::stretto::MemoryCacheImpl::new(
            //             &mc_config,
            //             Some(Duration::from_secs(60 * 60)),
            //         ),
            //         repositories.clone(),
            //         descriptor_cache.clone(),
            //         runner_app.clone(),
            //     ));
            //     let job_result_app = Arc::new(RedisJobResultAppImpl::new(
            //         config_module.storage_config.clone(),
            //         repositories.clone(),
            //         worker_app.clone(),
            //     ));
            //     let job_app = Arc::new(RedisJobAppImpl::new(
            //         job_queue_config.clone(),
            //         id_generator,
            //         repositories.clone(),
            //         worker_app.clone(),
            //         job_result_app.clone(),
            //     ));
            //     Ok(AppModule {
            //         config_module,
            //         repositories: Arc::new(RedisRdbOptionalRepositoryModule::from(repositories)),
            //         worker_app,
            //         job_app,
            //         job_result_app,
            //         runner_app,
            //     })
            // }
            StorageType::Scalable => {
                let repositories = Arc::new(
                    HybridRepositoryModule::new_by_env(
                        job_queue_config,
                        id_generator.clone(),
                        config_module.runner_factory.clone(),
                    )
                    .await,
                );
                // TODO imprement and use hybrid runner app
                let runner_app = Arc::new(
                    HybridRunnerAppImpl::new(
                        plugin_dir,
                        config_module.storage_config.clone(),
                        &moka_config,
                        repositories.clone(),
                        descriptor_cache.clone(),
                        id_generator.clone(),
                    )
                    .with_plugin_install_dir(plugin_install_dir),
                );
                let worker_app = Arc::new(HybridWorkerAppImpl::new(
                    config_module.storage_config.clone(),
                    id_generator.clone(),
                    &moka_config,
                    repositories.clone(),
                    descriptor_cache.clone(),
                    runner_app.clone(),
                ));
                let job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository> =
                    Arc::new(repositories.redis_job_queue_repository().clone());

                // JobProcessingStatus RDB indexing (controlled by JOB_STATUS_RDB_INDEXING env var)
                let job_status_index_repository = repositories
                    .rdb_chan_module
                    .rdb_job_processing_status_index_repository
                    .clone();

                let feed_publisher: Arc<dyn infra::infra::feed::FeedPublisher> =
                    Arc::new(infra::infra::feed::redis::RedisFeedPublisher::new(
                        repositories.redis_module.redis_client.clone(),
                        config_module.job_queue_config.feed_retention(),
                    ));
                let job_app = Arc::new(HybridJobAppImpl::new(
                    config_module.clone(),
                    id_generator.clone(),
                    repositories.clone(),
                    worker_app.clone(),
                    memory_utils::cache::moka::MokaCacheImpl::new(&MokaCacheConfig {
                        num_counters: 10000,
                        ttl: Some(Duration::from_secs(60)),
                    }),
                    job_queue_cancellation_repository,
                    job_status_index_repository,
                ));
                let job_result_app = Arc::new(HybridJobResultAppImpl::new(
                    config_module.storage_config.clone(),
                    id_generator.clone(),
                    repositories.clone(),
                    worker_app.clone(),
                ));
                let workflow_loader = Arc::new(create_workflow_loader()?);
                let function_app = Arc::new(FunctionAppImpl::new(
                    runner_app.clone(),
                    worker_app.clone(),
                    job_app.clone(),
                    job_result_app.clone(),
                    id_generator.clone(),
                    descriptor_cache.clone(),
                    config_module.runner_factory.clone(),
                    &mc_config,
                    (*config_module.job_queue_config).clone(),
                    (*config_module.worker_config).clone(),
                    workflow_loader.clone(),
                ));
                let function_set_app = Arc::new(FunctionSetAppImpl::new(
                    repositories.rdb_chan_module.function_set_repository.clone(),
                    &MokaCacheConfig {
                        num_counters: mc_config.num_counters,
                        ttl: Some(Duration::from_secs(60)),
                    },
                    function_app.clone(),
                ));
                Ok(AppModule {
                    config_module,
                    repositories: Arc::new(RedisRdbOptionalRepositoryModule::from(repositories)),
                    worker_app,
                    job_app,
                    job_result_app,
                    runner_app,
                    function_set_app,
                    function_app,
                    descriptor_cache,
                    workflow_loader,
                    feed_sender_store: None,
                    feed_publisher: feed_publisher.clone(),
                })
            }
        }
    }
    async fn reload_jobs_from_rdb_with_config(&self) -> Result<()> {
        if self
            .config_module
            .storage_config
            .should_restore_at_startup()
        {
            // reload jobs from rdb to redis (for recovery)
            self.job_app.restore_jobs_from_rdb(false, None).await?;
        }
        Ok(())
    }
    // call on start all-in-one binary main
    pub async fn on_start_all_in_one(&self) -> Result<()> {
        self.load_runner().await?;
        self.reload_jobs_from_rdb_with_config().await?;
        self.warn_temp_named_persistent_workers().await;
        Ok(())
    }
    // call on start worker binary main
    pub async fn on_start_worker(&self) -> Result<()> {
        self.load_runner().await?;
        self.reload_jobs_from_rdb_with_config().await?;
        Ok(())
    }
    // call on start grpc-front binary main
    pub async fn on_start_front(&self) -> Result<()> {
        self.load_runner().await?;
        self.warn_temp_named_persistent_workers().await;
        Ok(())
    }
    /// Persistent workers created before the temp worker name prefix was
    /// reserved can no longer be updated under their name. Reported once at
    /// startup; startup goes on.
    async fn warn_temp_named_persistent_workers(&self) {
        let workers = match self
            .worker_app
            .find_list(
                vec![],
                None,
                None,
                None,
                // A prefix match in the RDB; the names are checked again below.
                Some(crate::app::worker::TEMP_WORKER_NAME_PREFIX.to_string()),
                None,
                vec![],
                None,
                None,
            )
            .await
        {
            Ok(workers) => workers,
            Err(e) => {
                tracing::warn!("failed to check worker names: {:?}", e);
                return;
            }
        };
        for (id, name) in crate::app::worker::temp_named_workers(&workers) {
            tracing::warn!(
                "worker {name} (id={id}) uses the name prefix {:?} reserved for temporary workers \
                 and cannot be updated. Create a worker under another name and move its jobs \
                 to it before deleting this one: deleting it drops its waiting jobs, periodic \
                 ones included.",
                crate::app::worker::TEMP_WORKER_NAME_PREFIX
            );
        }
    }
    async fn load_runner(&self) -> Result<()> {
        self.runner_app.load_runner().await?;
        Ok(())
    }

    pub fn job_queue_cancellation_repository(&self) -> Arc<dyn JobQueueCancellationRepository> {
        self.repositories.job_queue_cancellation_repository()
    }

    pub fn job_processing_status_repository(&self) -> Arc<dyn JobProcessingStatusRepository> {
        self.repositories.job_processing_status_repository()
    }
}

impl UseJobQueueCancellationRepository for AppModule {
    fn job_queue_cancellation_repository(&self) -> Arc<dyn JobQueueCancellationRepository> {
        self.job_queue_cancellation_repository()
    }
}

impl UseJobProcessingStatusRepository for AppModule {
    fn job_processing_status_repository(&self) -> Arc<dyn JobProcessingStatusRepository> {
        self.job_processing_status_repository()
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub mod test {
    use super::*;
    use crate::{
        app::{
            StorageConfig,
            function::function_set::FunctionSetAppImpl,
            runner::{RunnerApp, RunnerDataWithDescriptor, hybrid::HybridRunnerAppImpl},
            worker::hybrid::HybridWorkerAppImpl,
        },
        module::{AppConfigModule, AppModule},
    };
    use anyhow::Result;
    use infra::infra::{IdGeneratorWrapper, module::RedisRdbOptionalRepositoryModule};
    use jobworkerp_runner::runner::{
        factory::RunnerSpecFactory, mcp::proxy::McpServerFactory, plugins::Plugins,
    };
    use memory_utils::cache::moka::MokaCacheConfig;
    use proto::jobworkerp::data::StorageType;
    use std::sync::Arc;
    use tokio::time::Duration;
    pub const TEST_PLUGIN_DIR: &str = infra::infra::module::test::TEST_PLUGIN_DIR;

    /// Collects what a [`capture_logs`] subscriber writes.
    #[derive(Clone, Default)]
    pub struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

    impl LogBuffer {
        pub fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for LogBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A subscriber writing events up to `level` into the returned buffer, for
    /// tests asserting on logs (install it with `tracing::subscriber::set_default`).
    pub fn capture_logs(level: tracing::Level) -> (LogBuffer, impl tracing::Subscriber) {
        let logs = LogBuffer::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        (logs, subscriber)
    }

    /// Create hybrid test app (Scalable mode) with optional RDB indexing
    ///
    /// # Arguments
    /// * `enable_rdb_indexing` - If true, enables JobProcessingStatus RDB indexing
    pub async fn create_hybrid_test_app_with_indexing(
        enable_rdb_indexing: bool,
    ) -> Result<AppModule> {
        build_hybrid_test_app(enable_rdb_indexing, None).await
    }

    /// Create a hybrid app whose normal Redis pool connects through `proxy_url`, with a
    /// worker channel shared by enqueue and dispatch. The blocking pool and pub/sub
    /// client stay on TEST_REDIS_URL; a test worker's leftover BLPOP connections are
    /// named by `proxied_blocking_client_name(client_name_prefix)`.
    pub async fn create_hybrid_test_app_with_redis_proxy_and_channel(
        client_name_prefix: &str,
        proxy_url: &str,
        worker_channel: &str,
    ) -> Result<AppModule> {
        build_hybrid_test_app(
            false,
            Some(RedisProxyFixture {
                client_name_prefix,
                proxy_url,
                worker_channel,
            }),
        )
        .await
    }

    /// Routes the normal Redis pool through a proxy, with isolated named pools and a
    /// dedicated worker channel so the proxied queue sees only this fixture's jobs.
    struct RedisProxyFixture<'a> {
        client_name_prefix: &'a str,
        proxy_url: &'a str,
        worker_channel: &'a str,
    }

    async fn build_hybrid_test_app(
        enable_rdb_indexing: bool,
        proxy: Option<RedisProxyFixture<'_>>,
    ) -> Result<AppModule> {
        use infra::infra::module::HybridRepositoryModule;
        use infra::infra::module::rdb::test::setup_test_rdb_module;
        use infra::infra::module::redis::test::{
            setup_test_redis_module, setup_test_redis_module_through_proxy,
        };
        let storage_config = Arc::new(StorageConfig {
            r#type: StorageType::Scalable,
            restore_at_startup: Some(false),
        });
        let id_generator = Arc::new(IdGeneratorWrapper::new());
        let plugins = Arc::new(Plugins::new());
        let runner_factory = Arc::new(RunnerSpecFactory::new(
            plugins,
            Arc::new(McpServerFactory::default()),
        ));

        // Create Redis and RDB modules separately using test setup functions
        // to avoid SQLite database lock issues caused by multiple connection pools
        let redis_module = match &proxy {
            Some(proxy) => {
                setup_test_redis_module_through_proxy(proxy.client_name_prefix, proxy.proxy_url)
                    .await
            }
            None => setup_test_redis_module().await,
        };
        let rdb_module = setup_test_rdb_module(enable_rdb_indexing).await;

        let repositories = HybridRepositoryModule {
            redis_module,
            rdb_chan_module: rdb_module,
        };

        let repositories = Arc::new(repositories);
        let mc_config = memory_utils::cache::stretto::MemoryCacheConfig {
            num_counters: 10,
            max_cost: 1000000,
            use_metrics: false,
        };
        let moka_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10,
            ttl: Some(Duration::from_secs(AppModule::DEFAULT_CACHE_TTL_SEC)),
        };
        // Build AppConfigModule with the same StorageType::Scalable used for
        // repository construction, and a small concurrency to avoid exhausting
        // the shared redis blocking pool in tests.
        let worker_config = Arc::new(hybrid_test_worker_config(
            proxy.as_ref().map(|proxy| proxy.worker_channel),
        ));
        let app_config = Arc::new(AppConfigModule {
            storage_config: storage_config.clone(),
            worker_config,
            job_queue_config: Arc::new(
                infra::infra::load_job_queue_config_from_env().unwrap_or_default(),
            ),
            runner_factory: runner_factory.clone(),
        });
        let descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>> =
            Arc::new(MokaCacheImpl::new(&moka_config));

        let runner_app = Arc::new(HybridRunnerAppImpl::new(
            TEST_PLUGIN_DIR.to_string(),
            storage_config.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache.clone(),
            id_generator.clone(),
        ));
        runner_app.load_runner().await?;

        let worker_app = Arc::new(HybridWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache.clone(),
            runner_app.clone(),
        ));
        let job_memory_cache = memory_utils::cache::moka::MokaCacheImpl::new(&MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_secs(5)),
        });

        let job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository> =
            Arc::new(repositories.redis_job_queue_repository().clone());

        // JobProcessingStatus RDB indexing (controlled by JOB_STATUS_RDB_INDEXING env var)
        let job_status_index_repository = repositories
            .rdb_chan_module
            .rdb_job_processing_status_index_repository
            .clone();

        let job_app = Arc::new(HybridJobAppImpl::new(
            app_config.clone(),
            id_generator.clone(),
            repositories.clone(),
            worker_app.clone(),
            job_memory_cache,
            job_queue_cancellation_repository,
            job_status_index_repository,
        ));

        let job_result_app = Arc::new(HybridJobResultAppImpl::new(
            storage_config,
            id_generator.clone(),
            repositories.clone(),
            worker_app.clone(),
        ));
        let workflow_loader = Arc::new(create_workflow_loader()?);
        let function_app = Arc::new(FunctionAppImpl::new(
            runner_app.clone(),
            worker_app.clone(),
            job_app.clone(),
            job_result_app.clone(),
            id_generator.clone(),
            descriptor_cache.clone(),
            runner_factory.clone(),
            &mc_config,
            (*app_config.job_queue_config).clone(),
            (*app_config.worker_config).clone(),
            workflow_loader.clone(),
        ));
        let function_set_app = Arc::new(FunctionSetAppImpl::new(
            repositories.rdb_chan_module.function_set_repository.clone(),
            &MokaCacheConfig {
                num_counters: mc_config.num_counters,
                ttl: Some(Duration::from_secs(60)),
            },
            function_app.clone(),
        ));

        let feed_publisher: Arc<dyn infra::infra::feed::FeedPublisher> =
            Arc::new(infra::infra::feed::redis::RedisFeedPublisher::new(
                repositories.redis_module.redis_client.clone(),
                app_config.job_queue_config.feed_retention(),
            ));
        Ok(AppModule::new(
            app_config,
            Arc::new(RedisRdbOptionalRepositoryModule::from(repositories)),
            worker_app,
            job_app,
            job_result_app,
            runner_app,
            function_set_app,
            function_app,
            descriptor_cache,
            workflow_loader,
            None, // Scalable mode: no shared ChanFeedSenderStore
            feed_publisher,
        ))
    }

    fn hybrid_test_worker_config(worker_channel: Option<&str>) -> WorkerConfig {
        WorkerConfig {
            default_concurrency: 2,
            default_channel_disabled: worker_channel.is_some(),
            channels: worker_channel.into_iter().map(str::to_owned).collect(),
            channel_concurrencies: worker_channel.map(|_| 2).into_iter().collect(),
        }
    }

    /// Create standalone test app (RdbChan mode) with optional RDB indexing
    ///
    /// # Arguments
    /// * `use_mock_id` - If true, uses mock ID generator
    /// * `enable_rdb_indexing` - If true, enables JobProcessingStatus RDB indexing
    pub async fn create_rdb_chan_test_app(
        use_mock_id: bool,
        enable_rdb_indexing: bool,
    ) -> Result<AppModule> {
        use infra::infra::module::rdb::test::setup_test_rdb_module;
        build_rdb_chan_test_app(
            setup_test_rdb_module(enable_rdb_indexing).await,
            use_mock_id,
            false,
            None,
        )
        .await
    }

    /// A standalone test app built as the production one is where plugin
    /// install depends on it: the worker side uses the repository's runner
    /// factory (so a runner installed or registered through the app, such as
    /// a plugin or an MCP server, runs on the worker),
    /// the caches keep entries as long as in production (so a test of
    /// clearing them does not pass by expiry), and the runner app knows the
    /// install directory.
    pub async fn create_plugin_install_test_app(
        plugin_install_dir: Option<InstallDir>,
    ) -> Result<AppModule> {
        use infra::infra::module::rdb::test::setup_test_rdb_module;
        build_rdb_chan_test_app(
            setup_test_rdb_module(false).await,
            false,
            true,
            plugin_install_dir,
        )
        .await
    }

    /// [`create_plugin_install_test_app`] on the rows left by an earlier
    /// app, as a restarted process finds them.
    pub async fn rebuild_plugin_install_test_app(
        plugin_install_dir: Option<InstallDir>,
    ) -> Result<AppModule> {
        use infra::infra::module::rdb::test::test_rdb_module_keeping_rows;
        build_rdb_chan_test_app(
            test_rdb_module_keeping_rows(false).await,
            false,
            true,
            plugin_install_dir,
        )
        .await
    }

    async fn build_rdb_chan_test_app(
        rdb_module: RdbChanRepositoryModule,
        use_mock_id: bool,
        as_in_production: bool,
        plugin_install_dir: Option<InstallDir>,
    ) -> Result<AppModule> {
        use crate::app::job::rdb_chan::RdbChanJobAppImpl;
        use crate::app::job_result::rdb::RdbJobResultAppImpl;
        use crate::app::runner::rdb::RdbRunnerAppImpl;
        use crate::app::worker::rdb::RdbWorkerAppImpl;
        use infra::infra::job::queue::JobQueueCancellationRepository;

        let repositories = Arc::new(rdb_module);

        let id_generator = if use_mock_id {
            Arc::new(IdGeneratorWrapper::new_mock())
        } else {
            Arc::new(IdGeneratorWrapper::new())
        };

        let moka_config = MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(if as_in_production {
                Duration::from_secs(AppModule::DEFAULT_CACHE_TTL_SEC)
            } else {
                Duration::from_millis(100)
            }),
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

        // In production the descriptor cache has no TTL.
        let descriptor_cache = Arc::new(memory_utils::cache::moka::MokaCacheImpl::new(
            &MokaCacheConfig {
                num_counters: moka_config.num_counters,
                ttl: if as_in_production {
                    None
                } else {
                    moka_config.ttl
                },
            },
        ));

        let runner_app = Arc::new(
            RdbRunnerAppImpl::new(
                TEST_PLUGIN_DIR.to_string(),
                storage_config.clone(),
                &moka_config,
                repositories.clone(),
                descriptor_cache.clone(),
            )
            .with_plugin_install_dir(plugin_install_dir),
        );

        let worker_app = Arc::new(RdbWorkerAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            &moka_config,
            repositories.clone(),
            descriptor_cache.clone(),
            runner_app.clone(),
        ));

        let job_queue_cancellation_repository: Arc<dyn JobQueueCancellationRepository> =
            Arc::new(repositories.chan_job_queue_repository.clone());

        let job_status_index_repository = repositories
            .rdb_job_processing_status_index_repository
            .clone();

        let runner_factory = if as_in_production {
            repositories.runner_repository.runner_factory.clone()
        } else {
            Arc::new(RunnerSpecFactory::new(
                Arc::new(Plugins::new()),
                Arc::new(McpServerFactory::default()),
            ))
        };
        let config_module = Arc::new(AppConfigModule {
            storage_config: storage_config.clone(),
            worker_config,
            job_queue_config: job_queue_config.clone(),
            runner_factory,
        });

        let feed_sender_store = Arc::new(infra::infra::feed::chan::ChanFeedSenderStore::new(
            job_queue_config.feed_retention(),
        ));
        let job_app = Arc::new(RdbChanJobAppImpl::new(
            config_module.clone(),
            id_generator.clone(),
            repositories.clone(),
            worker_app.clone(),
            job_queue_cancellation_repository,
            job_status_index_repository,
        ));

        let job_result_app = Arc::new(RdbJobResultAppImpl::new(
            storage_config.clone(),
            id_generator.clone(),
            repositories.clone(),
            worker_app.clone(),
        ));

        let workflow_loader = Arc::new(create_workflow_loader()?);

        let mc_config = memory_utils::cache::stretto::MemoryCacheConfig {
            num_counters: 10,
            max_cost: 1000000,
            use_metrics: false,
        };

        let moka_function_config = memory_utils::cache::moka::MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_secs(AppModule::DEFAULT_CACHE_TTL_SEC)),
        };

        let function_app = Arc::new(FunctionAppImpl::new(
            runner_app.clone(),
            worker_app.clone(),
            job_app.clone(),
            job_result_app.clone(),
            id_generator.clone(),
            descriptor_cache.clone(),
            config_module.runner_factory.clone(),
            &mc_config,
            (*job_queue_config).clone(),
            (*config_module.worker_config).clone(),
            workflow_loader.clone(),
        ));

        let function_set_app = Arc::new(FunctionSetAppImpl::new(
            repositories.function_set_repository.clone(),
            &moka_function_config,
            function_app.clone(),
        ));

        let repositories_module = Arc::new(RedisRdbOptionalRepositoryModule {
            redis_module: None,
            rdb_module: Some(repositories),
        });

        let feed_publisher_for_module: Arc<dyn infra::infra::feed::FeedPublisher> =
            feed_sender_store.clone();
        Ok(AppModule::new(
            config_module,
            repositories_module,
            worker_app,
            job_app,
            job_result_app,
            runner_app,
            function_set_app,
            function_app,
            descriptor_cache,
            workflow_loader,
            Some(feed_sender_store),
            feed_publisher_for_module,
        ))
    }

    /// Create hybrid test app (default: RDB indexing disabled)
    pub async fn create_hybrid_test_app() -> Result<AppModule> {
        create_hybrid_test_app_with_indexing(false).await
    }

    #[cfg(test)]
    mod worker_config_tests {
        use super::hybrid_test_worker_config;

        #[test]
        fn custom_channel_disables_default_dispatch_but_default_fixture_keeps_it_enabled() {
            let default_config = hybrid_test_worker_config(None);
            assert!(!default_config.is_default_channel_disabled());

            let channel_config = hybrid_test_worker_config(Some("response-loss-test"));
            assert!(channel_config.is_default_channel_disabled());
            let active_channels: Vec<_> = channel_config
                .channel_concurrency_pair()
                .into_iter()
                .map(|(channel, _)| channel)
                .collect();
            assert_eq!(active_channels, ["response-loss-test"]);
        }
    }
}
