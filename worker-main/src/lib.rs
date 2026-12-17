pub mod embedded_agent_server;
pub mod instance;

use anyhow::Result;
use app::app::plugin_install::PluginInstallContext;
use app::module::background::{BackgroundTasks, ProcessRole};
use app::module::{AppConfigModule, AppModule};
use app_wrapper::modules::AppWrapperModule;
use app_wrapper::runner::RunnerFactory;
use command_utils::util::shutdown;
use command_utils::util::shutdown::{ShutdownLock, ShutdownWait};
use embedded_agent_server::EmbeddedAgentServer;
use infra::infra::IdGeneratorWrapper;
use instance::WorkerInstanceManager;
use jobworkerp_runner::runner::mcp::config::McpConfig;
use jobworkerp_runner::runner::mcp::proxy::McpServerFactory;
use jobworkerp_runner::runner::{factory::RunnerSpecFactory, plugins::Plugins};
use mcp_server::{McpHandler, McpServerConfig, resolve_mcp_auth_config_from_env};
use std::sync::Arc;
use tokio::sync::{OnceCell, watch};
use worker_app::WorkerModules;
use worker_app::worker::dispatcher::JobDispatcher;
use worker_app::worker::instance_session::WorkerInstanceSessionHandle;

const MCP_DEFAULT_ADDR: &str = "127.0.0.1:8000";

/// Awaits a service of the all-in-one that may be switched off.
async fn optional(service: Option<impl Future<Output = Result<()>>>) -> Result<()> {
    match service {
        Some(service) => service.await,
        None => Ok(()),
    }
}

/// Runs a service of the all-in-one. When it fails, the other services are told to stop: the
/// process is of no use without it, and they would otherwise keep it running until a signal
/// arrives.
async fn stop_all_on_failure(
    name: &'static str,
    service: impl Future<Output = Result<()>>,
    stop_all: watch::Sender<bool>,
) -> Result<()> {
    let result = service.await;
    tracing::debug!("{name} completed: {result:?}");
    if let Err(error) = &result {
        tracing::error!("{name} failed: {error:#}");
        let _ = stop_all.send(true);
    }
    result
}

/// Stops what the services leave behind, also after one of them failed, and returns
/// `services_result`.
async fn shut_down_all_in_one(
    services_result: Result<()>,
    shutdown_send: &watch::Sender<bool>,
    background_tasks: BackgroundTasks,
    instance_manager: WorkerInstanceManager,
    registrar: Option<grpc_front::registration::NodeRegistrar>,
    mut wait: ShutdownWait,
) -> Result<()> {
    let _ = shutdown_send.send(true);
    background_tasks.join().await;

    if let Err(e) = instance_manager.shutdown().await {
        tracing::warn!("Failed to shutdown instance manager: {}", e);
    }
    // Sends the unregister, so the conductor sees the node leave at once.
    if let Some(registrar) = registrar {
        registrar.join().await;
    }

    tracing::info!("waiting shutdown signal (with timeout)");
    tokio::select! {
        _ = wait.wait() => {
            tracing::debug!("all locks released normally");
        }
        _ = tokio::time::sleep(tokio::time::Duration::from_secs(5)) => {
            tracing::warn!("shutdown timeout - forcing exit");
        }
    }

    tracing::debug!("shutdown telemetry");
    command_utils::util::tracing::shutdown_tracer_provider();
    if services_result.is_ok() {
        tracing::info!("shutdown normally");
    }
    services_result
}

/// Runs the switchable services of the all-in-one (AG-UI with the modules it needs, and Agent
/// Server); returns their results in that order. The services hold their own clones of `lock`,
/// so the caller can release the original right away.
fn embedded_services(
    ag_ui: Option<(Arc<AppWrapperModule>, Arc<AppModule>)>,
    agent_server: Option<EmbeddedAgentServer>,
    lock: &ShutdownLock,
    shutdown_recv: &watch::Receiver<bool>,
    shutdown_send: &watch::Sender<bool>,
) -> impl Future<Output = (Result<()>, Result<()>)> + use<> {
    let ag_ui = ag_ui.map(|(app_wrapper_module, app_module)| {
        stop_all_on_failure(
            "AG-UI server",
            ag_ui_front::boot_embedded_server(
                app_wrapper_module,
                app_module,
                lock.clone(),
                shutdown_recv.clone(),
            ),
            shutdown_send.clone(),
        )
    });
    let agent_server = agent_server.map(|server| {
        stop_all_on_failure(
            "Agent Server",
            server.run(lock.clone(), shutdown_recv.clone()),
            shutdown_send.clone(),
        )
    });
    async move { tokio::join!(optional(ag_ui), optional(agent_server)) }
}

/// Check if AG-UI server is enabled via environment variable.
/// Accepts "true" or "1" (case-insensitive, with whitespace trimmed).
fn is_ag_ui_enabled() -> bool {
    std::env::var("AG_UI_ENABLED")
        .map(|v| {
            let v = v.trim().to_lowercase();
            v == "true" || v == "1"
        })
        .unwrap_or(false)
}

pub async fn start_worker(
    app_module: Arc<AppModule>,
    runner_factory: Arc<RunnerFactory>,
    lock: ShutdownLock,
) -> Result<()> {
    start_worker_with_session(app_module, runner_factory, lock, None).await
}

pub async fn start_worker_with_session(
    app_module: Arc<AppModule>,
    runner_factory: Arc<RunnerFactory>,
    lock: ShutdownLock,
    worker_instance_session: Option<WorkerInstanceSessionHandle>,
) -> Result<()> {
    start_worker_with_session_inner(
        app_module,
        runner_factory,
        lock,
        worker_instance_session,
        None,
    )
    .await
}

/// Start the worker that stops dispatching when `shutdown` turns true, instead of on its own
/// signal handler; the caller turns it true on SIGINT/SIGTERM. SANDBOX cleanup also needs it.
pub async fn start_worker_with_session_and_shutdown(
    app_module: Arc<AppModule>,
    runner_factory: Arc<RunnerFactory>,
    lock: ShutdownLock,
    worker_instance_session: Option<WorkerInstanceSessionHandle>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    start_worker_with_session_inner(
        app_module,
        runner_factory,
        lock,
        worker_instance_session,
        Some(shutdown),
    )
    .await
}

async fn start_worker_with_session_inner(
    app_module: Arc<AppModule>,
    runner_factory: Arc<RunnerFactory>,
    lock: ShutdownLock,
    worker_instance_session: Option<WorkerInstanceSessionHandle>,
    shutdown: Option<watch::Receiver<bool>>,
) -> Result<()> {
    let config_module = app_module.config_module.clone();

    let id_generator = Arc::new(IdGeneratorWrapper::new());
    let wm = match &shutdown {
        Some(shutdown) => WorkerModules::new_with_session_and_shutdown(
            config_module,
            id_generator,
            app_module,
            runner_factory,
            worker_instance_session,
            lock.clone(),
            shutdown.clone(),
        )?,
        None => WorkerModules::new_with_session(
            config_module,
            id_generator,
            app_module,
            runner_factory,
            worker_instance_session,
        ),
    };

    // create and start job dispatcher
    static JOB_DISPATCHER: OnceCell<Box<dyn JobDispatcher + 'static>> = OnceCell::const_new();
    let dispatcher = JOB_DISPATCHER
        .get_or_init(|| async move { wm.job_dispatcher })
        .await;

    // A process that stops its services itself (e.g. when one of them fails) must stop the
    // dispatcher too, not only on a signal.
    match shutdown {
        Some(shutdown) => dispatcher.dispatch_jobs_until(lock, shutdown)?,
        None => dispatcher.dispatch_jobs(lock)?,
    }

    tracing::debug!("worker started");
    Ok(())
}

pub async fn boot_all_in_one() -> Result<()> {
    // Validate before any service starts so a bad value aborts boot instead of
    // leaving the worker running without the gRPC server.
    let grpc_web_origins = grpc_front::front::server::grpc_web_origins_from_env()?;
    let agent_server = EmbeddedAgentServer::prepare_from_env(*jobworkerp_base::GRPC_ADDR).await?;
    let (lock, wait) = shutdown::create_lock_and_wait();

    // Create shutdown signal for coordinated shutdown
    let (shutdown_send, shutdown_recv) = tokio::sync::watch::channel(false);

    let plugins = Arc::new(Plugins::new());
    // Before the MCP servers start: a bad setting stops the process first.
    let prepared_plugin_install = PluginInstallContext::prepare_from_env()?;

    // load mcp config
    let mcp_clients = match McpConfig::load(&jobworkerp_base::MCP_CONFIG_PATH.clone()).await {
        Ok(mcp_clients) => {
            let c = Arc::new(McpServerFactory::new(mcp_clients));
            c.test_all().await?;
            c
        }
        Err(e) => {
            tracing::info!("mcp config not loaded: {:#?}", e);
            Arc::new(McpServerFactory::default())
        }
    };

    let runner_spec_factory =
        Arc::new(RunnerSpecFactory::new(plugins.clone(), mcp_clients.clone()));
    let app_config_module = Arc::new(AppConfigModule::new_by_env(runner_spec_factory.clone()));

    let app_module = Arc::new(AppModule::new_by_env(app_config_module).await?);
    let app_wrapper_module = Arc::new(AppWrapperModule::new_by_env(
        app_module
            .repositories
            .redis_module
            .as_ref()
            .map(|r| r.redis_pool),
    ));

    app_module.on_start_all_in_one().await?;
    // Held until the process ends: it keeps PLUGIN_INSTALL_DIR locked.
    let plugin_install = prepared_plugin_install.start(&app_module).await?;

    // Initialize Worker Instance Registry (registers instance and starts heartbeat)
    let instance_manager =
        WorkerInstanceManager::initialize(&app_module, shutdown_recv.clone()).await?;
    // The periodic tasks of this process (see app::module::background).
    let background_tasks = BackgroundTasks::spawn(
        app_module.clone(),
        ProcessRole::AllInOne,
        shutdown_recv.clone(),
    );
    // Registers this node with a conductor when CONDUCTOR_URL is set.
    let registrar = grpc_front::registration::NodeRegistrar::spawn_from_env(
        app_module.config_module.storage_type(),
        shutdown_recv.clone(),
    );

    let runner_factory = Arc::new(RunnerFactory::new(
        app_module.clone(),
        app_wrapper_module.clone(),
        mcp_clients,
    ));

    // Check if AG-UI server is enabled
    let ag_ui_enabled = is_ag_ui_enabled();

    if ag_ui_enabled {
        tracing::info!("start worker, gRPC server, and AG-UI server");
    } else {
        tracing::info!("start worker and gRPC server");
    }

    // Worker future
    let worker_future = start_worker_with_session_and_shutdown(
        app_module.clone(),
        runner_factory,
        lock.clone(),
        instance_manager.session(),
        shutdown_recv.clone(),
    );

    // gRPC Front Server future with coordinated shutdown
    let grpc_lock = lock.clone();
    let grpc_app_module = app_module.clone();
    let grpc_plugin_install = plugin_install.clone();
    let mut grpc_shutdown_recv = shutdown_recv.clone();
    let grpc_future = async move {
        let addr = *jobworkerp_base::GRPC_ADDR;
        let use_web = *jobworkerp_base::USE_WEB;
        let max_frame_size = *jobworkerp_base::MAX_FRAME_SIZE;

        let (grpc_tx, grpc_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = grpc_shutdown_recv.changed().await;
            tracing::info!("gRPC server received shutdown signal");
            let _ = grpc_tx.send(());
        });

        let result = grpc_front::front::server::start_server_with_shutdown(
            grpc_app_module,
            grpc_plugin_install,
            addr,
            use_web,
            grpc_web_origins,
            max_frame_size,
            grpc_rx,
        )
        .await;
        grpc_lock.unlock();
        result
    };

    // Spawn shutdown signal handler (SIGINT + SIGTERM on Unix)
    shutdown::spawn_shutdown_handler(shutdown_send.clone());

    let embedded_future = embedded_services(
        ag_ui_enabled.then_some((app_wrapper_module, app_module)),
        agent_server,
        &lock,
        &shutdown_recv,
        &shutdown_send,
    );
    // Release the original lock since all services have their own clones
    lock.unlock();

    let (worker_result, grpc_result, (ag_ui_result, agent_server_result)) = tokio::join!(
        stop_all_on_failure("worker", worker_future, shutdown_send.clone()),
        stop_all_on_failure("gRPC server", grpc_future, shutdown_send.clone()),
        embedded_future
    );

    let services_result = worker_result
        .and(grpc_result)
        .and(ag_ui_result)
        .and(agent_server_result);
    shut_down_all_in_one(
        services_result,
        &shutdown_send,
        background_tasks,
        instance_manager,
        registrar,
        wait,
    )
    .await
}

/// Boot all-in-one with MCP Server in addition to gRPC Front.
///
/// This function starts the Worker, gRPC Server, and MCP Server together in a single process,
/// allowing both gRPC clients and MCP clients (like Claude Desktop) to interact with jobworkerp.
/// Optionally starts AG-UI server if AG_UI_ENABLED=true.
pub async fn boot_all_in_one_mcp() -> Result<()> {
    // Validate before any service starts so a bad value aborts boot instead of
    // leaving the worker running without the gRPC server.
    let grpc_web_origins = grpc_front::front::server::grpc_web_origins_from_env()?;
    let agent_server = EmbeddedAgentServer::prepare_from_env(*jobworkerp_base::GRPC_ADDR).await?;
    let (lock, wait) = shutdown::create_lock_and_wait();

    let (shutdown_send, shutdown_recv) = tokio::sync::watch::channel(false);
    let mcp_auth_config = resolve_mcp_auth_config_from_env()?;

    let plugins = Arc::new(Plugins::new());
    // Before the MCP servers start: a bad setting stops the process first.
    let prepared_plugin_install = PluginInstallContext::prepare_from_env()?;

    // load mcp config
    let mcp_clients = match McpConfig::load(&jobworkerp_base::MCP_CONFIG_PATH.clone()).await {
        Ok(mcp_clients) => {
            let c = Arc::new(McpServerFactory::new(mcp_clients));
            c.test_all().await?;
            c
        }
        Err(e) => {
            tracing::info!("mcp config not loaded: {:#?}", e);
            Arc::new(McpServerFactory::default())
        }
    };

    let runner_spec_factory =
        Arc::new(RunnerSpecFactory::new(plugins.clone(), mcp_clients.clone()));
    let app_config_module = Arc::new(AppConfigModule::new_by_env(runner_spec_factory.clone()));

    let app_module = Arc::new(AppModule::new_by_env(app_config_module).await?);
    let app_wrapper_module = Arc::new(AppWrapperModule::new_by_env(
        app_module
            .repositories
            .redis_module
            .as_ref()
            .map(|r| r.redis_pool),
    ));

    app_module.on_start_all_in_one().await?;
    // Held until the process ends: it keeps PLUGIN_INSTALL_DIR locked.
    let plugin_install = prepared_plugin_install.start(&app_module).await?;

    // Initialize Worker Instance Registry (registers instance and starts heartbeat)
    let instance_manager =
        WorkerInstanceManager::initialize(&app_module, shutdown_recv.clone()).await?;
    // The periodic tasks of this process (see app::module::background).
    let background_tasks = BackgroundTasks::spawn(
        app_module.clone(),
        ProcessRole::AllInOne,
        shutdown_recv.clone(),
    );
    // Registers this node with a conductor when CONDUCTOR_URL is set.
    let registrar = grpc_front::registration::NodeRegistrar::spawn_from_env(
        app_module.config_module.storage_type(),
        shutdown_recv.clone(),
    );

    let runner_factory = Arc::new(RunnerFactory::new(
        app_module.clone(),
        app_wrapper_module.clone(),
        mcp_clients,
    ));

    // MCP Handler setup
    let function_app = app_module.function_app.clone();
    let function_set_app = app_module.function_set_app.clone();
    let mcp_config = McpServerConfig::from_env()?;
    // Check if AG-UI server is enabled
    let ag_ui_enabled = is_ag_ui_enabled();

    if ag_ui_enabled {
        tracing::info!("start worker, gRPC server, MCP server, and AG-UI server");
    } else {
        tracing::info!("start worker, gRPC server, and MCP server");
    }

    // Worker future
    let worker_future = start_worker_with_session_and_shutdown(
        app_module.clone(),
        runner_factory,
        lock.clone(),
        instance_manager.session(),
        shutdown_recv.clone(),
    );

    // gRPC Front Server future
    let grpc_lock = lock.clone();
    let grpc_app_module = app_module.clone();
    let grpc_plugin_install = plugin_install.clone();
    let mut grpc_shutdown_recv = shutdown_recv.clone();
    let grpc_future = async move {
        let addr = *jobworkerp_base::GRPC_ADDR;
        let use_web = *jobworkerp_base::USE_WEB;
        let max_frame_size = *jobworkerp_base::MAX_FRAME_SIZE;

        let (grpc_tx, grpc_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = grpc_shutdown_recv.changed().await;
            tracing::info!("gRPC server received shutdown signal");
            let _ = grpc_tx.send(());
        });

        let result = grpc_front::front::server::start_server_with_shutdown(
            grpc_app_module,
            grpc_plugin_install,
            addr,
            use_web,
            grpc_web_origins,
            max_frame_size,
            grpc_rx,
        )
        .await;
        grpc_lock.unlock();
        result
    };

    // MCP Server future
    let mcp_lock = lock.clone();
    let mut mcp_shutdown_recv = shutdown_recv.clone();
    let mcp_future = async move {
        let bind_addr = std::env::var("MCP_ADDR").unwrap_or_else(|_| MCP_DEFAULT_ADDR.to_string());
        let handler = McpHandler::new_resolved(function_app, function_set_app, mcp_config).await;
        let handler_factory = move || Ok(handler.clone());
        let shutdown_signal: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(async move {
                let _ = mcp_shutdown_recv.changed().await;
                tracing::info!("MCP server received shutdown signal");
            });
        mcp_server::boot_streamable_http_server_with_auth_config(
            handler_factory,
            &bind_addr,
            mcp_lock,
            Some(shutdown_signal),
            mcp_auth_config,
        )
        .await
    };

    // Spawn shutdown signal handler (SIGINT + SIGTERM on Unix)
    shutdown::spawn_shutdown_handler(shutdown_send.clone());

    let embedded_future = embedded_services(
        ag_ui_enabled.then_some((app_wrapper_module, app_module)),
        agent_server,
        &lock,
        &shutdown_recv,
        &shutdown_send,
    );
    // Release the original lock since all services have their own clones
    lock.unlock();

    let (worker_result, grpc_result, mcp_result, (ag_ui_result, agent_server_result)) = tokio::join!(
        stop_all_on_failure("worker", worker_future, shutdown_send.clone()),
        stop_all_on_failure("gRPC server", grpc_future, shutdown_send.clone()),
        stop_all_on_failure("MCP server", mcp_future, shutdown_send.clone()),
        embedded_future
    );

    let services_result = worker_result
        .and(grpc_result)
        .and(mcp_result)
        .and(ag_ui_result)
        .and(agent_server_result);
    shut_down_all_in_one(
        services_result,
        &shutdown_send,
        background_tasks,
        instance_manager,
        registrar,
        wait,
    )
    .await
}
