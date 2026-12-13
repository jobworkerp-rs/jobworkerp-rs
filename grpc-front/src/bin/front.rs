use std::sync::Arc;

use anyhow::Result;
use app::app::plugin_install::PluginInstallContext;
use app::module::background::{BackgroundTasks, ProcessRole};
use app::module::{AppConfigModule, AppModule};
use command_utils::util::shutdown;
use dotenvy::dotenv;
use jobworkerp_runner::runner::{
    factory::RunnerSpecFactory,
    mcp::{config::McpConfig, proxy::McpServerFactory},
    plugins::Plugins,
};

// start front_server
#[tokio::main]
async fn main() -> Result<()> {
    jobworkerp_base::exit_if_version_requested!();
    dotenv().ok();

    command_utils::util::tracing::init_from_env_and_filename("jobworkerp-front", "log").await?;

    // Create shutdown signal for coordinated shutdown
    let (shutdown_send, shutdown_recv) = tokio::sync::watch::channel(false);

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
    let runner_factory = Arc::new(RunnerSpecFactory::new(
        Arc::new(Plugins::new()),
        mcp_clients,
    ));
    let config_module = Arc::new(AppConfigModule::new_by_env(runner_factory));
    let app_module = Arc::new(AppModule::new_by_env(config_module.clone()).await?);
    // setup runner on start front
    app_module.on_start_front().await?;
    // Held until the process ends: it keeps PLUGIN_INSTALL_DIR locked.
    let plugin_install = prepared_plugin_install.start(&app_module).await?;

    // The periodic tasks of this process (see app::module::background).
    let background_tasks = BackgroundTasks::spawn(
        app_module.clone(),
        ProcessRole::Front,
        shutdown_recv.clone(),
    );
    let registrar = grpc_front::registration::NodeRegistrar::spawn_from_env(
        app_module.config_module.storage_type(),
        shutdown_recv.clone(),
    );

    let (lock, mut wait) = shutdown::create_lock_and_wait();

    // Spawn shutdown signal handler (SIGINT + SIGTERM on Unix)
    shutdown::spawn_shutdown_handler(shutdown_send.clone());

    // trace::tracing_init_jaeger(&jeager_addr);
    let ret =
        grpc_front::start_front_server(app_module, plugin_install.clone(), lock, shutdown_recv)
            .await;

    tracing::info!("waiting shutdown");
    wait.wait().await;

    // Send shutdown signal (in case not already sent)
    let _ = shutdown_send.send(true);

    background_tasks.join().await;
    if let Some(registrar) = registrar {
        registrar.join().await;
    }

    command_utils::util::tracing::shutdown_tracer_provider();
    tracing::info!("shutdown");

    ret
}
