pub mod recovery;

use infra::infra::worker_instance::WorkerInstanceRepository;
use jobworkerp_base::job_status_config::JobStatusConfig;
use jobworkerp_base::worker_instance_config::WorkerInstanceConfig;
use proto::jobworkerp::data::StorageType;
use std::sync::Arc;

/// Whether lost RUNNING jobs are recovered through the RDB status index: it
/// takes the setting, a valid configuration, Scalable storage and the index.
pub fn rdb_status_recovery_enabled(
    instance_config: &WorkerInstanceConfig,
    job_status_config: &JobStatusConfig,
    storage_type: StorageType,
) -> bool {
    instance_config.rdb_status_recovery.enabled
        && instance_config.validate_rdb_status_recovery().is_ok()
        && storage_type == StorageType::Scalable
        && job_status_config.rdb_indexing_enabled
}

/// Cleanup of expired worker instances (Scalable only), run periodically by
/// `crate::module::background`.
///
/// With the recovery enabled, the jobs an expired instance was running are
/// recovered before it is deleted.
pub(crate) struct InstanceCleanupTask {
    repository: Arc<dyn WorkerInstanceRepository>,
    recovery_coordinator: Option<Arc<recovery::WorkerInstanceRecoveryCoordinator>>,
}

impl InstanceCleanupTask {
    pub(crate) fn new(
        repository: Arc<dyn WorkerInstanceRepository>,
        recovery_coordinator: Option<Arc<recovery::WorkerInstanceRecoveryCoordinator>>,
    ) -> Self {
        Self {
            repository,
            recovery_coordinator,
        }
    }

    pub(crate) async fn run_once(&self, timeout_millis: i64) {
        // Do not run the legacy delete-only cleanup when the recovery is
        // enabled: it would erase the evidence needed to report lost jobs.
        if let Some(coordinator) = &self.recovery_coordinator {
            if let Err(error) = coordinator.recover_expired_instances(timeout_millis).await {
                tracing::warn!(%error, "failed to recover expired worker instances");
            }
            return;
        }
        match self.repository.delete_expired(timeout_millis).await {
            Ok(deleted) if deleted > 0 => {
                tracing::info!("Cleaned up {} expired worker instances", deleted);
            }
            Ok(_) => {
                tracing::debug!("No expired worker instances to clean up");
            }
            Err(e) => {
                tracing::warn!("Failed to clean up expired instances: {}", e);
            }
        }
    }
}
