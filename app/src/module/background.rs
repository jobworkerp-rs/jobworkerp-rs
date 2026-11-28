//! The periodic tasks of the processes, started in this one place so that
//! what runs where can be read here.
//!
//! Front is a process serving an API without a worker: grpc-front, the MCP
//! servers and the AG-UI servers.
//!
//! | Task | Front | Worker | AllInOne |
//! |---|---|---|---|
//! | Expired worker instance cleanup and recovery of their jobs (`InstanceCleanupTask`, Scalable only) | yes | - | yes |
//! | Reaping of temp workers left behind by their jobs (`TempWorkerReaper`) | yes | - | yes |
//! | Removal of logically deleted job status index rows (`JobStatusCleanupTask`) | not started | not started | not started |
//!
//! Started elsewhere:
//! - The worker instance heartbeat, by `WorkerInstanceManager` (worker-main):
//!   it belongs to the worker session the dispatcher uses.
//! - Loops internal to one component (the dispatchers, the feed sweeper).

use super::AppModule;
use crate::app::worker::temp_reaper::TempWorkerReaper;
use crate::app::worker_instance::recovery::WorkerInstanceRecoveryCoordinator;
use crate::app::worker_instance::{InstanceCleanupTask, rdb_status_recovery_enabled};
use infra::infra::job::status::execution::RdbJobStatusExecutionRepository;
use infra::infra::worker_instance::redis::RedisWorkerInstanceRepository;
use infra::infra::worker_instance::{
    UseWorkerInstanceRepository, WorkerInstanceRecoveryRepository,
};
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::temp_worker_reap_config::TempWorkerReapConfig;
use jobworkerp_base::worker_instance_config::WorkerInstanceConfig;
use jobworkerp_base::{JOB_STATUS_CONFIG, TEMP_WORKER_REAP_CONFIG, WORKER_INSTANCE_CONFIG};
use rand::RngExt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// What a process is, as far as its periodic tasks go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessRole {
    Front,
    Worker,
    AllInOne,
}

/// Tasks that keep the shared storage tidy run where an API is served
/// (grpc-front, the MCP and AG-UI servers, all-in-one), so that every
/// deployment runs them. Every instance of such a process runs them; what they
/// do is safe to repeat.
fn maintains_shared_storage(role: ProcessRole) -> bool {
    matches!(role, ProcessRole::Front | ProcessRole::AllInOne)
}

/// The periodic tasks started for a process.
pub struct BackgroundTasks {
    handles: Vec<(&'static str, JoinHandle<()>)>,
}

impl BackgroundTasks {
    pub fn spawn(
        app_module: Arc<AppModule>,
        role: ProcessRole,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Self {
        Self::spawn_with(
            app_module,
            role,
            shutdown_rx,
            &TEMP_WORKER_REAP_CONFIG,
            &WORKER_INSTANCE_CONFIG,
        )
    }

    fn spawn_with(
        app_module: Arc<AppModule>,
        role: ProcessRole,
        shutdown_rx: watch::Receiver<bool>,
        reap_config: &TempWorkerReapConfig,
        instance_config: &WorkerInstanceConfig,
    ) -> Self {
        let mut tasks = Self { handles: vec![] };
        if !maintains_shared_storage(role) {
            return tasks;
        }
        if let Some(task) = instance_cleanup_task(&app_module, instance_config) {
            let task = Arc::new(task);
            let timeout_millis = instance_config.timeout_millis();
            tasks.spawn_periodically(
                INSTANCE_CLEANUP,
                Duration::from_secs(instance_config.cleanup_interval_sec),
                shutdown_rx.clone(),
                move || {
                    let task = task.clone();
                    async move { task.run_once(timeout_millis).await }
                },
            );
        }
        if reap_config.enabled() {
            let reaper = Arc::new(TempWorkerReaper::from_config(
                app_module.worker_app.clone(),
                app_module
                    .repositories
                    .rdb_module
                    .as_ref()
                    .map(|rdb| rdb.job_repository.clone()),
                app_module.job_processing_status_repository(),
                reap_config,
                instance_config,
            ));
            tasks.spawn_periodically(
                TEMP_WORKER_REAPING,
                reap_config.interval(),
                shutdown_rx,
                move || {
                    let reaper = reaper.clone();
                    async move {
                        let now = command_utils::util::datetime::now_millis();
                        if let Err(e) = reaper.reap_once(now).await {
                            tracing::warn!("failed to reap temp workers: {e:?}");
                        }
                    }
                },
            );
        }
        tasks
    }

    /// Run `tick` every `interval` until shutdown. The first tick waits a
    /// random part of the interval, so that the instances of a process
    /// started together do not all run their ticks at the same moment.
    fn spawn_periodically<F, Fut>(
        &mut self,
        name: &'static str,
        interval: Duration,
        shutdown_rx: watch::Receiver<bool>,
        tick: F,
    ) where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let initial_delay = random_delay_within(interval);
        let handle = tokio::spawn(run_periodically(
            name,
            initial_delay,
            interval,
            shutdown_rx,
            tick,
        ));
        self.handles.push((name, handle));
    }

    /// Start the tasks with a shutdown signal of their own, for a process
    /// that has none: stop them with [`OwnedBackgroundTasks::stop`].
    pub fn spawn_owned(app_module: Arc<AppModule>, role: ProcessRole) -> OwnedBackgroundTasks {
        let (shutdown, shutdown_rx) = watch::channel(false);
        OwnedBackgroundTasks {
            tasks: Self::spawn(app_module, role, shutdown_rx),
            shutdown,
        }
    }

    #[cfg(test)]
    fn names(&self) -> Vec<&'static str> {
        self.handles.iter().map(|(name, _)| *name).collect()
    }

    /// Wait for every task to stop (they stop on the shutdown signal).
    pub async fn join(self) {
        for (name, handle) in self.handles {
            if let Err(e) = handle.await {
                tracing::warn!("background task {name} ended abnormally: {e:?}");
            }
        }
    }
}

/// Background tasks holding their own shutdown signal.
pub struct OwnedBackgroundTasks {
    tasks: BackgroundTasks,
    shutdown: watch::Sender<bool>,
}

impl OwnedBackgroundTasks {
    /// Signal the tasks to stop and wait for them.
    pub async fn stop(self) {
        let _ = self.shutdown.send(true);
        self.tasks.join().await;
    }
}

const INSTANCE_CLEANUP: &str = "instance cleanup";
const TEMP_WORKER_REAPING: &str = "temp worker reaping";

/// None when the task has nothing to do here: in Standalone (one process,
/// nothing to clean up) or with the worker instance registry disabled.
fn instance_cleanup_task(
    app_module: &Arc<AppModule>,
    instance_config: &WorkerInstanceConfig,
) -> Option<InstanceCleanupTask> {
    let storage_type = app_module.config_module.storage_type();
    if storage_type == proto::jobworkerp::data::StorageType::Standalone {
        tracing::debug!("Standalone mode: skipping instance cleanup task");
        return None;
    }
    if !instance_config.enabled {
        tracing::info!("Worker instance registry disabled: skipping cleanup task");
        return None;
    }
    let recovery_coordinator =
        if rdb_status_recovery_enabled(instance_config, &JOB_STATUS_CONFIG, storage_type) {
            match (
                &app_module.repositories.redis_module,
                &app_module.repositories.rdb_module,
            ) {
                (Some(redis), Some(rdb)) => {
                    let registry: Arc<dyn WorkerInstanceRecoveryRepository> =
                        Arc::new(RedisWorkerInstanceRepository::new(redis.redis_pool));
                    Some(Arc::new(WorkerInstanceRecoveryCoordinator::new(
                        registry,
                        RdbJobStatusExecutionRepository::new(Arc::new(
                            rdb.job_repository.db_pool().clone(),
                        )),
                        app_module.clone(),
                    )))
                }
                _ => None,
            }
        } else {
            None
        };
    Some(InstanceCleanupTask::new(
        app_module.repositories.worker_instance_repository(),
        recovery_coordinator,
    ))
}

fn random_delay_within(interval: Duration) -> Duration {
    let millis = u64::try_from(interval.as_millis()).unwrap_or(u64::MAX);
    if millis == 0 {
        Duration::ZERO
    } else {
        Duration::from_millis(rand::rng().random_range(0..millis))
    }
}

async fn run_periodically<F, Fut>(
    name: &'static str,
    initial_delay: Duration,
    interval: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
    mut tick: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    if *shutdown_rx.borrow() {
        return;
    }
    tracing::info!(
        "starting background task {name}: interval={}s, initial delay={}ms",
        interval.as_secs(),
        initial_delay.as_millis()
    );
    let mut ticker =
        tokio::time::interval_at(tokio::time::Instant::now() + initial_delay, interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = ticker.tick() => tick().await,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    tracing::info!("background task {name} shutting down");
                    break;
                }
            }
        }
    }
}

/// Removes the job status index rows logically deleted longer ago than the
/// retention. Not started by any process (see the table above).
pub fn start_job_status_cleanup_task(
    app_module: &AppModule,
    shutdown_recv: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    use infra::infra::job::status::cleanup::JobStatusCleanupTask;

    // Only start cleanup task if RDB indexing is enabled
    if let Some(rdb_module) = app_module.repositories.rdb_module.as_ref()
        && let Some(index_repo) = &rdb_module.rdb_job_processing_status_index_repository
    {
        let config = &*JOB_STATUS_CONFIG;
        let task = JobStatusCleanupTask::new(Arc::clone(index_repo), config.cleanup_interval_hours);
        let handle = task.spawn(shutdown_recv);
        tracing::info!(
            cleanup_interval_hours = config.cleanup_interval_hours,
            retention_hours = config.retention_hours,
            "JobStatusCleanupTask started"
        );
        return Some(handle);
    }

    tracing::debug!("JobStatusCleanupTask not started (RDB indexing disabled)");
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn shared_storage_is_maintained_where_the_api_is_served() {
        assert!(maintains_shared_storage(ProcessRole::Front));
        assert!(maintains_shared_storage(ProcessRole::AllInOne));
        assert!(!maintains_shared_storage(ProcessRole::Worker));
    }

    #[test]
    fn the_initial_delay_stays_within_the_interval() {
        assert_eq!(random_delay_within(Duration::ZERO), Duration::ZERO);
        for _ in 0..100 {
            assert!(random_delay_within(Duration::from_millis(50)) < Duration::from_millis(50));
        }
    }

    #[tokio::test]
    async fn a_periodic_task_ticks_until_shutdown() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let ticks = Arc::new(AtomicUsize::new(0));
        let counted = ticks.clone();
        let handle = tokio::spawn(run_periodically(
            "test",
            Duration::ZERO,
            Duration::from_millis(10),
            shutdown_rx,
            move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            },
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .expect("stops on shutdown")
            .unwrap();
        let stopped_at = ticks.load(Ordering::SeqCst);
        assert!(stopped_at >= 2, "ticks={stopped_at}");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            stopped_at,
            "no tick after shutdown"
        );
    }

    #[tokio::test]
    async fn a_periodic_task_does_not_start_after_shutdown() {
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send(true).unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        let counted = ticks.clone();
        run_periodically(
            "test",
            Duration::ZERO,
            Duration::from_millis(10),
            shutdown_rx,
            move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await;
        assert_eq!(ticks.load(Ordering::SeqCst), 0);
    }

    fn instance_config(enabled: bool) -> WorkerInstanceConfig {
        WorkerInstanceConfig {
            enabled,
            ..Default::default()
        }
    }

    fn spawned(
        role: ProcessRole,
        reap_config: TempWorkerReapConfig,
        instance_config: WorkerInstanceConfig,
    ) -> Vec<&'static str> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = Arc::new(crate::module::test::create_hybrid_test_app().await.unwrap());
            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let tasks =
                BackgroundTasks::spawn_with(app, role, shutdown_rx, &reap_config, &instance_config);
            let names = tasks.names();
            // Fails when no task was started to receive it.
            let _ = shutdown_tx.send(true);
            tokio::time::timeout(Duration::from_secs(5), tasks.join())
                .await
                .expect("every task stops on shutdown");
            names
        })
    }

    #[test]
    fn each_role_starts_the_tasks_of_the_table() {
        let both = vec![INSTANCE_CLEANUP, TEMP_WORKER_REAPING];
        let spawned = |role| spawned(role, TempWorkerReapConfig::default(), instance_config(true));
        assert_eq!(spawned(ProcessRole::Front), both);
        assert_eq!(spawned(ProcessRole::AllInOne), both);
        assert!(spawned(ProcessRole::Worker).is_empty());
    }

    #[test]
    fn reaping_runs_without_the_worker_instance_registry() {
        assert_eq!(
            spawned(
                ProcessRole::Front,
                TempWorkerReapConfig::default(),
                instance_config(false)
            ),
            vec![TEMP_WORKER_REAPING]
        );
    }

    #[test]
    fn a_zero_interval_disables_reaping() {
        assert_eq!(
            spawned(
                ProcessRole::Front,
                TempWorkerReapConfig { interval_sec: 0 },
                instance_config(true)
            ),
            vec![INSTANCE_CLEANUP]
        );
    }

    // For a process without a shutdown signal of its own (the API servers).
    #[test]
    fn owned_tasks_stop_on_request() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = Arc::new(crate::module::test::create_hybrid_test_app().await.unwrap());
            let tasks = BackgroundTasks::spawn_owned(app, ProcessRole::Front);
            assert!(!tasks.tasks.names().is_empty());
            tokio::time::timeout(Duration::from_secs(5), tasks.stop())
                .await
                .expect("every task stops");
        })
    }

    #[test]
    fn standalone_starts_no_instance_cleanup() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let app = Arc::new(
                crate::module::test::create_rdb_chan_test_app(false, false)
                    .await
                    .unwrap(),
            );
            assert!(instance_cleanup_task(&app, &instance_config(true)).is_none());
        })
    }
}
