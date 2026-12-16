//! Standalone HTTP/JSON/SSE process for the independent Agent Server.

use agent_server::config::AgentServerConfig;
use agent_server::server::{StartupError, build_application, connect_jobworkerp_rpc};
use command_utils::util::tracing::{
    load_tracing_config_from_env, shutdown_tracer_provider, tracing_init,
};

#[tokio::main]
async fn main() {
    // Without LOG_* variables this logs to stdout only, so the server never writes files itself.
    if let Err(error) = tracing_init(load_tracing_config_from_env().unwrap_or_default()).await {
        // No logger exists yet, so this is the only place that can report the failure.
        eprintln!("Agent Server could not initialize logging: {error:#}");
        std::process::exit(1);
    }
    let result = run().await;
    if let Err(error) = &result {
        // StartupError's Display never contains the gRPC endpoint or any token.
        tracing::error!(error = %error, "Agent Server failed");
    }
    shutdown_tracer_provider();
    if result.is_err() {
        std::process::exit(1);
    }
}

async fn run() -> Result<(), StartupError> {
    let config = AgentServerConfig::from_env().map_err(StartupError::Configuration)?;
    // All service adapters share this single connected gRPC channel.
    let rpc = connect_jobworkerp_rpc(config.grpc_endpoint.clone(), config.grpc_auth_token.clone())
        .await?;
    let (address, app) = build_application(config, rpc).await?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .map_err(|_| StartupError::BindListener)?;
    tracing::info!(%address, "Agent Server is listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|_| StartupError::ServeHttp)
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };

    #[cfg(unix)]
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    #[cfg(not(unix))]
    ctrl_c.await;
}
