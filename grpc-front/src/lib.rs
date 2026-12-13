#[macro_use]
extern crate debug_stub_derive;

pub mod front;
pub mod proto;
pub mod registration;
pub mod service;
pub mod shutdown;

use anyhow::Result;
use app::app::plugin_install::PluginInstallContext;
use app::module::AppModule;
use command_utils::util::shutdown::ShutdownLock;
use jobworkerp_base::{GRPC_ADDR, MAX_FRAME_SIZE, USE_WEB};
use std::sync::Arc;

pub async fn start_front_server(
    app_module: Arc<AppModule>,
    plugin_install: PluginInstallContext,
    lock: ShutdownLock,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let res = async {
        let grpc_web_origins = front::server::grpc_web_origins_from_env()?;
        front::server::start_server(
            app_module,
            plugin_install,
            lock,
            *GRPC_ADDR,
            *USE_WEB,
            grpc_web_origins,
            *MAX_FRAME_SIZE,
            shutdown,
        )
        .await
    }
    .await
    .map_err(|err| {
        tracing::error!("failed to create server: {:?}", err);
        err
    });

    tracing::debug!("server shutdown. res:{:?}", res);
    command_utils::util::tracing::shutdown_tracer_provider();
    res
}
