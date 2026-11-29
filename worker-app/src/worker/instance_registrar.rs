use anyhow::Result;
use command_utils::util::datetime;
use infra::infra::worker_instance::WorkerInstanceRepository;
use jobworkerp_base::worker_instance_config::WorkerInstanceConfig;
use proto::jobworkerp::data::{
    ChannelConfig, HostInfo, HostStatus, StorageType, WorkerInstanceData, WorkerInstanceId,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::watch;
use tokio::time::{Duration, interval};

use super::host::collect_host_status;
use super::instance_session::WorkerInstanceSessionHandle;
use super::running_jobs::{RUNNING_JOBS, RunningJobs};

/// Collecting the status takes milliseconds; anything slower is a stuck
/// mount, and waiting longer would delay the heartbeat that recovery relies on.
const HOST_STATUS_TIMEOUT: Duration = Duration::from_secs(1);

struct ClearOnDrop(Arc<AtomicBool>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Worker instance registrar for managing instance lifecycle
///
/// Handles registration, heartbeat, and unregistration of worker instances.
/// Both Standalone and Scalable configurations use heartbeat for state tracking,
/// but only Scalable performs timeout-based deletion.
pub struct WorkerInstanceRegistrar {
    instance_id: WorkerInstanceId,
    instance_data: WorkerInstanceData,
    repository: Arc<dyn WorkerInstanceRepository>,
    config: WorkerInstanceConfig,
    storage_type: StorageType,
    session: Option<WorkerInstanceSessionHandle>,
    running_jobs: RunningJobs,
    /// Set while a status collection runs. A collection stuck on a hung
    /// mount keeps its blocking thread after the timeout, so later
    /// heartbeats skip collecting instead of stranding one thread each.
    collecting_status: Arc<AtomicBool>,
}

impl WorkerInstanceRegistrar {
    pub fn new(
        instance_id: i64,
        ip_address: String,
        hostname: Option<String>,
        channels: Vec<(String, u32)>,
        repository: Arc<dyn WorkerInstanceRepository>,
        config: WorkerInstanceConfig,
        storage_type: StorageType,
    ) -> Self {
        let now = datetime::now_millis();

        let channel_configs: Vec<ChannelConfig> = channels
            .into_iter()
            .map(|(name, concurrency)| ChannelConfig { name, concurrency })
            .collect();

        Self {
            instance_id: WorkerInstanceId { value: instance_id },
            instance_data: WorkerInstanceData {
                ip_address,
                hostname,
                channels: channel_configs,
                registered_at: now,
                last_heartbeat: now,
                // This version is raised only by the recovery-aware registrar
                // after its atomic Registry protocol has been installed.
                rdb_status_index_recovery_version: 0,
                host_info: None,
                host_status: None,
            },
            repository,
            config,
            storage_type,
            session: None,
            running_jobs: RUNNING_JOBS.clone(),
            collecting_status: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_host_info(mut self, host_info: HostInfo) -> Self {
        self.instance_data.host_info = Some(host_info);
        self
    }

    /// Replaces the process-wide counter, so tests can count jobs of their own.
    #[cfg(test)]
    pub fn with_running_jobs(mut self, running_jobs: RunningJobs) -> Self {
        self.running_jobs = running_jobs;
        self
    }

    /// A status that cannot be collected in time is left out of the
    /// heartbeat instead of delaying it: a stuck mount must not make a live
    /// instance look dead.
    async fn host_status(&self) -> Option<HostStatus> {
        if self.collecting_status.swap(true, Ordering::AcqRel) {
            tracing::warn!("the previous host status collection has not finished; skipping");
            return None;
        }
        let running_jobs = self.running_jobs.count();
        let collecting = self.collecting_status.clone();
        let collect = tokio::task::spawn_blocking(move || {
            // Cleared on drop so that a panicking collection cannot stop
            // every later one.
            let _done = ClearOnDrop(collecting);
            collect_host_status(running_jobs)
        });
        match tokio::time::timeout(HOST_STATUS_TIMEOUT, collect).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(e)) => {
                tracing::warn!("failed to collect the host status: {e}");
                None
            }
            Err(_) => {
                tracing::warn!("the host status was not collected within {HOST_STATUS_TIMEOUT:?}");
                None
            }
        }
    }

    pub fn with_session(mut self, session: WorkerInstanceSessionHandle) -> Self {
        self.session = Some(session);
        self
    }

    pub fn with_rdb_status_recovery_protocol(mut self) -> Self {
        self.instance_data.rdb_status_index_recovery_version = 1;
        self
    }

    /// Register instance on startup
    pub async fn register(&self) -> Result<()> {
        if !self.config.enabled {
            tracing::info!("Worker instance registration is disabled");
            return Ok(());
        }

        let existed = self
            .repository
            .upsert(&self.instance_id, &self.instance_data)
            .await?;

        if existed && self.session.is_some() {
            anyhow::bail!(
                "worker instance ID collision: recovery-enabled registration must not reuse {}",
                self.instance_id.value
            );
        }

        if let Some(session) = &self.session {
            session.record_heartbeat_success();
        }

        tracing::info!(
            "Registered worker instance: id={}, ip={}, channels={:?}, storage_type={:?}",
            self.instance_id.value,
            self.instance_data.ip_address,
            self.instance_data.channels,
            self.storage_type
        );

        Ok(())
    }

    /// Start heartbeat loop (runs in both Standalone and Scalable)
    ///
    /// In Standalone: Updates last_heartbeat for freeze detection by external monitoring
    /// In Scalable: Updates last_heartbeat for active instance tracking
    pub async fn start_heartbeat_loop(
        self: Arc<Self>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        if !self.config.enabled {
            return Ok(());
        }

        let mut interval = interval(Duration::from_secs(self.config.heartbeat_interval_sec));
        let mut consecutive_failures = 0_u32;
        let mut first_failure_at = None;

        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let host_status = self.host_status().await;
                    let heartbeat = self
                        .repository
                        .update_heartbeat(&self.instance_id, host_status.as_ref());
                    let heartbeat_result = if should_timeout_heartbeat_request(self.session.is_some()) {
                        tokio::time::timeout(
                            Duration::from_secs(
                                self.config
                                    .rdb_status_recovery
                                    .heartbeat_request_timeout_sec,
                            ),
                            heartbeat,
                        ).await
                    } else {
                        Ok(heartbeat.await)
                    };
                    match heartbeat_result {
                        Ok(Ok(true)) => {
                            consecutive_failures = 0;
                            first_failure_at = None;
                            if let Some(session) = &self.session {
                                session.record_heartbeat_success();
                            }
                            tracing::debug!("Heartbeat updated: id={}", self.instance_id.value);
                        }
                        Ok(Ok(false)) => {
                            if let Some(session) = &self.session {
                                session.begin_isolation();
                                tracing::error!(
                                    "worker instance disappeared or was claimed for recovery; \
                                     old instance ID will not re-register"
                                );
                                break;
                            }
                            tracing::warn!("Instance not found, re-registering: id={}", self.instance_id.value);
                            if let Err(e) = self.register().await {
                                tracing::error!("Failed to re-register: {}", e);
                            }
                        }
                        Ok(Err(e)) => {
                            consecutive_failures += 1;
                            let started = first_failure_at.get_or_insert_with(std::time::Instant::now);
                            let should_isolate = consecutive_failures
                                >= self.config.rdb_status_recovery.heartbeat_failure_threshold
                                || started.elapsed()
                                    >= Duration::from_secs(
                                        self.config
                                            .rdb_status_recovery
                                            .heartbeat_failure_timeout_sec,
                                    );
                            if should_stop_heartbeat_loop(should_isolate, self.session.is_some())
                                && let Some(session) = &self.session
                            {
                                session.begin_isolation();
                                tracing::error!("Heartbeat update failed until isolation: {e}");
                                break;
                            }
                            if should_isolate {
                                tracing::error!(
                                    "Heartbeat update failed beyond recovery threshold; continuing without recovery session: {e}"
                                );
                            }
                            tracing::warn!("Heartbeat update failed ({consecutive_failures}): {e}");
                        }
                        Err(_) => {
                            consecutive_failures += 1;
                            let started = first_failure_at.get_or_insert_with(std::time::Instant::now);
                            let should_isolate = consecutive_failures
                                >= self.config.rdb_status_recovery.heartbeat_failure_threshold
                                || started.elapsed()
                                    >= Duration::from_secs(
                                        self.config
                                            .rdb_status_recovery
                                            .heartbeat_failure_timeout_sec,
                                    );
                            if should_stop_heartbeat_loop(should_isolate, self.session.is_some())
                                && let Some(session) = &self.session
                            {
                                session.begin_isolation();
                                tracing::error!("Heartbeat request timed out until isolation");
                                break;
                            }
                            if should_isolate {
                                tracing::error!(
                                    "Heartbeat request timed out beyond recovery threshold; continuing without recovery session"
                                );
                            }
                            tracing::warn!("Heartbeat request timed out ({consecutive_failures})");
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        tracing::info!("Heartbeat loop shutting down");
                        break;
                    }
                }
            }
        }

        Ok(())
    }

    /// Unregister instance on shutdown
    pub async fn unregister(&self) -> Result<()> {
        if !self.config.enabled {
            return Ok(());
        }

        match self.repository.delete(&self.instance_id).await {
            Ok(true) => {
                tracing::info!(
                    "Unregistered worker instance: id={}",
                    self.instance_id.value
                );
            }
            Ok(false) => {
                tracing::warn!(
                    "Worker instance was already removed: id={}",
                    self.instance_id.value
                );
            }
            Err(e) => {
                tracing::error!("Failed to unregister worker instance: {}", e);
            }
        }

        Ok(())
    }

    /// Get instance ID
    pub fn instance_id(&self) -> &WorkerInstanceId {
        &self.instance_id
    }

    /// Get storage type
    pub fn storage_type(&self) -> StorageType {
        self.storage_type
    }
}

fn should_stop_heartbeat_loop(
    recovery_threshold_reached: bool,
    has_recovery_session: bool,
) -> bool {
    recovery_threshold_reached && has_recovery_session
}

fn should_timeout_heartbeat_request(has_recovery_session: bool) -> bool {
    has_recovery_session
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra::infra::worker_instance::memory::MemoryWorkerInstanceRepository;
    use proto::jobworkerp::data::HostInfo;

    fn create_test_registrar() -> WorkerInstanceRegistrar {
        let repo = Arc::new(MemoryWorkerInstanceRepository::new());
        WorkerInstanceRegistrar::new(
            12345,
            "192.168.1.100".to_string(),
            Some("test-worker".to_string()),
            vec![("".to_string(), 4), ("priority".to_string(), 2)],
            repo,
            WorkerInstanceConfig::default(),
            StorageType::Standalone,
        )
    }

    #[test]
    fn only_recovery_enabled_workers_stop_after_heartbeat_failures() {
        assert!(should_stop_heartbeat_loop(true, true));
        assert!(!should_stop_heartbeat_loop(true, false));
        assert!(!should_stop_heartbeat_loop(false, true));
    }

    #[test]
    fn only_recovery_sessions_apply_a_heartbeat_request_timeout() {
        assert!(should_timeout_heartbeat_request(true));
        assert!(!should_timeout_heartbeat_request(false));
    }

    #[tokio::test]
    async fn test_register_and_unregister() {
        let registrar = create_test_registrar();

        // Register
        registrar.register().await.unwrap();

        // Verify registration
        let found = registrar
            .repository
            .find(&registrar.instance_id)
            .await
            .unwrap();
        assert!(found.is_some());

        // Unregister
        registrar.unregister().await.unwrap();

        // Verify unregistration
        let found = registrar
            .repository
            .find(&registrar.instance_id)
            .await
            .unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn host_info_is_registered_and_each_heartbeat_reports_the_host_status() {
        let repo = Arc::new(MemoryWorkerInstanceRepository::new());
        let running_jobs = RunningJobs::default();
        let _first = running_jobs.enter();
        let _second = running_jobs.enter();
        let registrar = Arc::new(
            WorkerInstanceRegistrar::new(
                24680,
                "192.168.1.100".to_string(),
                None,
                vec![],
                repo.clone(),
                WorkerInstanceConfig {
                    heartbeat_interval_sec: 1,
                    ..Default::default()
                },
                StorageType::Standalone,
            )
            .with_host_info(HostInfo {
                cpu_cores: 16,
                ..Default::default()
            })
            .with_running_jobs(running_jobs),
        );
        registrar.register().await.unwrap();
        let id = WorkerInstanceId { value: 24680 };
        let registered = repo.find(&id).await.unwrap().unwrap().data.unwrap();
        assert_eq!(registered.host_info.unwrap().cpu_cores, 16);
        assert_eq!(registered.host_status, None);

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let heartbeat = tokio::spawn(registrar.clone().start_heartbeat_loop(shutdown_rx));
        let status = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let data = repo.find(&id).await.unwrap().unwrap().data.unwrap();
                if let Some(status) = data.host_status {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a heartbeat reports the host status");
        shutdown_tx.send(true).unwrap();
        heartbeat.await.unwrap().unwrap();

        assert_eq!(status.running_jobs, 2);
        assert!(status.updated_at > 0);
        assert!(status.memory_available_bytes > 0);
    }

    #[tokio::test]
    async fn test_register_disabled() {
        let repo = Arc::new(MemoryWorkerInstanceRepository::new());
        let config = WorkerInstanceConfig {
            enabled: false,
            ..Default::default()
        };

        let registrar = WorkerInstanceRegistrar::new(
            12345,
            "192.168.1.100".to_string(),
            None,
            vec![],
            repo.clone(),
            config,
            StorageType::Standalone,
        );

        // Should not register when disabled
        registrar.register().await.unwrap();

        let found = repo.find(&WorkerInstanceId { value: 12345 }).await.unwrap();
        assert!(found.is_none());
    }

    #[tokio::test]
    async fn recovery_enabled_registration_rejects_an_existing_instance_id() {
        let repo = Arc::new(MemoryWorkerInstanceRepository::new());
        let config = WorkerInstanceConfig::default();
        let first = WorkerInstanceRegistrar::new(
            87654,
            "192.168.1.100".to_string(),
            None,
            vec![],
            repo.clone(),
            config.clone(),
            StorageType::Scalable,
        );
        first.register().await.unwrap();
        let second = WorkerInstanceRegistrar::new(
            87654,
            "192.168.1.101".to_string(),
            None,
            vec![],
            repo,
            config,
            StorageType::Scalable,
        )
        .with_session(WorkerInstanceSessionHandle::new(
            87654,
            Duration::from_secs(10),
            Duration::from_secs(1),
        ));
        assert!(second.register().await.is_err());
    }
}
