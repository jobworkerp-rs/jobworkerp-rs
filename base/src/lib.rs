use job_status_config::JobStatusConfig;
use once_cell::sync::Lazy;
use std::{env, net::SocketAddr};
use temp_worker_reap_config::TempWorkerReapConfig;
use worker_instance_config::WorkerInstanceConfig;

pub mod codec;
pub mod error;
pub mod job_status_config;
pub mod limits;
pub mod plugin_install_config;
pub mod temp_worker_reap_config;
#[cfg(feature = "test-utils")]
pub mod test_process;
pub mod version_flag;
pub mod worker_instance_config;

pub static APP_NAME: &str = "jobworkerp";
pub static APP_WORKER_NAME: &str = "jobworkerp-worker";
pub static APP_FRONT_NAME: &str = "jobworkerp-front";

pub static MCP_CONFIG_PATH: Lazy<String> =
    Lazy::new(|| std::env::var("MCP_CONFIG").unwrap_or_else(|_| "mcp-settings.toml".to_string()));

pub static GRPC_ADDR: Lazy<SocketAddr> = Lazy::new(|| {
    env::var("GRPC_ADDR")
        .unwrap_or_else(|_| {
            // tracing::info!("GRPC_ADDR not specified. set default 127.0.0.1:9000");
            "0.0.0.0:9000".to_string()
        })
        .parse()
        .unwrap()
});

pub static USE_WEB: Lazy<bool> = Lazy::new(|| {
    env::var("USE_GRPC_WEB")
        .unwrap_or("false".to_owned())
        .parse()
        .unwrap()
});

/// Raw `GRPC_WEB_ALLOWED_ORIGINS`: comma separated origins, `*` for any origin.
/// Unset or empty allows no cross-origin access.
pub static GRPC_WEB_ALLOWED_ORIGINS: Lazy<String> =
    Lazy::new(|| env::var("GRPC_WEB_ALLOWED_ORIGINS").unwrap_or_default());

/// Shared secret of the gRPC services: when set, clients send the same value
/// in the `jobworkerp-auth` header.
pub const AUTH_TOKEN_ENV_KEY: &str = "AUTH_TOKEN";

/// `AUTH_TOKEN`, read on each call so that a changed token takes effect
/// without a restart. An empty value is set: clients must then send an empty
/// header value.
pub fn auth_token_from_env() -> Option<String> {
    env::var(AUTH_TOKEN_ENV_KEY).ok()
}

pub static MAX_FRAME_SIZE: Lazy<Option<u32>> =
    Lazy::new(|| env::var("MAX_FRAME_SIZE").ok().map(|s| s.parse().unwrap()));

pub static JOB_STATUS_CONFIG: Lazy<JobStatusConfig> = Lazy::new(JobStatusConfig::from_env);

pub static TEMP_WORKER_REAP_CONFIG: Lazy<TempWorkerReapConfig> =
    Lazy::new(TempWorkerReapConfig::from_env);

pub static WORKER_INSTANCE_CONFIG: Lazy<WorkerInstanceConfig> =
    Lazy::new(WorkerInstanceConfig::from_env);
