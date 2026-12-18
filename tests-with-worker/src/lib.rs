//! Common test helpers that require a running backend worker.
//!
//! This crate hosts tests that need a backend worker (JobDispatcher)
//! processing jobs from the queue. Tests are organized by the crate
//! whose internal functions they exercise.

use anyhow::Result;
use app::module::AppModule;
use app_wrapper::modules::test::create_test_app_wrapper_module;
use app_wrapper::runner::RunnerFactory;
use command_utils::util::shutdown;
use infra::infra::IdGeneratorWrapper;
use std::sync::Arc;
use worker_app::WorkerModules;
use worker_app::worker::dispatcher::JobDispatcher;

pub mod jobworkerp_server;
pub mod mock_llm_provider;
pub mod mock_mcp_server;
pub mod sse;

/// The id of the runner named `name`, which must be registered.
pub async fn runner_id_by_name(
    app: &AppModule,
    name: &str,
) -> Result<proto::jobworkerp::data::RunnerId> {
    use anyhow::Context;
    app.runner_app
        .find_runner_list(false, None, None)
        .await?
        .into_iter()
        .find(|runner| runner.data.as_ref().is_some_and(|d| d.name == name))
        .and_then(|runner| runner.id)
        .with_context(|| format!("{name} runner must be registered"))
}

/// The id of the COMMAND runner, registered in every test app.
pub async fn command_runner_id(app: &AppModule) -> Result<proto::jobworkerp::data::RunnerId> {
    runner_id_by_name(app, "COMMAND").await
}

/// Handle to a running test worker. Dropping it stops the worker's job
/// dispatchers; [`shutdown`] also cleans up after them so later tests in the
/// same process are not affected. Call [`shutdown`] unless the worker lives
/// until the end of the process.
///
/// [`shutdown`]: TestWorkerHandle::shutdown
pub struct TestWorkerHandle {
    lock: Option<shutdown::ShutdownLock>,
    _wait: shutdown::ShutdownWait,
    shutdown_send: tokio::sync::watch::Sender<bool>,
    uses_redis: bool,
}

impl Drop for TestWorkerHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_send.send(true);
    }
}

impl TestWorkerHandle {
    /// Signal shutdown, wait for background tasks (with timeout), and close the
    /// BLPOP waits the stopped dispatchers left behind.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_send.send(true);
        if let Some(lock) = self.lock.take() {
            lock.unlock();
        }
        // Bound the wait so a runner stuck in a job cannot hang the test.
        tokio::select! {
            _ = self._wait.wait() => {},
            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {
                tracing::debug!("test worker shutdown timeout - proceeding");
            },
        }
        // A stopped dispatcher's BLPOP keeps waiting on the server, on a
        // connection of the process-wide test pool, and would pop the next
        // test's jobs. Done after the wait so no dispatcher sends another one.
        if self.uses_redis
            && let Err(e) = infra_utils::infra::test::release_test_redis_blocking_clients().await
        {
            tracing::warn!("failed to release blocked test redis clients: {e:?}");
        }
    }
}

/// Start a backend worker that processes jobs from the queue.
///
/// Uses the same `app_module` for both the worker and the caller,
/// mirroring production `boot_all_in_one` where a single `AppModule`
/// is shared by the worker and the gRPC front.
///
/// The caller is responsible for providing an `AppModule` whose
/// `config_module` has correct `StorageType` and `WorkerConfig`.
/// `create_hybrid_test_app()` satisfies this requirement.
pub async fn start_test_worker(app_module: Arc<AppModule>) -> Result<TestWorkerHandle> {
    start_test_worker_inner(app_module, false).await
}

/// Start a test worker with the production SANDBOX cleanup coordinator.
pub async fn start_test_worker_with_sandbox(
    app_module: Arc<AppModule>,
) -> Result<TestWorkerHandle> {
    start_test_worker_inner(app_module, true).await
}

async fn start_test_worker_inner(
    app_module: Arc<AppModule>,
    with_sandbox: bool,
) -> Result<TestWorkerHandle> {
    let (lock, wait) = shutdown::create_lock_and_wait();

    let app_wrapper_module = Arc::new(create_test_app_wrapper_module(app_module.clone()));
    // Shared with the app, as in production. MCP_SERVER runners the app
    // registers run on this worker only when the app's runner repository uses
    // this factory too (create_plugin_install_test_app).
    let mcp_clients = app_module.config_module.runner_factory.mcp_clients.clone();
    let runner_factory = Arc::new(RunnerFactory::new(
        app_module.clone(),
        app_wrapper_module,
        mcp_clients,
    ));

    let config_module = app_module.config_module.clone();
    let uses_redis = config_module.storage_type() == proto::jobworkerp::data::StorageType::Scalable;
    let id_generator = Arc::new(IdGeneratorWrapper::new());

    let (shutdown_send, shutdown_recv) = tokio::sync::watch::channel(false);
    let wm = if with_sandbox {
        WorkerModules::new_with_session_and_shutdown(
            config_module,
            id_generator,
            app_module,
            runner_factory,
            None,
            lock.clone(),
            shutdown_recv.clone(),
        )?
    } else {
        WorkerModules::new(config_module, id_generator, app_module, runner_factory)
    };

    // dispatch_jobs_until requires &'static self, so leak the dispatcher.
    // Each call leaks the dispatcher's memory (tests run with --test-threads=1
    // to limit the accumulation); its job loops stop on shutdown_send.
    // TODO: Refactor dispatch_jobs_until to use Arc<Self> to free the dispatcher.
    let dispatcher: &'static dyn JobDispatcher = Box::leak(wm.job_dispatcher);
    dispatcher.dispatch_jobs_until(lock.clone(), shutdown_recv)?;

    Ok(TestWorkerHandle {
        lock: Some(lock),
        _wait: wait,
        shutdown_send,
        uses_redis,
    })
}

/// OCI image used by the local SANDBOX end-to-end tests.
pub const SANDBOX_TEST_IMAGE: &str = "alpine:3.21";

/// Small VM settings for the local SANDBOX end-to-end tests.
pub fn sandbox_test_settings() -> jobworkerp_runner::jobworkerp::runner::SandboxRunnerSettings {
    use jobworkerp_runner::jobworkerp::runner::{SandboxRunnerSettings, SandboxVmConfig};
    SandboxRunnerSettings {
        vm: Some(SandboxVmConfig {
            image: Some(SANDBOX_TEST_IMAGE.into()),
            cpus: Some(1),
            memory_mib: Some(512),
            root_disk_mib: Some(1024),
            ..Default::default()
        }),
        allowed_images: vec![SANDBOX_TEST_IMAGE.into()],
        ..Default::default()
    }
}

/// Creates a non-static SANDBOX worker with `sandbox_test_settings` and returns
/// its ID and unique name. The SANDBOX runner must be in the runner catalog.
pub async fn create_sandbox_test_worker(
    app: &AppModule,
    name_prefix: &str,
) -> Result<(proto::jobworkerp::data::WorkerId, String)> {
    use prost::Message;
    use proto::jobworkerp::data::{ResponseType, WorkerData};

    let runner_id = runner_id_by_name(app, "SANDBOX").await?;
    let name = format!("{name_prefix}_{}", app.job_app.generate_job_id()?.value);
    let worker_id = app
        .worker_app
        .create(&WorkerData {
            name: name.clone(),
            runner_id: Some(runner_id),
            runner_settings: sandbox_test_settings().encode_to_vec(),
            use_static: false,
            response_type: ResponseType::Direct as i32,
            broadcast_results: true,
            ..Default::default()
        })
        .await?;
    Ok((worker_id, name))
}

/// Runs one `useStreaming: true` run task in a minimal workflow and returns
/// the task output, failing on a workflow error or when `timeout` passes
/// without progress.
pub async fn run_streaming_task(
    app: &Arc<AppModule>,
    run: app_wrapper::workflow::definition::workflow::RunTaskConfiguration,
    task_name: &str,
    timeout: std::time::Duration,
) -> Result<serde_json::Value> {
    use anyhow::Context;
    use app::app::job::execute::JobExecutorWrapper;
    use app_wrapper::workflow::{
        definition::{WorkflowLoader, workflow},
        execute::{
            context::{TaskContext, WorkflowContext, WorkflowStatus, WorkflowStreamEvent},
            task::{NamedTimeouts, StreamTaskExecutorTrait, stream::run::RunStreamTaskExecutor},
        },
    };
    use futures::StreamExt;
    use serde_json::json;

    let flow = WorkflowLoader::new_local_only()
        .load_workflow(
            Some(&format!(
                "{}/../app-wrapper/test-files/ls-test.yaml",
                env!("CARGO_MANIFEST_DIR")
            )),
            None,
            false,
        )
        .await?;
    let workflow_context = Arc::new(tokio::sync::RwLock::new(WorkflowContext::new(
        &flow,
        Arc::new(json!({})),
        Arc::new(json!({})),
        None,
    )));
    workflow_context.write().await.status = WorkflowStatus::Running;
    let run_task = workflow::RunTask {
        metadata: serde_json::Map::new(),
        timeout: None,
        run,
        export: None,
        if_: None,
        checkpoint: false,
        input: None,
        output: None,
        then: None,
        use_streaming: true,
    };
    let executor = RunStreamTaskExecutor::new(
        workflow_context,
        Some(timeout),
        Arc::new(NamedTimeouts::new()),
        Arc::new(JobExecutorWrapper::new(app.clone())),
        run_task,
        Arc::new(std::collections::HashMap::new()),
    );
    let task_context = TaskContext::new(
        None,
        Arc::new(json!({})),
        Arc::new(tokio::sync::Mutex::new(Default::default())),
    );
    let stream = executor.execute_stream(
        Arc::new(opentelemetry::Context::new()),
        Arc::new(task_name.to_string()),
        task_context,
    );
    futures::pin_mut!(stream);
    let mut output = None;
    while let Some(event) = tokio::time::timeout(timeout, stream.next())
        .await
        .context("workflow stream stalled")?
    {
        match event {
            Ok(WorkflowStreamEvent::StreamingJobCompleted { context, .. }) => {
                output = Some(context.raw_output.as_ref().clone());
            }
            Ok(_) => {}
            Err(error) => anyhow::bail!("workflow task failed: {error:?}"),
        }
    }
    output.context("task did not complete")
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use infra_utils::infra::test::{
        REDIS_CONFIG, TEST_REDIS_BLOCKING_CLIENT_NAME, TEST_RUNTIME,
        setup_test_redis_blocking_pool, setup_test_redis_client,
    };
    use std::time::Duration;

    /// Waits until a connection of the blocking pool is blocked on the server,
    /// that is, until a dispatcher's BLPOP has actually been sent. Taking a
    /// connection from the pool happens earlier, and a shutdown in between
    /// would leave nothing blocked to release.
    async fn wait_until_dispatchers_block() -> Result<()> {
        let mut connection = setup_test_redis_client()?
            .get_multiplexed_async_connection()
            .await?;
        let name = format!("name={}", *TEST_REDIS_BLOCKING_CLIENT_NAME);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let list: String = redis::cmd("CLIENT")
                    .arg("LIST")
                    .arg("TYPE")
                    .arg("normal")
                    .query_async(&mut connection)
                    .await?;
                let blocked = list.lines().any(|line| {
                    let mut fields = line.split_whitespace();
                    fields.clone().any(|field| field == name)
                        && fields.any(|field| {
                            field
                                .strip_prefix("flags=")
                                .is_some_and(|flags| flags.contains('b'))
                        })
                });
                if blocked {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("no dispatcher blocked in BLPOP")?
    }

    #[test]
    fn shutdown_releases_the_blocking_redis_connections() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let pool = setup_test_redis_blocking_pool().await;
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await?);
            let worker_handle = start_test_worker(app_module).await?;
            wait_until_dispatchers_block().await?;

            worker_handle.shutdown().await;

            // Every slot can be taken again, and each connection answers at
            // once: one still blocked in a pending BLPOP would not.
            let max_size = REDIS_CONFIG.pool_size;
            let mut connections = Vec::with_capacity(max_size);
            for _ in 0..max_size {
                connections.push(tokio::time::timeout(Duration::from_secs(5), pool.get()).await??);
            }
            for connection in connections.iter_mut() {
                let pong: String = tokio::time::timeout(
                    Duration::from_secs(2),
                    redis::cmd("PING").query_async(&mut **connection),
                )
                .await??;
                assert_eq!(pong, "PONG");
            }
            Ok(())
        })
    }

    #[test]
    fn stopped_worker_leaves_new_jobs_in_the_queue() -> Result<()> {
        use infra::infra::job::rows::{JobqueueAndCodec, UseJobqueueAndCodec};
        use redis::AsyncCommands;

        TEST_RUNTIME.block_on(async {
            let pool = setup_test_redis_blocking_pool().await;
            let app_module = Arc::new(app::module::test::create_hybrid_test_app().await?);
            let (channel, _) = app_module
                .config_module
                .worker_config
                .channel_concurrency_pair()
                .into_iter()
                .next()
                .expect("a dispatched channel");
            let queue = JobqueueAndCodec::queue_channel_name(
                channel,
                Some(&(proto::jobworkerp::data::Priority::Medium as i32)),
            );
            let worker_handle = start_test_worker(app_module).await?;
            wait_until_dispatchers_block().await?;
            worker_handle.shutdown().await;

            // Nothing of the stopped worker, including a BLPOP it gave up on,
            // may take an item pushed after it stopped.
            let mut connection = pool.get().await?;
            let _: () = connection.del(&queue).await?;
            let _: () = connection.rpush(&queue, b"not-a-job".to_vec()).await?;
            // A leftover BLPOP takes the item at once; a running dispatcher
            // within its fetch interval.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let remaining: usize = connection.llen(&queue).await?;
            let _: () = connection.del(&queue).await?;
            assert_eq!(remaining, 1);
            Ok(())
        })
    }
}
