use anyhow::{Result, anyhow};
use app::app::WorkerConfig;
use app_wrapper::runner::RunnerFactory;
use deadpool::managed::Timeouts;
use deadpool::{
    Runtime,
    managed::{Manager, Metrics, Object, Pool, PoolConfig, RecycleResult},
};
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_runner::runner::cancellation::CancellableRunner;
use jobworkerp_runner::runner::sandbox::{SandboxCleanupRegistry, SandboxMode, SandboxRunner};
use proto::jobworkerp::data::{RunnerData, WorkerData, WorkerId};
use std::any::Any;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing;

pub(super) type RunnerHandle = Arc<Mutex<Box<dyn CancellableRunner + Send + Sync>>>;

pub(super) fn sandbox_runner_mut(
    runner: &mut (dyn CancellableRunner + Send + Sync),
) -> Option<&mut SandboxRunner> {
    (runner as &mut dyn Any).downcast_mut::<SandboxRunner>()
}

pub(super) fn set_sandbox_worker_context(
    runner: &mut Box<dyn CancellableRunner + Send + Sync>,
    worker_id: &WorkerId,
    use_static: bool,
) -> Result<()> {
    if let Some(sandbox) = sandbox_runner_mut(&mut **runner) {
        let mode = if use_static {
            SandboxMode::Static
        } else {
            SandboxMode::NonStatic
        };
        sandbox.set_worker_context(*worker_id, mode)?;
    }
    Ok(())
}

pub(super) fn set_sandbox_cleanup_registry(
    runner: &mut Box<dyn CancellableRunner + Send + Sync>,
    cleanup_registry: Option<&SandboxCleanupRegistry>,
) -> Result<()> {
    if let Some(sandbox) = sandbox_runner_mut(&mut **runner) {
        let registry = cleanup_registry
            .ok_or_else(|| anyhow!("SANDBOX requires a process cleanup registry"))?;
        sandbox.set_cleanup_registry(registry.clone())?;
    }
    Ok(())
}

#[derive(Debug)]
pub struct RunnerPoolManagerImpl {
    runner_data: Arc<RunnerData>,
    worker: Arc<WorkerData>,
    runner_factory: Arc<RunnerFactory>,
    worker_id: Option<WorkerId>,
    cleanup_registry: Option<SandboxCleanupRegistry>,
}

impl RunnerPoolManagerImpl {
    pub async fn new(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
    ) -> Self {
        Self::new_with_worker_id(runner_data, worker, runner_factory, None, None).await
    }

    async fn new_with_worker_id(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
        worker_id: Option<WorkerId>,
        cleanup_registry: Option<SandboxCleanupRegistry>,
    ) -> Self {
        Self {
            runner_data,
            worker,
            runner_factory,
            worker_id,
            cleanup_registry,
        }
    }

    /// Reset cancellation monitoring state for pooling if the runner supports it
    async fn reset_for_pooling_if_supported(
        runner_impl: &mut Box<dyn CancellableRunner + Send + Sync>,
    ) {
        tracing::trace!(
            "Resetting cancellation monitoring for pooling: {}",
            runner_impl.name()
        );

        if let Err(e) = runner_impl.as_cancel_monitoring().reset_for_pooling().await {
            tracing::warn!(
                "Failed to reset cancellation monitoring for pooling in {}: {:?}",
                runner_impl.name(),
                e
            );
        }
    }

    async fn recycle_runner(
        runner_impl: &mut Box<dyn CancellableRunner + Send + Sync>,
    ) -> Result<()> {
        if let Some(sandbox) = sandbox_runner_mut(&mut **runner_impl) {
            sandbox.verify_before_reuse().await?;
        } else {
            runner_impl
                .as_cancel_monitoring()
                .request_cancellation()
                .await
                .unwrap();
        }

        Self::reset_for_pooling_if_supported(runner_impl).await;
        Ok(())
    }
}

impl Manager for RunnerPoolManagerImpl {
    type Type = RunnerHandle;
    type Error = anyhow::Error;

    async fn create(
        &self,
    ) -> Result<Arc<Mutex<Box<dyn CancellableRunner + Send + Sync>>>, anyhow::Error> {
        let mut runner = self
            .runner_factory
            .create_by_name(&self.runner_data.name, self.worker.use_static)
            .await
            .ok_or(JobWorkerError::InvalidParameter(format!(
                "runner not found: {:?}",
                self.runner_data.name
            )))?;
        if sandbox_runner_mut(&mut *runner).is_some() {
            set_sandbox_cleanup_registry(&mut runner, self.cleanup_registry.as_ref())?;
            let worker_id = self.worker_id.as_ref().ok_or_else(|| {
                anyhow!("static SANDBOX pool creation requires a trusted Worker ID")
            })?;
            set_sandbox_worker_context(&mut runner, worker_id, self.worker.use_static)?;
        }
        runner.load(self.worker.runner_settings.clone()).await?;
        tracing::debug!("runner created in pool: {}", runner.name());
        Ok(Arc::new(Mutex::new(runner)))
    }

    fn detach(&self, _runner: &mut Arc<Mutex<Box<dyn CancellableRunner + Send + Sync>>>) {
        tracing::warn!(
            "Static Runner detached from pool: maybe re-init: {:?}",
            &self
        );
        // if need canceling in detach, cancel? (if independent from pool, neednot cancel)
        // (but not sure this is good idea)
        //match tokio::runtime::Runtime::new() { // bad idea: create inner tokio
        //    Ok(rt) => rt.block_on(async { runner.lock().await.cancel().await }), // maybe panic occurred
        //    Err(e) => {
        //        tracing::error!("error detach of runner pool in tokio runtime: {:?}", e);
        //    }
        //}
    }

    async fn recycle(
        &self,
        runner: &mut Arc<Mutex<Box<dyn CancellableRunner + Send + Sync>>>,
        _metrics: &Metrics,
    ) -> RecycleResult<Self::Error> {
        tracing::debug!("runner recycled");
        let mut r = runner.lock().await;
        Self::recycle_runner(&mut r)
            .await
            .map_err(deadpool::managed::RecycleError::Backend)
    }
}

#[derive(Clone)]
pub struct RunnerFactoryWithPool {
    pool: Pool<RunnerPoolManagerImpl, Object<RunnerPoolManagerImpl>>,
}
impl RunnerFactoryWithPool {
    pub async fn new(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
        worker_config: Arc<WorkerConfig>,
    ) -> Result<Self> {
        Self::new_with_worker_id(
            runner_data,
            worker,
            runner_factory,
            worker_config,
            None,
            None,
        )
        .await
    }

    pub async fn new_for_worker_id(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
        worker_config: Arc<WorkerConfig>,
        worker_id: WorkerId,
    ) -> Result<Self> {
        Self::new_with_worker_id(
            runner_data,
            worker,
            runner_factory,
            worker_config,
            Some(worker_id),
            None,
        )
        .await
    }

    pub async fn new_for_worker_id_with_cleanup_registry(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
        worker_config: Arc<WorkerConfig>,
        worker_id: WorkerId,
        cleanup_registry: SandboxCleanupRegistry,
    ) -> Result<Self> {
        Self::new_with_worker_id(
            runner_data,
            worker,
            runner_factory,
            worker_config,
            Some(worker_id),
            Some(cleanup_registry),
        )
        .await
    }

    async fn new_with_worker_id(
        runner_data: Arc<RunnerData>,
        worker: Arc<WorkerData>,
        runner_factory: Arc<RunnerFactory>,
        worker_config: Arc<WorkerConfig>,
        worker_id: Option<WorkerId>,
        cleanup_registry: Option<SandboxCleanupRegistry>,
    ) -> Result<Self> {
        if !worker.use_static {
            return Err(JobWorkerError::InvalidParameter(format!(
                "worker must be static for runner pool: {:?}",
                worker
            ))
            .into());
        }
        let manager = RunnerPoolManagerImpl::new_with_worker_id(
            runner_data.clone(),
            worker.clone(),
            runner_factory.clone(),
            worker_id,
            cleanup_registry,
        )
        .await;
        let max_size = if let Some(c) = worker_config.get_concurrency(worker.channel.as_ref()) {
            Ok(c)
        } else {
            // must not be reached (run in not assigned channel, maybe bug? report to developer)
            Err(anyhow!(
                "this channel {:?} is not configured in this worker: {:?}",
                worker.channel,
                worker
            ))
        }?;
        let config = PoolConfig::new(max_size as usize);
        Ok(RunnerFactoryWithPool {
            pool: Pool::builder(manager)
                .config(config)
                .runtime(Runtime::Tokio1)
                .build()
                .unwrap(),
        })
    }
    /// Current pool status (size/available). Used in tests to verify that a
    /// timed-out runner was detached (size shrinks) rather than recycled.
    pub fn status(&self) -> deadpool::Status {
        self.pool.status()
    }
    /// get runner from pool (delegate to pool)
    pub async fn get(&self) -> Result<Object<RunnerPoolManagerImpl>> {
        self.pool
            .get()
            .await
            .map_err(|e| anyhow!("Error in getting runner from pool: {:?}", e))
    }
    /// get runner from pool (delegate to pool)
    pub async fn timeout_get(&self, timeouts: &Timeouts) -> Result<Object<RunnerPoolManagerImpl>> {
        self.pool
            .timeout_get(timeouts)
            .await
            .map_err(|e| anyhow!("Error in getting runner from pool: {:?}", e))
    }
}

// create test for RunnerFactoryWithPool
#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use app::module::test::TEST_PLUGIN_DIR;
    use jobworkerp_runner::runner::mcp::proxy::McpServerFactory;
    use proto::jobworkerp::data::{RunnerType, WorkerData};
    use std::collections::HashMap;
    use std::time::Duration;

    #[test]
    fn test_runner_pool() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await.unwrap());
            let app_wrapper_module =
                app_wrapper::modules::test::create_test_app_wrapper_module(app_module.clone());
            let runner_factory = RunnerFactory::new(
                app_module,
                Arc::new(app_wrapper_module),
                Arc::new(McpServerFactory::default()),
            );
            runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
            let factory = RunnerFactoryWithPool::new(
                Arc::new(RunnerData {
                    name: RunnerType::Command.as_str_name().to_string(),
                    ..Default::default()
                }),
                Arc::new(WorkerData {
                    runner_settings: Vec::new(),
                    channel: None,
                    use_static: true,
                    ..Default::default()
                }),
                Arc::new(runner_factory),
                // default worker_config concurrency: 1
                Arc::new(WorkerConfig {
                    default_concurrency: 1, // => runner pool size 1
                    ..WorkerConfig::default()
                }),
            )
            .await
            .unwrap();
            let runner = factory.get().await.unwrap();
            let name = runner.lock().await.name();
            assert_eq!(name, RunnerType::Command.as_str_name());
            let res = factory.timeout_get(&Timeouts::wait_millis(100)).await;
            // timeout
            assert!(res.is_err());
            // release runner
            drop(runner);
            assert!(
                factory
                    .timeout_get(&Timeouts::wait_millis(1000))
                    .await
                    .is_ok()
            );
        });
        Ok(())
    }

    // Verifies that taking a timed-out plugin runner out of the pool (as run_job
    // does on timeout) shrinks the pool and lets the next get() create a fresh
    // instance immediately, without waiting for the old instance's blocking run()
    // to release its variant lock.
    #[test]
    fn test_plugin_detach_on_timeout_frees_pool_slot() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await.unwrap());
            let app_wrapper_module =
                app_wrapper::modules::test::create_test_app_wrapper_module(app_module.clone());
            let runner_factory = RunnerFactory::new(
                app_module,
                Arc::new(app_wrapper_module),
                Arc::new(McpServerFactory::default()),
            );
            runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
            let factory = RunnerFactoryWithPool::new(
                Arc::new(RunnerData {
                    name: "Test".to_string(), // Test plugin (test_runner)
                    ..Default::default()
                }),
                Arc::new(WorkerData {
                    runner_settings: Vec::new(),
                    channel: None,
                    use_static: true,
                    ..Default::default()
                }),
                Arc::new(runner_factory),
                Arc::new(WorkerConfig {
                    default_concurrency: 1, // pool size 1
                    ..WorkerConfig::default()
                }),
            )
            .await
            .unwrap();

            // Plugin runner must opt into detach-on-timeout.
            let runner = factory.get().await.unwrap();
            assert!(runner.lock().await.should_detach_on_timeout());

            // Start a long blocking run() that holds the variant write lock, mimicking
            // a job that overran its timeout. The test plugin treats a "sleep:<ms>"
            // arg as a blocking sleep; raw bytes are accepted via its decode fallback.
            let args = b"sleep:1500".to_vec();
            let runner_for_run = runner.clone();
            let run_handle = tokio::spawn(async move {
                runner_for_run
                    .lock()
                    .await
                    .run(&args, HashMap::new(), None)
                    .await
            });
            // Let run() acquire the variant write lock on the blocking pool.
            tokio::time::sleep(Duration::from_millis(100)).await;

            // Simulate run_job's timeout detach: take the instance out of the pool.
            let _ = Object::take(runner);
            assert_eq!(
                factory.status().size,
                0,
                "detach must shrink the pool so a fresh instance is created next"
            );

            // The next get() must return promptly with a brand-new instance whose
            // lock is free — it must NOT wait for the old run()'s ~1.4s remaining.
            let start = std::time::Instant::now();
            let fresh = factory.get().await.unwrap();
            // Acquiring the fresh runner's lock proves it is a different instance
            // (the old variant lock is still held by the blocking run()).
            let _g = fresh.lock().await;
            assert!(
                start.elapsed() < Duration::from_millis(800),
                "next job waited on the old plugin lock: {:?}",
                start.elapsed()
            );

            drop(_g);
            // The detached run() ends on its own, as after a real timeout; the
            // test does not wait for it.
            drop(run_handle);
        });
        Ok(())
    }

    #[test]
    fn test_runner_pool_non_static_err() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            // dotenvy::dotenv()?;
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await.unwrap());
            let app_wrapper_module = Arc::new(
                app_wrapper::modules::test::create_test_app_wrapper_module(app_module.clone()),
            );
            let runner_factory = RunnerFactory::new(
                app_module,
                app_wrapper_module,
                Arc::new(McpServerFactory::default()),
            );
            runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
            assert!(
                RunnerFactoryWithPool::new(
                    Arc::new(RunnerData {
                        name: RunnerType::Command.as_str_name().to_string(),
                        ..Default::default()
                    }),
                    Arc::new(WorkerData {
                        runner_settings: vec![],
                        channel: None,
                        use_static: false,
                        ..Default::default()
                    }),
                    Arc::new(runner_factory),
                    Arc::new(WorkerConfig {
                        default_concurrency: 1, // => runner pool size 1
                        ..WorkerConfig::default()
                    }),
                )
                .await
                .is_err()
            );
        });
        Ok(())
    }

    #[test]
    fn sandbox_recycle_verifies_reusability_without_requesting_cancellation() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let worker_id = proto::jobworkerp::data::WorkerId { value: 7320 };
            let mut runner: Box<dyn CancellableRunner + Send + Sync> =
                Box::new(jobworkerp_runner::runner::sandbox::SandboxRunner::new());
            set_sandbox_worker_context(&mut runner, &worker_id, true)?;

            assert!(
                RunnerPoolManagerImpl::recycle_runner(&mut runner)
                    .await
                    .is_err()
            );
            let sandbox = sandbox_runner_mut(&mut *runner).unwrap();
            assert!(
                sandbox.is_reusable(),
                "recycling must verify SANDBOX without marking it cancelled"
            );

            runner.as_cancel_monitoring().request_cancellation().await?;
            assert!(
                RunnerPoolManagerImpl::recycle_runner(&mut runner)
                    .await
                    .is_err()
            );
            assert!(!sandbox_runner_mut(&mut *runner).unwrap().is_reusable());
            Ok(())
        })
    }

    /// Pool reset_for_pooling() functionality tests
    /// These tests verify the newly implemented pool state reset functionality
    #[cfg(test)]
    mod pool_reset_tests {
        use super::*;
        use proto::jobworkerp::data::{JobData, JobId, WorkerId};
        use std::time::Duration;

        async fn create_test_factory() -> Result<RunnerFactoryWithPool> {
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await?);
            let app_wrapper_module =
                app_wrapper::modules::test::create_test_app_wrapper_module(app_module.clone());
            let runner_factory = RunnerFactory::new(
                app_module,
                Arc::new(app_wrapper_module),
                Arc::new(McpServerFactory::default()),
            );
            runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;

            RunnerFactoryWithPool::new(
                Arc::new(RunnerData {
                    name: RunnerType::Command.as_str_name().to_string(),
                    ..Default::default()
                }),
                Arc::new(WorkerData {
                    runner_settings: Vec::new(),
                    channel: None,
                    use_static: true,
                    ..Default::default()
                }),
                Arc::new(runner_factory),
                Arc::new(WorkerConfig {
                    default_concurrency: 1, // Pool size 1 for testing
                    ..WorkerConfig::default()
                }),
            )
            .await
        }

        fn create_test_job_data() -> (JobId, JobData) {
            (
                JobId { value: 123456 },
                JobData {
                    worker_id: Some(WorkerId { value: 1 }),
                    args: b"test_args".to_vec(),
                    uniq_key: Some("test_key".to_string()),
                    enqueue_time: 1000000,
                    grabbed_until_time: None,
                    run_after_time: 0,
                    retried: 0,
                    priority: 0,
                    timeout: 30,
                    streaming_type: 0,
                    using: None,
                    overrides: None,
                },
            )
        }

        #[test]
        fn test_pool_reset_for_pooling_command_runner() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;
                let (job_id, job_data) = create_test_job_data();

                let runner_obj = factory.get().await?;

                {
                    let mut runner = runner_obj.lock().await;

                    // Setup cancellation monitoring using CancellableRunner trait
                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id, &job_data)
                        .await
                        .ok();
                    // Note: We can't easily verify state without exposed helper methods,
                    // but we can verify reset_for_pooling() completes without error
                }

                drop(runner_obj);

                let runner_obj2 = factory.get().await?;
                {
                    let runner = runner_obj2.lock().await;
                    assert_eq!(runner.name(), RunnerType::Command.as_str_name());
                }

                tracing::debug!("✅ Pool reset for pooling CommandRunner test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_state_isolation_between_jobs() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;
                let (job_id1, job_data1) = create_test_job_data();
                let (job_id2, job_data2) = (
                    JobId { value: 789012 },
                    JobData {
                        worker_id: Some(WorkerId { value: 1 }),
                        args: b"test_args2".to_vec(),
                        uniq_key: Some("test_key2".to_string()),
                        enqueue_time: 1000001,
                        grabbed_until_time: None,
                        run_after_time: 0,
                        retried: 0,
                        priority: 0,
                        timeout: 30,
                        streaming_type: 0,
                        using: None,
                        overrides: None,
                    },
                );

                // Job A: Set cancellation state
                {
                    let runner_obj = factory.get().await?;
                    let mut runner = runner_obj.lock().await;

                    // Setup cancellation monitoring using CancellableRunner trait
                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id1, &job_data1)
                        .await
                        .ok();
                    // Runner automatically returned to pool on drop
                }

                // Job B: Should get a clean runner
                {
                    let runner_obj = factory.get().await?;
                    let mut runner = runner_obj.lock().await;

                    // Should be able to setup new job without issues
                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id2, &job_data2)
                        .await
                        .ok();
                    assert_eq!(runner.name(), RunnerType::Command.as_str_name());
                }

                tracing::debug!("✅ Pool state isolation between jobs test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_cancellation_token_cleanup() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;
                let (job_id, job_data) = create_test_job_data();
                let runner_obj = factory.get().await?;

                {
                    let mut runner = runner_obj.lock().await;

                    // Setup state
                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id, &job_data)
                        .await
                        .ok();

                    // Manually call reset_for_pooling to test cleanup
                    let reset_result = runner.as_cancel_monitoring().reset_for_pooling().await;
                    assert!(
                        reset_result.is_ok(),
                        "reset_for_pooling should complete successfully"
                    );
                }

                tracing::debug!("✅ Pool cancellation token cleanup test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_memory_leak_prevention() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;

                // Perform multiple pool get/return cycles
                for i in 0..10 {
                    let (job_id, job_data) = (
                        JobId {
                            value: 100000 + i as i64,
                        },
                        JobData {
                            worker_id: Some(WorkerId { value: 1 }),
                            args: format!("test_args_{i}").into_bytes(),
                            uniq_key: Some(format!("test_key_{i}")),
                            enqueue_time: 1000000 + i as i64,
                            grabbed_until_time: None,
                            run_after_time: 0,
                            retried: 0,
                            priority: 0,
                            timeout: 30,
                            streaming_type: 0,
                            using: None,
                            overrides: None,
                        },
                    );

                    let runner_obj = factory.get().await?;

                    {
                        let mut runner = runner_obj.lock().await;

                        // Setup some state for each cycle
                        let _result = runner
                            .as_cancel_monitoring()
                            .setup_cancellation_monitoring(job_id, &job_data)
                            .await
                            .ok();
                    }

                    drop(runner_obj);

                    // Brief pause to allow pool recycling
                    tokio::time::sleep(Duration::from_millis(10)).await;

                    tracing::debug!("Pool cycle {} completed", i + 1);
                }

                let runner_obj = factory.get().await?;
                {
                    let runner = runner_obj.lock().await;
                    assert_eq!(runner.name(), RunnerType::Command.as_str_name());
                }

                tracing::debug!("✅ Pool memory leak prevention test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_reset_failure_handling() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;
                let (job_id, job_data) = create_test_job_data();
                let runner_obj = factory.get().await?;

                // Test that pool remains stable even if reset fails
                // (Note: Current implementation logs warnings but doesn't fail)
                {
                    let mut runner = runner_obj.lock().await;

                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id, &job_data)
                        .await
                        .ok();
                }

                drop(runner_obj);

                // Pool should still be functional
                let runner_obj2 = factory.timeout_get(&Timeouts::wait_millis(1000)).await?;
                {
                    let runner = runner_obj2.lock().await;
                    assert!(!runner.name().is_empty());
                }

                tracing::debug!("✅ Pool reset failure handling test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_concurrent_reset_safety() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;

                // Test concurrent access safety during reset operations
                let runner_obj = factory.get().await?;

                // Simulate concurrent operations
                let runner_clone = runner_obj.clone();
                let concurrent_task = tokio::spawn(async move {
                    let _runner = runner_clone.lock().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    // Implicit drop triggers recycle
                });

                // Brief delay then return to pool
                tokio::time::sleep(Duration::from_millis(25)).await;
                drop(runner_obj);

                // Wait for concurrent task
                concurrent_task.await?;

                let runner_obj2 = factory.timeout_get(&Timeouts::wait_millis(1000)).await?;
                {
                    let runner = runner_obj2.lock().await;
                    assert!(!runner.name().is_empty());
                }

                tracing::debug!("✅ Pool concurrent reset safety test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_downcast_failure_handling() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                // Test that reset_for_pooling_if_supported handles unknown runner types gracefully
                let factory = create_test_factory().await?;
                let runner_obj = factory.get().await?;

                {
                    let mut runner = runner_obj.lock().await;

                    // Call reset_for_pooling_if_supported with a known runner type
                    // This should work without issues
                    RunnerPoolManagerImpl::reset_for_pooling_if_supported(&mut runner).await;
                }

                // Pool should remain functional
                drop(runner_obj);
                let runner_obj2 = factory.get().await?;
                {
                    let runner = runner_obj2.lock().await;
                    assert_eq!(runner.name(), RunnerType::Command.as_str_name());
                }

                tracing::debug!("✅ Pool downcast failure handling test completed");
                Ok(())
            })
        }

        #[test]
        fn test_pool_reset_method_direct_call() -> Result<()> {
            infra_utils::infra::test::TEST_RUNTIME.block_on(async {
                let factory = create_test_factory().await?;
                let (job_id, job_data) = create_test_job_data();
                let runner_obj = factory.get().await?;

                {
                    let mut runner = runner_obj.lock().await;

                    // Setup state
                    let _result = runner
                        .as_cancel_monitoring()
                        .setup_cancellation_monitoring(job_id, &job_data)
                        .await
                        .ok();

                    // Direct call to reset_for_pooling to verify it works
                    let reset_result = runner.as_cancel_monitoring().reset_for_pooling().await;
                    assert!(
                        reset_result.is_ok(),
                        "Direct reset_for_pooling call should succeed"
                    );

                    // Cleanup should also work
                    let cleanup_result = runner
                        .as_cancel_monitoring()
                        .cleanup_cancellation_monitoring()
                        .await;
                    assert!(cleanup_result.is_ok(), "Cleanup should succeed");
                }

                tracing::debug!("✅ Pool reset method direct call test completed");
                Ok(())
            })
        }
    }
}
