//! Installing plugins sent through the gRPC `PluginService`.

pub mod error;
pub mod header;
pub mod host_probe;
#[cfg(test)]
mod install_tests;
pub(crate) mod layout;
pub mod path;
pub mod receive;
#[cfg(test)]
mod restart_tests;
#[cfg(test)]
mod uninstall_tests;

use self::error::{PluginInstallError, PluginInstallErrorReason};
use self::header::InstallHeader;
use self::path::{InstallDir, InstalledLocation};
use crate::app::runner::RunnerApp;
use crate::app::runner::loading::same_plugin_file;
use crate::app::worker::WorkerApp;
use crate::module::AppModule;
use anyhow::{Context, Result, anyhow};
use bytes::Bytes;
use futures::Stream;
use infra::infra::function_set::rdb::FunctionSetRepository;
use infra::infra::function_set::rows::FunctionSetRow;
use infra::infra::module::rdb::RdbChanRepositoryModule;
use infra::infra::runner::rdb::RunnerRepository;
use infra::infra::runner::rows::RunnerRow;
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_runner::runner::factory::RunnerSpecFactory;
use jobworkerp_runner::runner::plugins::split_plugin_dirs;
use proto::jobworkerp::data::{
    InstalledPlugin, InstalledPluginState, PluginArtifact, PluginInstallUnavailableReason,
    RunnerId, RunnerType, StorageType, Worker,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;

/// Whether installing is available here: `T`, or why not.
pub type Availability<T> = Result<T, PluginInstallUnavailableReason>;

/// What [`PluginInstallApp::prepare`] checked and locked before the
/// `AppModule` existed, waiting for [`PluginInstallApp::start`].
#[derive(Debug)]
pub struct PreparedPluginInstall {
    dir: InstallDir,
    lock: File,
    max_bytes: u64,
}

struct SwitchTarget {
    row: RunnerRow,
    previous: Option<PluginArtifact>,
}

/// What [`PluginInstallApp::prepare_target`] decides before touching disk.
enum InstallTarget {
    Create,
    Switch(Box<SwitchTarget>),
}

/// What an install did.
#[derive(Clone, Debug, PartialEq)]
pub struct InstallOutcome {
    pub installed: InstalledPlugin,
    /// The file the runner used before, when an existing runner was switched.
    pub previous: Option<PluginArtifact>,
    /// Whether an existing runner was switched to the new file.
    pub updated: bool,
}

/// What an uninstall did.
#[derive(Clone, Debug, PartialEq)]
pub struct UninstallOutcome {
    /// The runner removed; `None` when only the plugin's files were left.
    pub removed_runner_id: Option<RunnerId>,
}

/// Installs plugins into `PLUGIN_INSTALL_DIR`, which it holds locked for the
/// life of the process.
pub struct PluginInstallApp {
    dir: InstallDir,
    lock: File,
    max_bytes: u64,
    receive_timeout: Duration,
    runner_app: Arc<dyn RunnerApp>,
    worker_app: Arc<dyn WorkerApp>,
    /// The repositories the runner app writes through, for what the runner
    /// app does not offer: rows whether loaded or not, and its runner
    /// factory, the loader that `create_plugin` and the runner lookups use.
    repositories: Arc<RdbChanRepositoryModule>,
    /// Installs commit one at a time.
    commit_lock: tokio::sync::Mutex<()>,
    /// Test points; always `None` outside tests.
    hooks: Option<Arc<dyn InstallHooks>>,
}

impl fmt::Debug for PluginInstallApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginInstallApp")
            .field("dir", &self.dir)
            .field("max_bytes", &self.max_bytes)
            .field("receive_timeout", &self.receive_timeout)
            .finish_non_exhaustive()
    }
}

/// Test points around the commit of an install, to make the database write
/// fail or another change happen at a given step.
#[async_trait::async_trait]
pub trait InstallHooks: Send + Sync {
    /// Before an existing runner's row is pointed at the new file.
    async fn before_update(&self, _runner_id: &RunnerId) -> Result<()> {
        Ok(())
    }
    /// After the row was pointed at the new file; an error here is handled
    /// as a failed write whose commit went through.
    async fn after_update(&self, _runner_id: &RunnerId) -> Result<()> {
        Ok(())
    }
    async fn commit_started(&self) {}
    async fn commit_finished(&self) {}
}

/// Test options of [`PreparedPluginInstallContext::start_with`].
#[cfg(any(test, feature = "test-utils"))]
#[derive(Default)]
pub struct InstallTestOptions {
    pub receive_timeout: Option<Duration>,
    pub hooks: Option<Arc<dyn InstallHooks>>,
}

impl PluginInstallApp {
    const LOCK_FILE: &str = ".lock";
    /// How long a client may send nothing before an install is dropped.
    pub const RECEIVE_TIMEOUT: Duration = Duration::from_secs(60);

    /// Checks the settings and takes the directory lock, unless installing
    /// is unavailable: disabled, or the Scalable configuration, where a
    /// runner created here would not reach the other worker processes.
    ///
    /// Runs before the `AppModule` is built, because building it scans
    /// `PLUGINS_RUNNER_DIR` and creates runner rows: an overlap found
    /// afterwards would already have left rows pointing into the install
    /// directory.
    fn prepare(
        config: &PluginInstallConfig,
        plugins_runner_dir: &str,
        storage_type: StorageType,
        auth_token_set: bool,
    ) -> Result<Availability<PreparedPluginInstall>> {
        if !config.enabled {
            return Ok(Err(PluginInstallUnavailableReason::Disabled));
        }
        if storage_type == StorageType::Scalable {
            tracing::warn!(
                "PLUGIN_INSTALL_ENABLED is ignored in the Scalable configuration: \
                 an installed runner would not reach the other worker processes"
            );
            return Ok(Err(PluginInstallUnavailableReason::Scalable));
        }
        let raw_dir = config
            .dir
            .as_deref()
            .ok_or_else(|| anyhow!("PLUGIN_INSTALL_ENABLED needs PLUGIN_INSTALL_DIR"))?;
        if !raw_dir.is_absolute() {
            return Err(anyhow!(
                "PLUGIN_INSTALL_DIR must be an absolute path: {}",
                raw_dir.display()
            ));
        }
        if !raw_dir.is_dir() {
            return Err(anyhow!(
                "PLUGIN_INSTALL_DIR is not an existing directory: {}",
                raw_dir.display()
            ));
        }
        let dir = InstallDir::resolve(raw_dir);
        Self::ensure_no_overlap(&dir, plugins_runner_dir)?;
        if !auth_token_set {
            tracing::warn!(
                "PLUGIN_INSTALL_ENABLED without AUTH_TOKEN: anyone who can reach the gRPC \
                 port can install plugins, which run arbitrary code"
            );
        }
        let lock = Self::lock(dir.path())?;
        Ok(Ok(PreparedPluginInstall {
            dir,
            lock,
            max_bytes: config.max_bytes,
        }))
    }

    /// The directory scan of `PLUGINS_RUNNER_DIR` would register what is
    /// installed here under the plugins' own names, beside the runners
    /// this directory's files belong to. An entry outside is fine: the scan
    /// does not look into subdirectories.
    fn ensure_no_overlap(dir: &InstallDir, plugins_runner_dir: &str) -> Result<()> {
        // An empty entry is skipped, as the scan's `read_dir("")` fails.
        // `contains` follows symlinks, as the scan's `read_dir` does.
        for entry in split_plugin_dirs(plugins_runner_dir).filter(|e| !e.is_empty()) {
            if dir.contains(Path::new(entry)) {
                return Err(anyhow!(
                    "PLUGINS_RUNNER_DIR entry {entry} is PLUGIN_INSTALL_DIR ({}) or inside it",
                    dir.path().display()
                ));
            }
        }
        Ok(())
    }

    /// The lock keeps a second process from using the directory: each one
    /// deletes the files no runner row of its own points to.
    fn lock(dir: &Path) -> Result<File> {
        let path = dir.join(Self::LOCK_FILE);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => Err(anyhow!(
                "PLUGIN_INSTALL_DIR {} is in use by another process",
                dir.display()
            )),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("cannot lock {}", path.display()))
            }
        }
    }

    /// Finishes the startup after the runners were loaded: builds the app
    /// and removes what an earlier process left in the directory.
    async fn start(
        prepared: PreparedPluginInstall,
        app_module: &Arc<AppModule>,
        receive_timeout: Duration,
        hooks: Option<Arc<dyn InstallHooks>>,
    ) -> Result<Arc<Self>> {
        let app = Self::build(prepared, app_module, receive_timeout, hooks)?;
        app.clean_up_at_startup().await;
        Ok(app)
    }

    /// Removes what a process stopped mid-way left: temporary entries, and
    /// the versions no runner row points to (a version update stopped before
    /// or after its row was written). A failure only warns, as the next
    /// commit or startup tries again.
    async fn clean_up_at_startup(&self) {
        let _commit = self.commit_lock.lock().await;
        let root = self.dir().to_path_buf();
        let temporary = tokio::task::spawn_blocking(move || layout::remove_temporary(&root)).await;
        if let Err(e) = temporary.map_err(anyhow::Error::from).and_then(|r| r) {
            tracing::warn!("cannot remove temporary install files: {e:#}");
        }
        if let Err(e) = self.remove_unreferenced().await {
            tracing::warn!("cannot remove unused installed plugin files: {e:#}");
        }
    }

    fn build(
        prepared: PreparedPluginInstall,
        app_module: &Arc<AppModule>,
        receive_timeout: Duration,
        hooks: Option<Arc<dyn InstallHooks>>,
    ) -> Result<Arc<Self>> {
        // Standalone, as `prepare` refused the Scalable configuration.
        let repositories = app_module
            .repositories
            .rdb_module
            .clone()
            .ok_or_else(|| anyhow!("plugin install needs the RDB repositories"))?;
        Ok(Arc::new(Self {
            dir: prepared.dir,
            lock: prepared.lock,
            max_bytes: prepared.max_bytes,
            receive_timeout,
            runner_app: app_module.runner_app.clone(),
            worker_app: app_module.worker_app.clone(),
            repositories,
            commit_lock: tokio::sync::Mutex::new(()),
            hooks,
        }))
    }

    pub fn dir(&self) -> &Path {
        self.dir.path()
    }

    pub fn receive_timeout(&self) -> Duration {
        self.receive_timeout
    }

    /// Free space of the install directory's file system.
    pub fn free_bytes(&self) -> Option<u64> {
        // The held lock file is in the directory, so no path lookup is needed.
        let stat = nix::sys::statvfs::fstatvfs(&self.lock).ok()?;
        // The field types differ by platform (u32 on Apple), hence the casts.
        #[allow(clippy::unnecessary_cast)]
        let (blocks, block_size) = (stat.blocks_available() as u64, stat.fragment_size() as u64);
        Some(blocks.saturating_mul(block_size))
    }

    /// Installs the file of `header`, sent in `chunks`: creates the plugin's
    /// runner, or switches its existing runner to the file, keeping the
    /// runner id.
    pub async fn install<S>(
        self: &Arc<Self>,
        header: InstallHeader,
        chunks: S,
    ) -> Result<InstallOutcome>
    where
        S: Stream<Item = Result<Bytes>> + Send,
    {
        header.validate()?;
        self.ensure_room(header.artifact.size)?;
        let received = receive::receive(self.dir(), &header, chunks, self.receive_timeout).await?;
        self.committed(move |this| async move { this.commit(header, received).await })
            .await
    }

    /// Removes the plugin's runner and its files. A runner that workers or
    /// function sets use stays unless `force`; they then keep pointing to a
    /// runner that is gone, as after `RunnerService.Delete`.
    pub async fn uninstall(
        self: &Arc<Self>,
        plugin_id: String,
        force: bool,
    ) -> Result<UninstallOutcome> {
        // Nothing can be installed under such an id; its spelling must not
        // reach the file system.
        if !header::is_plugin_id(&plugin_id) {
            return Err(plugin_not_found(&plugin_id));
        }
        self.committed(move |this| async move { this.uninstall_locked(&plugin_id, force).await })
            .await
    }

    /// Runs `change` of the install directory, the database and the loader
    /// one at a time, between the commit hooks, in a task of its own: tonic
    /// drops a handler's future when its client disconnects, which would
    /// leave the three disagreeing.
    async fn committed<T, F>(
        self: &Arc<Self>,
        change: impl FnOnce(Arc<Self>) -> F + Send + 'static,
    ) -> Result<T>
    where
        F: Future<Output = Result<T>> + Send + 'static,
        T: Send + 'static,
    {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let _commit = this.commit_lock.lock().await;
            if let Some(hooks) = &this.hooks {
                hooks.commit_started().await;
            }
            let result = change(Arc::clone(&this)).await;
            if let Some(hooks) = &this.hooks {
                hooks.commit_finished().await;
            }
            result
        })
        .await?
    }

    async fn uninstall_locked(&self, plugin_id: &str, force: bool) -> Result<UninstallOutcome> {
        let rows = self.rows_of(plugin_id).await?;
        let removed_runner_id = match rows.as_slice() {
            [] if layout::has_plugin_dir(self.dir(), plugin_id) => None,
            [] => return Err(plugin_not_found(plugin_id)),
            [row] => self.remove_runner(row, force).await?,
            rows => return Err(ambiguous_runner(plugin_id, rows)),
        };
        let root = self.dir().to_path_buf();
        let plugin_id = plugin_id.to_string();
        tokio::task::spawn_blocking(move || layout::remove_plugin_dir(&root, &plugin_id)).await??;
        Ok(UninstallOutcome { removed_runner_id })
    }

    /// Deletes the plugin's runner `row`, unless in use and not `force`;
    /// its id, or `None` when it was deleted meanwhile.
    async fn remove_runner(&self, row: &RunnerRow, force: bool) -> Result<Option<RunnerId>> {
        let id = RunnerId { value: row.id };
        if !force {
            let workers = self.worker_app.find_list_of_runner(&id).await?;
            let repository = &self.repositories.function_set_repository;
            let function_sets = repository
                .find_row_list_by_runner_id_tx(repository.db_pool(), &id)
                .await?;
            if !workers.is_empty() || !function_sets.is_empty() {
                return Err(in_use(row, &workers, &function_sets));
            }
        }
        let deleted = self
            .worker_app
            .delete_runner_releasing_static_workers(&id)
            .await?;
        Ok(deleted.then_some(id))
    }

    fn ensure_room(&self, size: u64) -> Result<()> {
        if size > self.max_bytes {
            return Err(PluginInstallError::new(
                PluginInstallErrorReason::TooLarge,
                format!(
                    "the plugin's {size} bytes exceed PLUGIN_INSTALL_MAX_BYTES ({})",
                    self.max_bytes
                ),
            )
            .into());
        }
        if let Some(free) = self.free_bytes()
            && size > free
        {
            return Err(PluginInstallError::new(
                PluginInstallErrorReason::NoSpace,
                format!("the plugin's {size} bytes exceed the {free} bytes free"),
            )
            .into());
        }
        Ok(())
    }

    async fn commit(
        &self,
        header: InstallHeader,
        received: NamedTempFile,
    ) -> Result<InstallOutcome> {
        let result = self.commit_locked(&header, received).await;
        // Whatever happened, by the rows as they are now: a failure can
        // still leave a row pointing at the new file, so "remove what was
        // placed" would be wrong.
        if let Err(e) = self.remove_unreferenced().await {
            tracing::warn!("cannot remove unused installed plugin files: {e:#}");
        }
        result
    }

    async fn commit_locked(
        &self,
        header: &InstallHeader,
        received: NamedTempFile,
    ) -> Result<InstallOutcome> {
        let location = InstalledLocation {
            plugin_id: header.plugin_id.clone(),
            sha16: header.sha16().to_string(),
        };
        let expected_library =
            layout::version_dir(self.dir(), &location).join(&header.artifact.file_name);
        let expected_definition = expected_library
            .to_str()
            .ok_or_else(|| anyhow!("{} is not UTF-8", expected_library.display()))?;
        // Check runner state and capture `previous` before touching disk, so a
        // refused install cannot alter an existing directory and `previous`
        // reflects what was installed before this call.
        let target = self.prepare_target(header, expected_definition).await?;

        let root = self.dir().to_path_buf();
        let placing = header.clone();
        let library =
            tokio::task::spawn_blocking(move || layout::place(&root, &placing, received)).await??;
        let definition = library
            .to_str()
            .ok_or_else(|| anyhow!("{} is not UTF-8", library.display()))?;
        let (runner_id, previous, updated) = match target {
            InstallTarget::Create => (self.create_runner(header, definition).await?, None, false),
            InstallTarget::Switch(switch) => {
                self.switch_runner(header, &switch.row, definition, switch.previous)
                    .await?
            }
        };
        // Only now, so that the labels of a refused install do not replace
        // those of the file the runner uses.
        let artifact = PluginArtifact {
            installed_at: command_utils::util::datetime::now_millis(),
            ..header.artifact.clone()
        };
        let root = self.dir().to_path_buf();
        let recorded = artifact.clone();
        tokio::task::spawn_blocking(move || {
            layout::write_install_json(&root, &location, &recorded)
        })
        .await??;
        Ok(InstallOutcome {
            installed: InstalledPlugin {
                plugin_id: header.plugin_id.clone(),
                runner_id: Some(runner_id),
                runner_name: header.runner_name.clone(),
                state: InstalledPluginState::Loaded as i32,
                artifact: Some(artifact),
                loaded_path: None,
            },
            previous,
            updated,
        })
    }

    async fn prepare_target(
        &self,
        header: &InstallHeader,
        expected_definition: &str,
    ) -> Result<InstallTarget> {
        let mut rows = self.rows_of(&header.plugin_id).await?;
        match rows.len() {
            0 => {
                let repository = &self.repositories.runner_repository;
                // A row without a loaded file is not found by the name lookups.
                if repository
                    .find_row_by_name_tx(repository.db_pool(), &header.runner_name)
                    .await?
                    .is_some()
                    || self
                        .factory()
                        .plugin_registration(&header.runner_name)
                        .await
                        .is_some()
                {
                    return Err(name_taken(header));
                }
                Ok(InstallTarget::Create)
            }
            1 => {
                let row = rows.pop().expect("checked length is 1");
                if row.name != header.runner_name {
                    return Err(PluginInstallError::new(
                        PluginInstallErrorReason::RunnerNameChanged,
                        format!(
                            "plugin {} runs as runner {}, not {}",
                            header.plugin_id, row.name, header.runner_name
                        ),
                    )
                    .into());
                }
                // Read before `layout::place` and cleanup may alter or remove
                // the previous version's directory.
                let previous = match self.dir.installed_location(&row.definition) {
                    Some(location) if row.definition != expected_definition => {
                        self.recorded_artifact(location).await
                    }
                    _ => None,
                };
                Ok(InstallTarget::Switch(Box::new(SwitchTarget {
                    row,
                    previous,
                })))
            }
            _ => Err(ambiguous_runner(&header.plugin_id, &rows)),
        }
    }

    async fn create_runner(&self, header: &InstallHeader, definition: &str) -> Result<RunnerId> {
        self.runner_app
            .create_installed_plugin_runner(&header.runner_name, &header.description, definition)
            .await
            .map_err(|e| match e.downcast_ref::<JobWorkerError>() {
                // The name is loaded without a row (or a row appeared meanwhile).
                Some(JobWorkerError::AlreadyExists(_)) => name_taken(header),
                Some(JobWorkerError::DBError(_) | JobWorkerError::GenerateIdError(_)) => e,
                _ => load_failed(e),
            })
    }

    /// Switches the plugin's runner `row` to `definition`, or repairs it.
    async fn switch_runner(
        &self,
        header: &InstallHeader,
        row: &RunnerRow,
        definition: &str,
        previous: Option<PluginArtifact>,
    ) -> Result<(RunnerId, Option<PluginArtifact>, bool)> {
        let id = RunnerId { value: row.id };
        let new_file = Path::new(definition);
        let factory = self.factory();
        let loaded = factory
            .plugin_registration(&row.name)
            .await
            .is_some_and(|r| same_plugin_file(&r.path, new_file));
        if row.definition == definition && row.description == header.description && loaded {
            // A retry of what is in place.
            return Ok((id, None, false));
        }
        let updated = row.definition != definition;
        // Loaded first, so that a crash while loading leaves the row on the
        // old file instead of one that crashes every start.
        let (_, snapshot) = factory
            .plugins
            .replace_plugin(&row.name, new_file)
            .await
            .map_err(load_failed)?;
        let switched = match self.point_row_at(&id, header, definition).await {
            Err(e) => {
                self.recover_from_failed_write(
                    &id,
                    &row.name,
                    new_file,
                    &header.description,
                    snapshot,
                    e,
                )
                .await
            }
            written => written,
        };
        // Also after a rollback: lookups and static pools may have picked up
        // the new version while it was loaded.
        self.runner_app.clear_runner_cache(&id).await;
        // Static workers keep instances of the old version until told.
        self.worker_app.release_static_workers_of(&id).await;
        switched.map(|()| (id, previous, updated))
    }

    /// Points the row at the new file; an error when no PLUGIN row matched.
    async fn point_row_at(
        &self,
        id: &RunnerId,
        header: &InstallHeader,
        definition: &str,
    ) -> Result<()> {
        if let Some(hooks) = &self.hooks {
            hooks.before_update(id).await?;
        }
        let matched = self
            .runner_app
            .update_plugin_runner_definition(id, &header.description, definition)
            .await?;
        if !matched {
            return Err(anyhow!("runner {} is gone", id.value));
        }
        if let Some(hooks) = &self.hooks {
            hooks.after_update(id).await?;
        }
        Ok(())
    }

    /// After the row write failed, the row tells what happened: written
    /// anyway (the connection broke after the commit), still on the old
    /// file, or deleted meanwhile. Ok only in the first case.
    async fn recover_from_failed_write(
        &self,
        id: &RunnerId,
        name: &str,
        new_file: &Path,
        expected_description: &str,
        snapshot: Option<jobworkerp_runner::runner::plugins::PluginRegistration>,
        write_error: anyhow::Error,
    ) -> Result<()> {
        let repository = &self.repositories.runner_repository;
        let row = repository.find_row_tx(repository.db_pool(), id).await;
        let restore_to = match row {
            Ok(Some(row))
                if Path::new(&row.definition) == new_file
                    && row.description == expected_description =>
            {
                return Ok(());
            }
            // Deleted (`RunnerService.Delete` is not serialized with this):
            // its removal unloaded the name, so restoring the old
            // registration would leave a name without a row.
            Ok(None) => None,
            // On the old file, or unknown: back to what was loaded before.
            _ => snapshot,
        };
        self.factory()
            .restore_plugin_registration(name, new_file, restore_to)
            .await;
        Err(write_error.context(format!(
            "cannot point runner {} at {}; the previous plugin was restored",
            id.value,
            new_file.display()
        )))
    }

    /// One entry per installed plugin: each runner of a plugin (more than
    /// one only when ambiguous), or its files when no runner uses them.
    pub async fn find_installed_list(&self) -> Result<Vec<InstalledPlugin>> {
        let mut runners: BTreeMap<String, Vec<(InstalledLocation, RunnerRow)>> = BTreeMap::new();
        for row in self.plugin_rows().await? {
            if let Some(location) = self.dir.installed_location(&row.definition) {
                runners
                    .entry(location.plugin_id.clone())
                    .or_default()
                    .push((location, row));
            }
        }
        let root = self.dir().to_path_buf();
        let on_disk = tokio::task::spawn_blocking(move || layout::installed(&root)).await??;
        let plugin_ids: BTreeSet<&String> = runners
            .keys()
            .chain(
                on_disk
                    .iter()
                    .filter(|(_, v)| !v.is_empty())
                    .map(|(id, _)| id),
            )
            .collect();
        let mut list = Vec::new();
        for plugin_id in plugin_ids {
            match runners.get(plugin_id) {
                Some(rows) => {
                    for (location, row) in rows {
                        list.push(self.installed_runner(location, row).await);
                    }
                }
                None => list.push(self.files_only(plugin_id, &on_disk[plugin_id]).await),
            }
        }
        Ok(list)
    }

    async fn installed_runner(
        &self,
        location: &InstalledLocation,
        row: &RunnerRow,
    ) -> InstalledPlugin {
        let (state, loaded_path) = match self.factory().plugin_registration(&row.name).await {
            None => (InstalledPluginState::NotLoaded, None),
            Some(r) if same_plugin_file(&r.path, Path::new(&row.definition)) => {
                (InstalledPluginState::Loaded, None)
            }
            Some(r) => (
                InstalledPluginState::LoadedFromOtherPath,
                Some(r.path.display().to_string()),
            ),
        };
        InstalledPlugin {
            plugin_id: location.plugin_id.clone(),
            runner_id: Some(RunnerId { value: row.id }),
            runner_name: row.name.clone(),
            state: state as i32,
            artifact: self.recorded_artifact(location.clone()).await,
            loaded_path,
        }
    }

    async fn files_only(&self, plugin_id: &str, versions: &[String]) -> InstalledPlugin {
        let artifact = futures::future::join_all(versions.iter().map(|sha16| {
            self.recorded_artifact(InstalledLocation {
                plugin_id: plugin_id.to_string(),
                sha16: sha16.clone(),
            })
        }))
        .await
        .into_iter()
        .flatten()
        .max_by_key(|a| a.installed_at);
        InstalledPlugin {
            plugin_id: plugin_id.to_string(),
            runner_id: None,
            runner_name: String::new(),
            state: InstalledPluginState::FilesOnly as i32,
            artifact,
            loaded_path: None,
        }
    }

    /// The `install.json` of `location`, read off the async threads.
    async fn recorded_artifact(&self, location: InstalledLocation) -> Option<PluginArtifact> {
        let root = self.dir().to_path_buf();
        tokio::task::spawn_blocking(move || layout::read_install_json(&root, &location))
            .await
            .ok()
            .flatten()
    }

    /// Removes the installed files no runner row points to.
    async fn remove_unreferenced(&self) -> Result<()> {
        let referenced: HashSet<InstalledLocation> = self
            .plugin_rows()
            .await?
            .iter()
            .filter_map(|row| self.dir.installed_location(&row.definition))
            .collect();
        let root = self.dir().to_path_buf();
        tokio::task::spawn_blocking(move || layout::remove_unreferenced(&root, &referenced)).await?
    }

    /// The PLUGIN rows of `plugin_id`'s installed files: more than one only
    /// when ambiguous.
    async fn rows_of(&self, plugin_id: &str) -> Result<Vec<RunnerRow>> {
        Ok(self
            .plugin_rows()
            .await?
            .into_iter()
            .filter(|row| {
                self.dir
                    .installed_location(&row.definition)
                    .is_some_and(|l| l.plugin_id == plugin_id)
            })
            .collect())
    }

    /// Every PLUGIN row, loaded or not.
    async fn plugin_rows(&self) -> Result<Vec<RunnerRow>> {
        let repository = &self.repositories.runner_repository;
        Ok(repository
            .find_row_list_tx(repository.db_pool(), true, None, None)
            .await?
            .into_iter()
            .filter(|row| row.r#type == RunnerType::Plugin as i32)
            .collect())
    }

    fn factory(&self) -> &RunnerSpecFactory {
        &self.repositories.runner_repository.runner_factory
    }
}

fn name_taken(header: &InstallHeader) -> anyhow::Error {
    PluginInstallError::new(
        PluginInstallErrorReason::RunnerNameTaken,
        format!(
            "runner name {} is used by another runner",
            header.runner_name
        ),
    )
    .into()
}

fn load_failed(error: anyhow::Error) -> anyhow::Error {
    PluginInstallError::new(
        PluginInstallErrorReason::LoadFailed,
        format!("cannot load the plugin: {error:#}"),
    )
    .into()
}

fn plugin_not_found(plugin_id: &str) -> anyhow::Error {
    PluginInstallError::new(
        PluginInstallErrorReason::PluginNotFound,
        format!("plugin {plugin_id:?} is not installed"),
    )
    .into()
}

fn ambiguous_runner(plugin_id: &str, rows: &[RunnerRow]) -> anyhow::Error {
    let ids: Vec<String> = rows.iter().map(|r| r.id.to_string()).collect();
    PluginInstallError::new(
        PluginInstallErrorReason::AmbiguousRunner,
        format!(
            "runners {} all use files of plugin {plugin_id}",
            ids.join(", ")
        ),
    )
    .into()
}

/// How many names of each kind `IN_USE` carries: the details travel in the
/// response trailers, whose size clients limit.
const IN_USE_NAMES_MAX: usize = 20;

/// The names go as JSON arrays, as names may contain commas.
fn in_use(row: &RunnerRow, workers: &[Worker], function_sets: &[FunctionSetRow]) -> anyhow::Error {
    fn names<'a>(names: impl Iterator<Item = &'a String>) -> String {
        let names: Vec<_> = names.take(IN_USE_NAMES_MAX).collect();
        serde_json::to_string(&names).unwrap_or_default()
    }
    PluginInstallError::new(
        PluginInstallErrorReason::InUse,
        format!(
            "runner {} is used by {} worker(s) and {} function set(s); \
             uninstall with force to remove it anyway",
            row.name,
            workers.len(),
            function_sets.len()
        ),
    )
    .with_metadata(
        "workers",
        names(
            workers
                .iter()
                .filter_map(|w| w.data.as_ref().map(|d| &d.name)),
        ),
    )
    .with_metadata("worker_count", workers.len().to_string())
    .with_metadata(
        "function_sets",
        names(function_sets.iter().map(|s| &s.name)),
    )
    .with_metadata("function_set_count", function_sets.len().to_string())
    .into()
}

/// What the gRPC `PluginService` serves from, whether or not installing is
/// available.
#[derive(Clone, Debug)]
pub struct PluginInstallContext {
    config: PluginInstallConfig,
    app: Availability<Arc<PluginInstallApp>>,
}

impl PluginInstallContext {
    pub fn new(config: PluginInstallConfig, app: Availability<Arc<PluginInstallApp>>) -> Self {
        Self { config, app }
    }

    pub fn config(&self) -> &PluginInstallConfig {
        &self.config
    }

    pub fn app(&self) -> Option<&Arc<PluginInstallApp>> {
        self.app.as_ref().ok()
    }

    /// The installer, or why installing is not available.
    pub fn availability(&self) -> Availability<&Arc<PluginInstallApp>> {
        self.app.as_ref().map_err(|reason| *reason)
    }

    /// Why installing is not available, or `None` when it is.
    pub fn unavailable_reason(&self) -> Option<PluginInstallUnavailableReason> {
        self.app.as_ref().err().copied()
    }

    /// The startup checks of installing (see [`PluginInstallApp::prepare`]),
    /// before the `AppModule` is built.
    pub fn prepare(
        config: PluginInstallConfig,
        plugins_runner_dir: &str,
        storage_type: StorageType,
        auth_token_set: bool,
    ) -> Result<PreparedPluginInstallContext> {
        let prepared =
            PluginInstallApp::prepare(&config, plugins_runner_dir, storage_type, auth_token_set)?;
        Ok(PreparedPluginInstallContext { config, prepared })
    }

    /// [`Self::prepare`] with the settings of the environment.
    pub fn prepare_from_env() -> Result<PreparedPluginInstallContext> {
        // An empty token is accepted by the interceptor, but guards nothing.
        let auth_token_set =
            jobworkerp_base::auth_token_from_env().is_some_and(|token| !token.is_empty());
        Self::prepare(
            PluginInstallConfig::from_env()?,
            &crate::module::plugins_runner_dir_from_env(),
            crate::module::load_storage_config().r#type,
            auth_token_set,
        )
    }
}

/// A [`PluginInstallContext`] waiting for the `AppModule`.
#[derive(Debug)]
pub struct PreparedPluginInstallContext {
    config: PluginInstallConfig,
    prepared: Availability<PreparedPluginInstall>,
}

impl PreparedPluginInstallContext {
    /// Call after the `AppModule`'s startup (`on_start_*`), which loads the
    /// runner rows the startup cleanup goes by.
    pub async fn start(self, app_module: &Arc<AppModule>) -> Result<PluginInstallContext> {
        self.start_app(app_module, PluginInstallApp::RECEIVE_TIMEOUT, None)
            .await
    }

    /// [`Self::start`] with test points and a shorter receive timeout.
    #[cfg(any(test, feature = "test-utils"))]
    pub async fn start_with(
        self,
        app_module: &Arc<AppModule>,
        options: InstallTestOptions,
    ) -> Result<PluginInstallContext> {
        let timeout = options
            .receive_timeout
            .unwrap_or(PluginInstallApp::RECEIVE_TIMEOUT);
        self.start_app(app_module, timeout, options.hooks).await
    }

    async fn start_app(
        self,
        app_module: &Arc<AppModule>,
        receive_timeout: Duration,
        hooks: Option<Arc<dyn InstallHooks>>,
    ) -> Result<PluginInstallContext> {
        let app = match self.prepared {
            Ok(prepared) => {
                Ok(PluginInstallApp::start(prepared, app_module, receive_timeout, hooks).await?)
            }
            Err(reason) => Err(reason),
        };
        Ok(PluginInstallContext::new(self.config, app))
    }
}

/// Helpers for the tests of crates that install plugins through the app.
#[cfg(any(test, feature = "test-utils"))]
pub mod test {
    use super::*;
    use crate::module::test::{create_plugin_install_test_app, rebuild_plugin_install_test_app};
    use jobworkerp_runner::runner::test_common::temp_dir_beside_built_plugins;
    use tempfile::TempDir;

    /// What the test apps pass as `PLUGINS_RUNNER_DIR` to the startup checks;
    /// the runner app scans the built plugins.
    const PLUGINS_RUNNER_DIR: &str = "/no/such/plugins";

    /// An app built for installing plugins, with installing enabled on its
    /// own directory.
    pub struct InstallTestApp {
        pub app_module: Arc<AppModule>,
        pub context: PluginInstallContext,
        /// Beside the built plugins rather than in /tmp, which may be mounted
        /// noexec. Last, so that it is removed after the context's lock.
        pub dir: TempDir,
    }

    impl InstallTestApp {
        pub fn installer(&self) -> &Arc<PluginInstallApp> {
            self.context.app().expect("installing is available")
        }

        /// Builds the app again on the rows and the directory as they are,
        /// in the order of a process's startup: the directory lock, the
        /// runners (the plugin scan and the rows), then the installer with
        /// its startup cleanup. The library cache is the process's, so no
        /// library is opened again.
        pub async fn restart(self, options: InstallTestOptions) -> Result<Self> {
            let Self {
                app_module,
                context,
                dir,
            } = self;
            if let Some(installer) = context.app() {
                let held = Arc::strong_count(installer);
                if held > 1 {
                    return Err(anyhow!(
                        "the installer is held {} more time(s); drop those before restarting, \
                         or the directory stays locked",
                        held - 1
                    ));
                }
            }
            let config = context.config().clone();
            drop(context);
            drop(app_module);
            let prepared = PluginInstallContext::prepare(
                config,
                PLUGINS_RUNNER_DIR,
                StorageType::Standalone,
                true,
            )?;
            let app_module = Arc::new(
                rebuild_plugin_install_test_app(Some(InstallDir::resolve(dir.path()))).await?,
            );
            app_module.on_start_front().await?;
            let context = prepared.start_with(&app_module, options).await?;
            Ok(Self {
                app_module,
                context,
                dir,
            })
        }
    }

    /// `config` with installing enabled on a new directory.
    pub async fn start_install_test_app(
        config: PluginInstallConfig,
        options: InstallTestOptions,
    ) -> Result<InstallTestApp> {
        let dir = temp_dir_beside_built_plugins();
        let config = PluginInstallConfig {
            enabled: true,
            dir: Some(dir.path().to_path_buf()),
            ..config
        };
        let prepared = PluginInstallContext::prepare(
            config,
            PLUGINS_RUNNER_DIR,
            StorageType::Standalone,
            true,
        )?;
        let app_module =
            Arc::new(create_plugin_install_test_app(Some(InstallDir::resolve(dir.path()))).await?);
        let context = prepared.start_with(&app_module, options).await?;
        Ok(InstallTestApp {
            app_module,
            context,
            dir,
        })
    }

    /// The artifact of `bytes` as a client would describe it; `file_stem`
    /// gets the host's library extension.
    pub fn artifact_for(bytes: &[u8], version: &str, file_stem: &str) -> PluginArtifact {
        PluginArtifact {
            version: version.to_string(),
            variant: "cpu".to_string(),
            file_name: format!("{file_stem}{}", std::env::consts::DLL_SUFFIX),
            size: bytes.len() as u64,
            sha256: receive::sha256_hex(bytes).expect("hashing bytes in memory"),
            installed_at: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn enabled_config(dir: &Path) -> PluginInstallConfig {
        PluginInstallConfig {
            enabled: true,
            dir: Some(dir.to_path_buf()),
            ..PluginInstallConfig::default()
        }
    }

    fn prepare(
        config: &PluginInstallConfig,
        plugins_runner_dir: &str,
    ) -> Result<Availability<PreparedPluginInstall>> {
        PluginInstallApp::prepare(config, plugins_runner_dir, StorageType::Standalone, true)
    }

    /// A PLUGINS_RUNNER_DIR that cannot overlap anything under a tempdir.
    const ELSEWHERE: &str = "/no/such/plugins";

    #[test]
    fn nothing_is_prepared_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let config = PluginInstallConfig {
            enabled: false,
            ..enabled_config(dir.path())
        };
        assert_eq!(
            prepare(&config, ELSEWHERE).unwrap().err(),
            Some(PluginInstallUnavailableReason::Disabled)
        );
        assert!(!dir.path().join(".lock").exists());
    }

    #[test]
    fn nothing_is_prepared_in_the_scalable_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = PluginInstallApp::prepare(
            &enabled_config(dir.path()),
            ELSEWHERE,
            StorageType::Scalable,
            true,
        )
        .unwrap();
        assert_eq!(
            prepared.err(),
            Some(PluginInstallUnavailableReason::Scalable)
        );
    }

    #[test]
    fn the_directory_is_prepared_and_locked() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = prepare(&enabled_config(dir.path()), ELSEWHERE)
            .unwrap()
            .expect("prepared");
        assert_eq!(prepared.dir.path(), dir.path().canonicalize().unwrap());
        assert!(dir.path().join(".lock").is_file());
    }

    #[test]
    fn a_missing_relative_or_non_directory_install_dir_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let no_dir = PluginInstallConfig {
            dir: None,
            ..enabled_config(root.path())
        };
        for config in [
            no_dir,
            enabled_config(Path::new("relative/plugins")),
            enabled_config(&root.path().join("missing")),
            enabled_config(&file),
        ] {
            assert!(prepare(&config, ELSEWHERE).is_err(), "{config:?}");
        }
    }

    #[test]
    fn a_plugins_runner_dir_at_or_inside_the_install_dir_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("sub");
        std::fs::create_dir(&inside).unwrap();
        let config = enabled_config(dir.path());
        for plugins_runner_dir in [
            dir.path().display().to_string(),
            inside.display().to_string(),
            format!("{}/sub/../sub", dir.path().display()),
            format!("{ELSEWHERE},{}", inside.display()),
        ] {
            assert!(
                prepare(&config, &plugins_runner_dir).is_err(),
                "{plugins_runner_dir}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_plugins_runner_dir_linked_into_the_install_dir_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        std::fs::create_dir(&installed).unwrap();
        let link = root.path().join("plugins");
        std::os::unix::fs::symlink(&installed, &link).unwrap();
        assert!(prepare(&enabled_config(&installed), &link.display().to_string()).is_err());
    }

    #[test]
    fn a_plugins_runner_dir_outside_the_install_dir_is_allowed() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        std::fs::create_dir(&installed).unwrap();
        let config = enabled_config(&installed);
        // The default PLUGINS_RUNNER_DIR "./" may hold the install directory:
        // the scan does not look into subdirectories.
        for plugins_runner_dir in [root.path().display().to_string(), format!("{ELSEWHERE},")] {
            let prepared = prepare(&config, &plugins_runner_dir);
            assert!(prepared.is_ok(), "{plugins_runner_dir}: {prepared:?}");
        }
    }

    #[test]
    fn a_second_prepare_of_the_same_directory_fails_until_the_first_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let config = enabled_config(dir.path());
        let first = prepare(&config, ELSEWHERE).unwrap().expect("first");

        let second = prepare(&config, ELSEWHERE);
        assert!(second.is_err(), "{second:?}");

        drop(first);
        assert!(prepare(&config, ELSEWHERE).unwrap().is_ok());
    }

    #[test]
    fn a_started_install_is_available_and_reports_free_space() -> Result<()> {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let dir = tempfile::tempdir()?;
            let app_module =
                Arc::new(crate::module::test::create_rdb_chan_test_app(true, false).await?);
            let prepared = PluginInstallContext::prepare(
                enabled_config(dir.path()),
                ELSEWHERE,
                StorageType::Standalone,
                true,
            )?;

            let context = prepared.start(&app_module).await?;

            assert_eq!(context.unavailable_reason(), None);
            let app = context.app().expect("started");
            assert_eq!(app.dir(), dir.path().canonicalize()?);
            assert!(app.free_bytes().is_some_and(|bytes| bytes > 0));
            Ok(())
        })
    }
}
