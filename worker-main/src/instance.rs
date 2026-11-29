use anyhow::Result;
use app::app::worker_instance::rdb_status_recovery_enabled;
use app::module::AppModule;
use infra::infra::worker_instance::UseWorkerInstanceRepository;
use infra::infra::worker_instance::WorkerInstanceRepository;
use jobworkerp_base::{JOB_STATUS_CONFIG, WORKER_INSTANCE_CONFIG};
use rand::RngExt;
use std::sync::Arc;
use tokio::sync::watch;
use worker_app::worker::host::collect_host_info;
use worker_app::worker::instance_registrar::WorkerInstanceRegistrar;
use worker_app::worker::instance_session::WorkerInstanceSessionHandle;

/// Generate a non-zero positive logical instance ID.
///
/// An OS-seeded RNG prevents a restarted process from reusing a prior
/// process's ownership ID merely because it received the same IP/PID pair.
fn generate_instance_id() -> i64 {
    rand::rng().random_range(1..=i64::MAX)
}

/// Get IP address as string
fn get_ip_address() -> String {
    command_utils::util::id_generator::iputil::resolve_host_ipv4()
        .map(|ip| ip.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Get hostname if available
fn get_hostname() -> Option<String> {
    hostname::get().ok().and_then(|h| h.into_string().ok())
}

/// Manager for the registration of a worker instance
///
/// Handles, in the processes that run a worker (worker and all-in-one):
/// - Instance registration on startup
/// - Heartbeat loop execution
/// - Instance unregistration on shutdown
///
/// The cleanup of expired instances is one of the periodic tasks of
/// `app::module::background`.
pub struct WorkerInstanceManager {
    registrar: Option<Arc<WorkerInstanceRegistrar>>,
    heartbeat_handle: Option<tokio::task::JoinHandle<Result<()>>>,
    session: Option<WorkerInstanceSessionHandle>,
}

impl WorkerInstanceManager {
    /// Initialize and register the worker instance
    ///
    /// This should be called early in the boot process, after AppModule is created.
    pub async fn initialize(
        app_module: &Arc<AppModule>,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Result<Self> {
        let config = WORKER_INSTANCE_CONFIG.clone();

        let recovery_config_valid = match config.validate_rdb_status_recovery() {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(
                    %error,
                    "RDB status-index recovery is disabled by invalid worker-instance configuration"
                );
                false
            }
        };

        if !config.enabled {
            tracing::info!("Worker instance registration is disabled");
            return Ok(Self {
                registrar: None,
                heartbeat_handle: None,
                session: None,
            });
        }

        let storage_type = app_module.config_module.storage_type();
        let rdb_status_recovery_enabled =
            rdb_status_recovery_enabled(&config, &JOB_STATUS_CONFIG, storage_type);
        if config.rdb_status_recovery.enabled
            && recovery_config_valid
            && !rdb_status_recovery_enabled
        {
            tracing::error!(
                "RDB status-index recovery is disabled because scalable storage and RDB status indexing are required"
            );
        }
        let repository: Arc<dyn WorkerInstanceRepository> =
            app_module.repositories.worker_instance_repository();

        let instance_id = generate_instance_id();
        let ip_address = get_ip_address();
        let hostname = get_hostname();
        let channels = app_module
            .config_module
            .worker_config
            .channel_concurrency_pair();

        let session = rdb_status_recovery_enabled.then(|| {
            WorkerInstanceSessionHandle::new(
                instance_id,
                std::time::Duration::from_secs(config.timeout_sec),
                std::time::Duration::from_secs(config.rdb_status_recovery.start_permit_timeout_sec),
            )
        });

        let host_info = collect_host_info(&config.labels).await;
        let mut reg = WorkerInstanceRegistrar::new(
            instance_id,
            ip_address,
            hostname,
            channels,
            repository,
            config,
            storage_type,
        )
        .with_host_info(host_info);
        if let Some(handle) = session.clone() {
            reg = reg.with_session(handle).with_rdb_status_recovery_protocol();
        }
        let reg = Arc::new(reg);

        // Register on startup
        reg.register().await?;

        // Start heartbeat loop
        let registrar = reg.clone();
        let heartbeat_handle = Some(tokio::spawn(async move {
            registrar.start_heartbeat_loop(shutdown_rx).await
        }));

        Ok(Self {
            registrar: Some(reg),
            heartbeat_handle,
            session,
        })
    }

    /// Shutdown and unregister the worker instance
    ///
    /// This should be called during graceful shutdown, after other services have stopped.
    pub async fn shutdown(self) -> Result<()> {
        // Wait for heartbeat loop to finish
        if let Some(handle) = self.heartbeat_handle {
            let _ = handle.await;
        }

        // Unregister instance (only if registration was enabled)
        if let Some(registrar) = &self.registrar {
            registrar.unregister().await?;
        }

        Ok(())
    }

    /// Get reference to the registrar (if registration is enabled)
    #[allow(dead_code)]
    pub fn registrar(&self) -> Option<&Arc<WorkerInstanceRegistrar>> {
        self.registrar.as_ref()
    }

    pub fn session(&self) -> Option<WorkerInstanceSessionHandle> {
        self.session.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_instance_id_is_positive() {
        let id = generate_instance_id();
        assert!(id > 0);
    }

    #[test]
    fn test_instance_id_is_not_process_derived() {
        let id1 = generate_instance_id();
        let id2 = generate_instance_id();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_get_ip_address_returns_valid_format() {
        let ip = get_ip_address();
        // Should be either "unknown" or a valid IP format
        if ip != "unknown" {
            // Check it's a valid IPv4 format (4 octets separated by dots)
            let parts: Vec<&str> = ip.split('.').collect();
            assert_eq!(parts.len(), 4);
            for part in parts {
                // Just verify parsing succeeds (u8 range is already 0-255)
                let _num: u8 = part.parse().expect("Should be valid octet");
            }
        }
    }

    #[test]
    fn test_get_hostname_returns_option() {
        let hostname = get_hostname();
        // Just verify it doesn't panic and returns Some or None
        if let Some(name) = hostname {
            assert!(!name.is_empty());
        }
    }
}
