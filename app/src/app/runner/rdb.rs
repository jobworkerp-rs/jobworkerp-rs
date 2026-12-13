use super::loading::load_runners_from_db;
use super::{
    RunnerApp, RunnerCacheClear, RunnerCacheHelper, RunnerDataWithDescriptor,
    UseRunnerParserWithCache,
};
use crate::app::StorageConfig;
use crate::app::plugin_install::path::{
    InstallDir, ensure_outside_install_dir, scanned_outside_install_dir,
};
use anyhow::Result;
use async_trait::async_trait;
use debug_stub_derive::DebugStub;
use infra::infra::module::rdb::RdbChanRepositoryModule;
use infra::infra::runner::rdb::RunnerRepository;
use infra::infra::runner::rdb::{RdbRunnerRepositoryImpl, UseRdbRunnerRepository};
use infra::infra::runner::rows::RunnerWithSchema;
use infra_utils::infra::rdb::UseRdbPool;
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::moka::{MokaCacheConfig, MokaCacheImpl, UseMokaCache};
use moka::future::Cache;
use proto::jobworkerp::data::{RunnerId, RunnerType};
use std::{sync::Arc, time::Duration};

// TODO merge with hybrid implementation
#[derive(Clone, DebugStub)]
pub struct RdbRunnerAppImpl {
    plugin_dir: String,
    storage_config: Arc<StorageConfig>,
    #[debug_stub = "MokaCache<Arc<String>, Vec<RunnerWithSchema>>"]
    async_cache: Arc<MokaCacheImpl<Arc<String>, Vec<RunnerWithSchema>>>,
    #[debug_stub = "MokaCache<Arc<String>, RunnerWithSchema>"]
    descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    repositories: Arc<RdbChanRepositoryModule>,
    cache_ttl: Option<Duration>,
    plugin_install_dir: Option<InstallDir>,
}

impl RdbRunnerAppImpl {
    pub fn new(
        plugin_dir: String,
        storage_config: Arc<StorageConfig>,
        memory_cache_config: &MokaCacheConfig,
        repositories: Arc<RdbChanRepositoryModule>,
        descriptor_cache: Arc<MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor>>,
    ) -> Self {
        Self {
            plugin_dir,
            storage_config,
            async_cache: Arc::new(MokaCacheImpl::new(memory_cache_config)),
            descriptor_cache,
            repositories,
            cache_ttl: Some(Duration::from_secs(60)), // TODO from setting
            plugin_install_dir: None,
        }
    }
    /// Refuses plugin runners inside `dir`, the plugin install directory,
    /// and leaves the files there out of the plugin directory scan.
    pub fn with_plugin_install_dir(mut self, dir: Option<InstallDir>) -> Self {
        self.plugin_install_dir = dir;
        self
    }
    async fn add_runner(&self) -> Result<()> {
        self.runner_repository()
            .add_from_plugins_from(self.plugin_dir.as_str(), &|path| {
                scanned_outside_install_dir(self.plugin_install_dir.as_ref(), path)
            })
            .await?;
        self.runner_repository().add_from_mcp_config_file().await?;
        load_runners_from_db(self.runner_repository()).await;
        let _ = self
            .delete_cache_locked(&Self::find_all_list_cache_key(true))
            .await;
        Ok(())
    }
}

impl UseRunnerParserWithCache for RdbRunnerAppImpl {
    fn descriptor_cache(&self) -> &MokaCacheImpl<Arc<String>, RunnerDataWithDescriptor> {
        &self.descriptor_cache
    }
}

#[async_trait]
impl RunnerApp for RdbRunnerAppImpl {
    async fn load_runner(&self) -> Result<bool> {
        self.add_runner().await?;
        Ok(true)
    }

    async fn create_runner(
        &self,
        name: &str,
        description: &str,
        runner_type: i32,
        definition: &str,
    ) -> Result<RunnerId> {
        let id = match runner_type {
            val if val == RunnerType::McpServer as i32 => {
                self.runner_repository()
                    .create_mcp_server(name, description, definition)
                    .await
            }
            val if val == RunnerType::Plugin as i32 => {
                // Before create_plugin, which loads the library.
                ensure_outside_install_dir(self.plugin_install_dir.as_ref(), definition)?;
                self.runner_repository()
                    .create_plugin(name, description, definition)
                    .await
            }
            _ => Err(JobWorkerError::InvalidParameter(format!(
                "invalid runner type: {runner_type}"
            ))
            .into()),
        }?;
        self.clear_cache_of_created(name).await;
        Ok(id)
    }

    async fn create_installed_plugin_runner(
        &self,
        name: &str,
        description: &str,
        definition: &str,
    ) -> Result<RunnerId> {
        let result = self
            .runner_repository()
            .create_plugin(name, description, definition)
            .await;
        match result {
            Ok(_) => self.clear_cache_of_created(name).await,
            // A lookup may have cached the plugin while it was briefly
            // registered before create_plugin undid it.
            Err(_) => self.clear().await,
        }
        result
    }

    async fn update_plugin_runner_definition(
        &self,
        id: &RunnerId,
        description: &str,
        definition: &str,
    ) -> Result<bool> {
        self.runner_repository()
            .update_plugin_definition(id, description, definition)
            .await
    }

    async fn clear_runner_cache(&self, id: &RunnerId) {
        self.clear_cache_of_runner(id).await;
    }

    async fn delete_runner(&self, id: &RunnerId) -> Result<bool> {
        let deleted = self.runner_repository().remove(id).await;
        // Whatever the delete returned, as the removal unloads the runner
        // before it commits.
        self.clear_cache_of_runner(id).await;
        deleted
    }

    async fn find_runner(&self, id: &RunnerId) -> Result<Option<RunnerWithSchema>>
    where
        Self: Send + 'static,
    {
        let k = Self::find_cache_key(&id.value);
        self.with_cache(&k, || async {
            let v = self.runner_repository().find(id).await;
            match v {
                Ok(opt) => Ok(match opt {
                    Some(v) => vec![v],
                    None => Vec::new(),
                }),
                Err(e) => Err(e),
            }
        })
        .await
        .map(|r| r.first().map(|o| (*o).clone()))
    }

    async fn find_runner_by_name(&self, name: &str) -> Result<Option<RunnerWithSchema>>
    where
        Self: Send + 'static,
    {
        let k = Self::find_name_cache_key(name);
        self.with_cache(&k, || async {
            let v = self.runner_repository().find_by_name(name).await;
            match v {
                Ok(opt) => Ok(match opt {
                    Some(v) => vec![v],
                    None => Vec::new(),
                }),
                Err(e) => Err(e),
            }
        })
        .await
        .map(|r| r.first().map(|o| (*o).clone()))
    }

    // XXX no cache
    async fn find_runner_list(
        &self,
        include_full: bool,
        limit: Option<&i32>,
        offset: Option<&i64>,
    ) -> Result<Vec<RunnerWithSchema>>
    where
        Self: Send + 'static,
    {
        if let Some(all) = self
            .find_cache(&Self::find_list_cache_key(include_full, limit, offset))
            .await
        {
            if let Some(lim) = limit {
                let offset = offset.map(|o| *o as usize).unwrap_or(0);
                Ok(all.into_iter().skip(offset).take(*lim as usize).collect())
            } else {
                Ok(all)
            }
        } else {
            self.runner_repository()
                .find_list(include_full, limit, offset)
                .await
        }
    }

    async fn find_runner_all_list(&self, include_full: bool) -> Result<Vec<RunnerWithSchema>>
    where
        Self: Send + 'static,
    {
        let k = Arc::new(Self::find_all_list_cache_key(include_full));
        self.with_cache(&k, || async {
            self.runner_repository()
                .find_list(include_full, None, None)
                .await
        })
        .await
    }

    async fn count(&self) -> Result<i64>
    where
        Self: Send + 'static,
    {
        // TODO cache
        self.runner_repository()
            .count_list_tx(self.runner_repository().db_pool())
            .await
    }

    /// Find runners with filtering and sorting (Admin UI)
    #[allow(clippy::too_many_arguments)]
    async fn find_runner_list_by(
        &self,
        runner_types: Vec<i32>,
        name_filter: Option<String>,
        limit: Option<i32>,
        offset: Option<i64>,
        sort_by: Option<proto::jobworkerp::data::RunnerSortField>,
        ascending: Option<bool>,
    ) -> Result<Vec<RunnerWithSchema>>
    where
        Self: Send + 'static,
    {
        // No cache for filtered results (too many combinations)
        self.runner_repository()
            .find_list_by(runner_types, name_filter, limit, offset, sort_by, ascending)
            .await
    }

    /// Count runners with filtering (Admin UI)
    async fn count_by(&self, runner_types: Vec<i32>, name_filter: Option<String>) -> Result<i64>
    where
        Self: Send + 'static,
    {
        // No cache for filtered results
        self.runner_repository()
            .count_by(runner_types, name_filter)
            .await
    }

    // for test
    #[cfg(any(test, feature = "test-utils"))]
    async fn create_test_runner(
        &self,
        runner_id: &RunnerId,
        name: &str,
    ) -> Result<RunnerDataWithDescriptor> {
        use crate::app::runner::test::test_runner_with_descriptor;
        use infra::infra::runner::rows::RunnerRow;
        use proto::jobworkerp::data::RunnerType;

        let runner_data = test_runner_with_descriptor(name);
        let _res = self
            .runner_repository()
            .create(&RunnerRow {
                id: runner_id.value,
                name: name.to_string(),
                description: runner_data.runner_data.description.clone(),
                definition: format!("./target/debug/lib{name}.so"),
                r#type: RunnerType::Plugin as i32,
                created_at: command_utils::util::datetime::now_millis(),
            })
            .await?;
        self.store_proto_cache(runner_id, &runner_data).await;
        // clear memory cache
        let _ = self
            .delete_cache_locked(&Self::find_all_list_cache_key(false))
            .await;
        let _ = self
            .delete_cache_locked(&Self::find_all_list_cache_key(true))
            .await;
        Ok(runner_data)
    }
}

impl UseRdbRunnerRepository for RdbRunnerAppImpl {
    fn runner_repository(&self) -> &RdbRunnerRepositoryImpl {
        &self.repositories.runner_repository
    }
}

impl UseMokaCache<Arc<String>, Vec<RunnerWithSchema>> for RdbRunnerAppImpl {
    fn cache(&self) -> &Cache<Arc<String>, Vec<RunnerWithSchema>> {
        self.async_cache.cache()
    }
}
impl RunnerCacheHelper for RdbRunnerAppImpl {}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use infra::infra::module::rdb::test::setup_test_rdb_module;
    use infra_utils::infra::test::TEST_RUNTIME;
    use jobworkerp_runner::runner::factory::UseRunnerSpecFactory;
    use jobworkerp_runner::runner::test_common::{
        built_plugin, library_file_name, link_built_plugin, temp_dir_beside_built_plugins,
    };
    use proto::jobworkerp::data::StorageType;
    use std::path::{Path, PathBuf};

    async fn runner_app(plugin_install_dir: Option<&Path>) -> RdbRunnerAppImpl {
        runner_app_on(
            "/no/such/plugins",
            setup_test_rdb_module(false).await,
            plugin_install_dir,
        )
    }

    fn runner_app_on(
        plugin_dir: &str,
        repositories: RdbChanRepositoryModule,
        plugin_install_dir: Option<&Path>,
    ) -> RdbRunnerAppImpl {
        let moka_config = MokaCacheConfig {
            num_counters: 10000,
            ttl: Some(Duration::from_secs(60)),
        };
        RdbRunnerAppImpl::new(
            plugin_dir.to_string(),
            Arc::new(StorageConfig {
                r#type: StorageType::Standalone,
                restore_at_startup: Some(false),
            }),
            &moka_config,
            Arc::new(repositories),
            Arc::new(MokaCacheImpl::new(&moka_config)),
        )
        .with_plugin_install_dir(plugin_install_dir.map(InstallDir::resolve))
    }

    /// The V2 test plugin, placed in `dir` as an installed one would be.
    pub(crate) fn place_plugin(dir: &Path) -> PathBuf {
        link_built_plugin(
            "plugin_runner_cancel_test",
            &dir.join("cancel_test").join("0123456789abcdef"),
        )
    }

    async fn create_plugin_runner(
        app: &RdbRunnerAppImpl,
        name: &str,
        path: &Path,
    ) -> Result<RunnerId> {
        app.create_runner(
            name,
            "description",
            RunnerType::Plugin as i32,
            path.to_str().unwrap(),
        )
        .await
    }

    async fn is_registered(app: &RdbRunnerAppImpl, name: &str) -> bool {
        app.runner_repository()
            .runner_spec_factory()
            .plugin_registration(name)
            .await
            .is_some()
    }

    pub(crate) fn is_invalid_parameter(result: &Result<RunnerId>) -> bool {
        matches!(
            result
                .as_ref()
                .map_err(|e| e.downcast_ref::<JobWorkerError>()),
            Err(Some(JobWorkerError::InvalidParameter(_)))
        )
    }

    #[test]
    fn a_plugin_inside_the_install_dir_is_refused_before_loading() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let installed = temp_dir_beside_built_plugins();
            let app = runner_app(Some(installed.path())).await;
            let placed = place_plugin(installed.path());

            let result = create_plugin_runner(&app, "InsideInstallDir", &placed).await;

            assert!(is_invalid_parameter(&result), "{result:?}");
            assert!(!is_registered(&app, "InsideInstallDir").await);
            Ok(())
        })
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_into_the_install_dir_is_refused() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let root = temp_dir_beside_built_plugins();
            let installed = root.path().join("installed");
            std::fs::create_dir(&installed)?;
            let app = runner_app(Some(&installed)).await;
            let link = root.path().join(library_file_name("linked"));
            std::os::unix::fs::symlink(place_plugin(&installed), &link)?;

            let result = create_plugin_runner(&app, "LinkedIntoInstallDir", &link).await;

            assert!(is_invalid_parameter(&result), "{result:?}");
            assert!(!is_registered(&app, "LinkedIntoInstallDir").await);
            Ok(())
        })
    }

    /// A runner app scanning `plugin_dir` into a loader of its own, which
    /// has loaded none of the built plugins yet.
    async fn scanning_runner_app(plugin_dir: &Path, plugin_install_dir: &Path) -> RdbRunnerAppImpl {
        use infra::infra::IdGeneratorWrapper;
        use infra::infra::module::rdb::test::test_pool;
        use jobworkerp_runner::runner::factory::RunnerSpecFactory;
        use jobworkerp_runner::runner::mcp::proxy::McpServerFactory;
        use jobworkerp_runner::runner::plugins::Plugins;
        let mut repositories = setup_test_rdb_module(false).await;
        repositories.runner_repository = RdbRunnerRepositoryImpl::new(
            test_pool().await,
            Arc::new(RunnerSpecFactory::new(
                Arc::new(Plugins::new()),
                Arc::new(McpServerFactory::default()),
            )),
            Arc::new(IdGeneratorWrapper::new()),
        );
        runner_app_on(
            plugin_dir.to_str().unwrap(),
            repositories,
            Some(plugin_install_dir),
        )
    }

    #[cfg(unix)]
    #[test]
    fn the_plugin_scan_skips_files_inside_the_install_dir() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let root = temp_dir_beside_built_plugins();
            let installed = root.path().join("installed");
            let scanned = root.path().join("scanned");
            std::fs::create_dir(&scanned)?;
            // Plugins of different names, so that neither hides the other.
            let inside = link_built_plugin(
                "plugin_runner_install_test_v1",
                &installed.join("scan-test").join("0123456789abcdef"),
            );
            let inside_link = scanned.join(library_file_name("inside"));
            std::os::unix::fs::symlink(&inside, &inside_link)?;
            let outside_link = scanned.join(library_file_name("outside"));
            std::os::unix::fs::symlink(
                built_plugin("plugin_runner_install_test_v2").canonicalize()?,
                &outside_link,
            )?;
            let app = scanning_runner_app(&scanned, &installed).await;

            app.load_runner().await?;

            let factory = app.runner_repository().runner_spec_factory();
            assert!(
                factory
                    .plugin_registration("install_test_v1")
                    .await
                    .is_none()
            );
            assert_eq!(
                factory
                    .plugin_registration("install_test_v2")
                    .await
                    .map(|r| r.path),
                Some(outside_link.clone())
            );
            let repository = app.runner_repository();
            let definitions: Vec<String> = repository
                .find_row_list_tx(repository.db_pool(), true, None, None)
                .await?
                .into_iter()
                .map(|row| row.definition)
                .collect();
            assert!(!definitions.contains(&inside_link.display().to_string()));
            assert!(definitions.contains(&outside_link.display().to_string()));
            Ok(())
        })
    }

    #[test]
    fn a_deleted_runner_leaves_no_cached_view() -> Result<()> {
        use crate::app::runner::test::test_runner_with_descriptor;
        TEST_RUNTIME.block_on(async {
            let app = runner_app(None).await;
            let id = create_plugin_runner(
                &app,
                "DeletedPlugin",
                &built_plugin("plugin_runner_cancel_test"),
            )
            .await?;
            let listed = |list: Vec<RunnerWithSchema>| list.iter().any(|r| r.id == Some(id));
            // Cached before, all must go: by id, in the full list, in a page
            // (which only a cache set elsewhere holds), and the descriptor.
            let runner = app.find_runner(&id).await?.expect("created");
            assert!(listed(app.find_runner_all_list(false).await?));
            app.set_cache(
                RdbRunnerAppImpl::find_list_cache_key(false, Some(&1000), None),
                vec![runner],
            )
            .await;
            let descriptor_key = RdbRunnerAppImpl::_cache_key(&id);
            app.descriptor_cache()
                .set_cache(
                    descriptor_key.clone(),
                    test_runner_with_descriptor("cached"),
                )
                .await;

            assert!(app.delete_runner(&id).await?);

            assert!(app.find_runner(&id).await?.is_none());
            assert!(!listed(app.find_runner_all_list(false).await?));
            assert!(!listed(
                app.find_runner_list(false, Some(&1000), None).await?
            ));
            assert!(
                app.descriptor_cache()
                    .find_cache(&descriptor_key)
                    .await
                    .is_none()
            );
            Ok(())
        })
    }

    #[test]
    fn a_plugin_outside_the_install_dir_is_created() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let installed = tempfile::tempdir()?;
            let app = runner_app(Some(installed.path())).await;

            let id = create_plugin_runner(
                &app,
                "OutsideInstallDir",
                &built_plugin("plugin_runner_cancel_test"),
            )
            .await?;

            assert!(is_registered(&app, "OutsideInstallDir").await);
            app.delete_runner(&id).await?;
            Ok(())
        })
    }

    #[test]
    fn nothing_is_refused_without_an_install_dir() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let dir = temp_dir_beside_built_plugins();
            let app = runner_app(None).await;

            let id = create_plugin_runner(&app, "NoInstallDir", &place_plugin(dir.path())).await?;

            assert!(is_registered(&app, "NoInstallDir").await);
            app.delete_runner(&id).await?;
            Ok(())
        })
    }
}
