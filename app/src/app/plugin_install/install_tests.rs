//! Installs through the app, against the test database and loader.

use super::error::{PluginInstallError, PluginInstallErrorReason as Reason};
use super::header::InstallHeader;
use super::layout;
use super::path::InstalledLocation;
use super::test::{InstallTestApp, artifact_for, start_install_test_app};
use super::*;
use crate::app::runner::test::test_runner_with_descriptor;
use infra::infra::UseIdGenerator;
use infra::infra::runner::rdb::RdbRunnerRepositoryImpl;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::runner::test_common::built_plugin;
use memory_utils::cache::moka::UseMokaCache;
use std::sync::Mutex;
use tokio::sync::Notify;

pub(super) const PLUGIN_ID: &str = "install-test";
pub(super) const RUNNER: &str = "InstalledTest";

pub(super) struct Fixture {
    pub(super) app_module: Arc<AppModule>,
    pub(super) install: Arc<PluginInstallApp>,
    // Holds the install directory for the life of the test.
    _app: InstallTestApp,
}

async fn fixture_with(config: PluginInstallConfig, options: InstallTestOptions) -> Result<Fixture> {
    let app = start_install_test_app(config, options).await?;
    Ok(Fixture {
        app_module: app.app_module.clone(),
        install: app.installer().clone(),
        _app: app,
    })
}

pub(super) async fn fixture(options: InstallTestOptions) -> Result<Fixture> {
    fixture_with(PluginInstallConfig::default(), options).await
}

impl Fixture {
    pub(super) fn repository(&self) -> &RdbRunnerRepositoryImpl {
        &self.install.repositories.runner_repository
    }

    fn factory(&self) -> &RunnerSpecFactory {
        self.install.factory()
    }

    pub(super) async fn install(
        &self,
        header: InstallHeader,
        bytes: Vec<u8>,
    ) -> Result<InstallOutcome> {
        let chunks: Vec<Result<Bytes>> = bytes
            .chunks(1 << 20)
            .map(|c| Ok(Bytes::copy_from_slice(c)))
            .collect();
        self.install
            .install(header, futures::stream::iter(chunks))
            .await
    }

    pub(super) async fn install_package(&self, package: &str) -> Result<InstallOutcome> {
        let bytes = plugin_bytes(package);
        self.install(header(RUNNER, "1.0.0", &bytes), bytes).await
    }

    pub(super) async fn registered_path(&self, name: &str) -> Option<std::path::PathBuf> {
        self.factory()
            .plugin_registration(name)
            .await
            .map(|r| r.path)
    }

    pub(super) async fn row(&self, id: &RunnerId) -> Option<RunnerRow> {
        let repository = self.repository();
        repository
            .find_row_tx(repository.db_pool(), id)
            .await
            .unwrap()
    }

    async fn rows_named(&self, name: &str) -> Vec<RunnerRow> {
        self.install
            .plugin_rows()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.name == name)
            .collect()
    }

    /// The installed versions on disk of the test plugin.
    pub(super) fn versions(&self) -> Vec<String> {
        layout::installed(self.install.dir())
            .unwrap()
            .remove(PLUGIN_ID)
            .unwrap_or_default()
    }

    /// Whether only the lock is left in the install directory.
    pub(super) fn holds_nothing(&self) -> bool {
        std::fs::read_dir(self.install.dir())
            .unwrap()
            .all(|e| e.unwrap().file_name() == ".lock")
    }

    /// Adds a PLUGIN row directly, as another process or an old version
    /// could have.
    pub(super) async fn add_row(&self, name: &str, definition: &str) -> RunnerId {
        let id = RunnerId {
            value: self.repository().id_generator().generate_id().unwrap(),
        };
        self.repository()
            .create(&RunnerRow {
                id: id.value,
                name: name.to_string(),
                description: String::new(),
                definition: definition.to_string(),
                r#type: RunnerType::Plugin as i32,
                created_at: 0,
            })
            .await
            .unwrap();
        id
    }

    /// Puts something in the descriptor cache of `id` to see it cleared.
    pub(super) async fn cache_descriptor(&self, id: &RunnerId) {
        self.app_module
            .descriptor_cache
            .set_cache(
                Arc::new(format!("runner:{}", id.value)),
                test_runner_with_descriptor("cached"),
            )
            .await;
    }

    pub(super) async fn descriptor_cached(&self, id: &RunnerId) -> bool {
        self.app_module
            .descriptor_cache
            .find_cache(&Arc::new(format!("runner:{}", id.value)))
            .await
            .is_some()
    }

    async fn found_description(&self, id: &RunnerId) -> Option<String> {
        self.app_module
            .runner_app
            .find_runner(id)
            .await
            .unwrap()
            .and_then(|r| r.data)
            .map(|d| d.description)
    }

    /// The app built again as a restarted process (see
    /// [`InstallTestApp::restart`]).
    pub(super) async fn restart(self, options: InstallTestOptions) -> Result<Fixture> {
        let Fixture {
            app_module,
            install,
            _app,
        } = self;
        drop(install);
        drop(app_module);
        let app = _app.restart(options).await?;
        Ok(Fixture {
            app_module: app.app_module.clone(),
            install: app.installer().clone(),
            _app: app,
        })
    }
}

pub(super) fn plugin_bytes(package: &str) -> Vec<u8> {
    std::fs::read(built_plugin(package)).unwrap()
}

pub(super) fn header(runner_name: &str, version: &str, bytes: &[u8]) -> InstallHeader {
    InstallHeader {
        plugin_id: PLUGIN_ID.to_string(),
        runner_name: runner_name.to_string(),
        description: format!("{runner_name} {version}"),
        artifact: artifact_for(bytes, version, "libinstall_test"),
    }
}

fn reason(result: Result<InstallOutcome>) -> Option<Reason> {
    PluginInstallError::reason_of(&result.expect_err("installed"))
}

pub(super) const V1: &str = "plugin_runner_install_test_v1";
pub(super) const V2: &str = "plugin_runner_install_test_v2";

#[test]
fn a_new_plugin_gets_a_runner_on_its_installed_file() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        // A "not found" cached before the install must not hide the runner.
        assert!(
            f.app_module
                .runner_app
                .find_runner_by_name(RUNNER)
                .await?
                .is_none()
        );

        let outcome = f.install_package(V1).await?;

        assert!(!outcome.updated);
        assert_eq!(outcome.previous, None);
        let installed = &outcome.installed;
        assert_eq!(installed.state, InstalledPluginState::Loaded as i32);
        let found = f
            .app_module
            .runner_app
            .find_runner_by_name(RUNNER)
            .await?
            .expect("found after install");
        assert_eq!(found.id, installed.runner_id);
        let definition = found.data.unwrap().definition;
        assert!(
            Path::new(&definition).starts_with(f.install.dir()),
            "{definition}"
        );
        assert_eq!(f.registered_path(RUNNER).await, Some(definition.into()));
        let artifact = installed.artifact.clone().unwrap();
        assert!(artifact.installed_at > 0);
        let location = InstalledLocation {
            plugin_id: PLUGIN_ID.to_string(),
            sha16: artifact.sha256[..16].to_string(),
        };
        assert_eq!(
            layout::read_install_json(f.install.dir(), &location),
            Some(artifact)
        );
        Ok(())
    })
}

#[test]
fn a_retry_of_the_same_file_changes_nothing() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let first = f.install_package(V1).await?;
        let second = f.install_package(V1).await?;

        assert_eq!(second.installed.runner_id, first.installed.runner_id);
        assert!(!second.updated);
        assert_eq!(f.rows_named(RUNNER).await.len(), 1);
        assert_eq!(f.versions().len(), 1);
        Ok(())
    })
}

#[test]
fn the_same_file_under_another_version_label_reuses_it_and_relabels_it() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let bytes = plugin_bytes(V1);
        let first = f
            .install(header(RUNNER, "1.0.0", &bytes), bytes.clone())
            .await?;
        let id = first.installed.runner_id.unwrap();
        // Cached before the relabel, it must go.
        assert_eq!(
            f.found_description(&id).await.as_deref(),
            Some("InstalledTest 1.0.0")
        );

        let relabeled = f.install(header(RUNNER, "1.0.1", &bytes), bytes).await?;

        assert_eq!(relabeled.installed.runner_id, Some(id));
        assert!(!relabeled.updated);
        assert_eq!(
            f.found_description(&id).await.as_deref(),
            Some("InstalledTest 1.0.1")
        );
        let listed = f.install.find_installed_list().await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].artifact.as_ref().unwrap().version, "1.0.1");
        assert_eq!(f.versions().len(), 1);
        Ok(())
    })
}

#[test]
fn a_new_version_switches_the_runner_and_keeps_its_id() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let first = f.install_package(V1).await?;
        let id = first.installed.runner_id.unwrap();
        // Cached before the update, both must go.
        assert_eq!(
            f.found_description(&id).await.as_deref(),
            Some("InstalledTest 1.0.0")
        );
        f.cache_descriptor(&id).await;
        let old_version = f.versions();

        let bytes = plugin_bytes(V2);
        let second = f.install(header(RUNNER, "2.0.0", &bytes), bytes).await?;

        assert_eq!(second.installed.runner_id, Some(id));
        assert!(second.updated);
        assert_eq!(second.previous, first.installed.artifact);
        assert_eq!(
            f.found_description(&id).await.as_deref(),
            Some("InstalledTest 2.0.0")
        );
        assert!(!f.descriptor_cached(&id).await);
        let row = f.row(&id).await.unwrap();
        assert_eq!(f.registered_path(RUNNER).await, Some(row.definition.into()));
        // The old version's directory is gone.
        let versions = f.versions();
        assert_eq!(versions.len(), 1);
        assert_ne!(versions, old_version);
        Ok(())
    })
}

#[test]
fn a_runner_whose_row_was_deleted_is_created_again() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let first = f.install_package(V1).await?;
        f.app_module
            .runner_app
            .delete_runner(first.installed.runner_id.as_ref().unwrap())
            .await?;

        let again = f.install_package(V1).await?;

        assert_ne!(again.installed.runner_id, first.installed.runner_id);
        assert!(f.registered_path(RUNNER).await.is_some());
        assert_eq!(f.versions().len(), 1);
        Ok(())
    })
}

#[test]
fn a_runner_whose_file_was_lost_is_loaded_again() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let first = f.install_package(V1).await?;
        let id = first.installed.runner_id.unwrap();
        // As after a restart without the file: the row stays, unloaded.
        let definition = f.row(&id).await.unwrap().definition;
        std::fs::remove_dir_all(Path::new(&definition).parent().unwrap())?;
        f.factory().unload_plugins(RUNNER).await?;

        let again = f.install_package(V1).await?;

        assert_eq!(again.installed.runner_id, Some(id));
        assert!(Path::new(&definition).is_file());
        assert_eq!(f.registered_path(RUNNER).await, Some(definition.into()));
        Ok(())
    })
}

#[test]
fn a_runner_name_used_by_another_row_is_taken() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        // A row whose file is gone: invisible to the name lookups.
        f.add_row(RUNNER, "/no/such/libgone.so").await;

        assert_eq!(
            reason(f.install_package(V1).await),
            Some(Reason::RunnerNameTaken)
        );
        assert_eq!(f.registered_path(RUNNER).await, None);
        assert!(f.holds_nothing());
        Ok(())
    })
}

#[test]
fn a_runner_name_of_another_plugin_is_taken() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        f.install_package(V1).await?;
        let bytes = plugin_bytes(V2);
        let mut other = header(RUNNER, "1.0.0", &bytes);
        other.plugin_id = "other-plugin".to_string();

        assert_eq!(
            reason(f.install(other, bytes).await),
            Some(Reason::RunnerNameTaken)
        );
        let rows = f.rows_named(RUNNER).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            f.registered_path(RUNNER).await,
            Some(rows[0].definition.clone().into())
        );
        Ok(())
    })
}

#[test]
fn a_new_runner_name_for_an_installed_plugin_is_refused() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let first = f.install_package(V1).await?;
        let bytes = plugin_bytes(V1);

        let renamed = f.install(header("Renamed", "1.0.1", &bytes), bytes).await;

        assert_eq!(reason(renamed), Some(Reason::RunnerNameChanged));
        // The labels of the refused install did not replace the current ones.
        let listed = f.install.find_installed_list().await?;
        assert_eq!(listed[0].artifact, first.installed.artifact);
        Ok(())
    })
}

#[test]
fn same_sha16_with_different_file_name_keeps_running_plugin_intact() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let bytes = plugin_bytes(V1);
        let first = f
            .install(header(RUNNER, "1.0.0", &bytes), bytes.clone())
            .await?;
        let id = first.installed.runner_id.unwrap();
        let original_definition = f.row(&id).await.unwrap().definition;

        // Refused by runner name change: must not touch the existing file or install.json.
        let mut renamed_runner = header("Renamed", "1.0.1", &bytes);
        renamed_runner.artifact.file_name =
            format!("libinstall_test_1_0_1{}", std::env::consts::DLL_SUFFIX);
        assert_eq!(
            reason(f.install(renamed_runner, bytes.clone()).await),
            Some(Reason::RunnerNameChanged)
        );
        assert!(Path::new(&original_definition).is_file());
        assert_eq!(
            f.install.find_installed_list().await?[0].artifact,
            first.installed.artifact
        );

        // Same runner name but another file_name in the same sha16 directory:
        // must fail without deleting the running library or replacing install.json.
        let mut different_name = header(RUNNER, "1.0.1", &bytes);
        different_name.artifact.file_name =
            format!("libinstall_test_1_0_1{}", std::env::consts::DLL_SUFFIX);
        let conflict = f.install(different_name, bytes).await;
        assert!(conflict.is_err());
        assert!(Path::new(&original_definition).is_file());
        assert_eq!(f.row(&id).await.unwrap().definition, original_definition);
        assert_eq!(
            f.registered_path(RUNNER).await,
            Some(original_definition.into())
        );
        assert_eq!(
            f.install.find_installed_list().await?[0].artifact,
            first.installed.artifact
        );
        Ok(())
    })
}

#[test]
fn same_sha16_rebuilt_with_different_file_name_reports_previous_artifact() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let bytes = plugin_bytes(V1);
        let mut old_header = header(RUNNER, "1.0.0", &bytes);
        old_header.artifact.installed_at = 12_345;
        let location = InstalledLocation {
            plugin_id: PLUGIN_ID.to_string(),
            sha16: old_header.sha16().to_string(),
        };
        let vdir = layout::version_dir(f.install.dir(), &location);
        std::fs::create_dir_all(&vdir)?;
        layout::write_install_json(f.install.dir(), &location, &old_header.artifact)?;
        // Row points at the missing library file while install.json still holds the old metadata.
        let original_definition = vdir
            .join(&old_header.artifact.file_name)
            .display()
            .to_string();
        let id = f.add_row(RUNNER, &original_definition).await;

        let mut rebuilt_header = header(RUNNER, "1.0.1", &bytes);
        rebuilt_header.artifact.file_name =
            format!("libinstall_test_1_0_1{}", std::env::consts::DLL_SUFFIX);
        let outcome = f.install(rebuilt_header, bytes).await?;

        assert_eq!(outcome.installed.runner_id, Some(id));
        assert!(outcome.updated);
        assert_eq!(outcome.previous, Some(old_header.artifact));
        assert_eq!(
            outcome.installed.artifact.as_ref().unwrap().version,
            "1.0.1"
        );
        let new_definition = f.row(&id).await.unwrap().definition;
        assert_ne!(new_definition, original_definition);
        assert!(Path::new(&new_definition).is_file());
        assert_eq!(f.registered_path(RUNNER).await, Some(new_definition.into()));
        Ok(())
    })
}

#[test]
fn two_runners_on_one_plugin_are_ambiguous() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let base = f.install.dir().join(PLUGIN_ID);
        f.add_row(
            "First",
            &base.join("0123456789abcdef/libx.so").display().to_string(),
        )
        .await;
        f.add_row(
            "Second",
            &base.join("fedcba9876543210/libx.so").display().to_string(),
        )
        .await;

        assert_eq!(
            reason(f.install_package(V1).await),
            Some(Reason::AmbiguousRunner)
        );
        assert_eq!(f.install.find_installed_list().await?.len(), 2);
        Ok(())
    })
}

/// Bad files leave no file, row or registration behind.
#[test]
fn refused_files_leave_nothing() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let bytes = plugin_bytes(V1);
        let mut wrong_digest = header(RUNNER, "1.0.0", &bytes);
        wrong_digest.artifact.sha256 = "0".repeat(64);
        let mut shorter = header(RUNNER, "1.0.0", &bytes);
        shorter.artifact.size -= 1;
        let mut longer = header(RUNNER, "1.0.0", &bytes);
        longer.artifact.size += 1;
        let v1_symbol = plugin_bytes("plugin_runner_install_test_v1_symbol");
        let panic_ctor = plugin_bytes("plugin_runner_panic_ctor_test");
        for (h, b, expected) in [
            (wrong_digest, bytes.clone(), Reason::Sha256Mismatch),
            (shorter, bytes.clone(), Reason::SizeMismatch),
            (longer, bytes.clone(), Reason::SizeMismatch),
            (
                header(RUNNER, "1.0.0", &v1_symbol),
                v1_symbol,
                Reason::NotV2Plugin,
            ),
            (
                header(RUNNER, "1.0.0", &panic_ctor),
                panic_ctor,
                Reason::LoadFailed,
            ),
        ] {
            assert_eq!(
                reason(f.install(h, b).await),
                Some(expected),
                "{expected:?}"
            );
            assert!(f.holds_nothing(), "{expected:?}");
            assert!(f.rows_named(RUNNER).await.is_empty(), "{expected:?}");
            assert_eq!(f.registered_path(RUNNER).await, None, "{expected:?}");
        }
        Ok(())
    })
}

#[test]
fn files_over_the_limit_or_the_free_space_are_refused_before_receiving() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let bytes = plugin_bytes(V1);
        let small = fixture_with(
            PluginInstallConfig {
                max_bytes: bytes.len() as u64 - 1,
                ..PluginInstallConfig::default()
            },
            InstallTestOptions::default(),
        )
        .await?;
        assert_eq!(
            reason(small.install_package(V1).await),
            Some(Reason::TooLarge)
        );

        let unlimited = fixture_with(
            PluginInstallConfig {
                max_bytes: u64::MAX,
                ..PluginInstallConfig::default()
            },
            InstallTestOptions::default(),
        )
        .await?;
        let mut huge = header(RUNNER, "1.0.0", &bytes);
        huge.artifact.size = unlimited.install.free_bytes().unwrap() + 1;
        // Refused before reading anything: the stream never ends.
        let refused = unlimited
            .install
            .install(huge, futures::stream::pending())
            .await;
        assert_eq!(reason(refused), Some(Reason::NoSpace));
        assert!(unlimited.holds_nothing());
        Ok(())
    })
}

/// What the update's write does, to see each way it can go wrong.
enum OnUpdate {
    Fail,
    FailAfterWriting,
    DeleteRowFirst(Arc<dyn RunnerApp>),
}

struct UpdateHooks(OnUpdate);

#[async_trait::async_trait]
impl InstallHooks for UpdateHooks {
    async fn before_update(&self, runner_id: &RunnerId) -> Result<()> {
        match &self.0 {
            OnUpdate::Fail => Err(anyhow!("simulated write failure")),
            OnUpdate::FailAfterWriting => Ok(()),
            OnUpdate::DeleteRowFirst(runner_app) => {
                runner_app.delete_runner(runner_id).await?;
                Ok(())
            }
        }
    }
    async fn after_update(&self, _runner_id: &RunnerId) -> Result<()> {
        match &self.0 {
            OnUpdate::FailAfterWriting => Err(anyhow!("simulated lost connection")),
            _ => Ok(()),
        }
    }
}

/// A fixture whose hooks are set once the app exists.
async fn fixture_with_update_hooks(
    on_update: impl FnOnce(&Arc<AppModule>) -> OnUpdate,
) -> Result<Fixture> {
    let slot: Arc<Mutex<Option<OnUpdate>>> = Arc::default();
    struct Deferred(Arc<Mutex<Option<OnUpdate>>>);
    #[async_trait::async_trait]
    impl InstallHooks for Deferred {
        async fn before_update(&self, id: &RunnerId) -> Result<()> {
            let hooks = UpdateHooks(self.0.lock().unwrap().take().expect("set"));
            let result = hooks.before_update(id).await;
            *self.0.lock().unwrap() = Some(hooks.0);
            result
        }
        async fn after_update(&self, id: &RunnerId) -> Result<()> {
            let hooks = UpdateHooks(self.0.lock().unwrap().take().expect("set"));
            let result = hooks.after_update(id).await;
            *self.0.lock().unwrap() = Some(hooks.0);
            result
        }
    }
    let f = fixture(InstallTestOptions {
        hooks: Some(Arc::new(Deferred(slot.clone()))),
        ..InstallTestOptions::default()
    })
    .await?;
    *slot.lock().unwrap() = Some(on_update(&f.app_module));
    Ok(f)
}

async fn install_v2(f: &Fixture) -> Result<InstallOutcome> {
    let bytes = plugin_bytes(V2);
    f.install(header(RUNNER, "2.0.0", &bytes), bytes).await
}

#[test]
fn a_failed_write_restores_the_previous_registration() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::Fail).await?;
        let first = f.install_package(V1).await?;
        let id = first.installed.runner_id.unwrap();
        let old = f.row(&id).await.unwrap().definition;
        assert!(f.found_description(&id).await.is_some());
        f.cache_descriptor(&id).await;
        // Restored without loading again: the old file may be gone.
        std::fs::remove_file(&old)?;

        assert!(install_v2(&f).await.is_err());

        assert_eq!(f.registered_path(RUNNER).await, Some(old.clone().into()));
        assert_eq!(f.row(&id).await.unwrap().definition, old);
        assert_eq!(
            f.found_description(&id).await.as_deref(),
            Some("InstalledTest 1.0.0")
        );
        assert!(!f.descriptor_cached(&id).await);
        assert_eq!(f.versions().len(), 1);
        Ok(())
    })
}

#[test]
fn a_failed_write_leaves_an_unloaded_runner_unloaded() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::Fail).await?;
        f.install_package(V1).await?;
        f.factory().unload_plugins(RUNNER).await?;

        assert!(install_v2(&f).await.is_err());

        assert_eq!(f.registered_path(RUNNER).await, None);
        Ok(())
    })
}

#[test]
fn a_failed_write_restores_a_registration_of_another_path() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::Fail).await?;
        f.install_package(V1).await?;
        let other = built_plugin(V1);
        f.factory().plugins.replace_plugin(RUNNER, &other).await?;

        assert!(install_v2(&f).await.is_err());

        assert_eq!(f.registered_path(RUNNER).await, Some(other));
        Ok(())
    })
}

#[test]
fn a_write_that_reported_failure_after_committing_succeeds() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::FailAfterWriting).await?;
        let first = f.install_package(V1).await?;
        let id = first.installed.runner_id.unwrap();

        let second = install_v2(&f).await?;

        assert!(second.updated);
        let row = f.row(&id).await.unwrap();
        assert_eq!(f.registered_path(RUNNER).await, Some(row.definition.into()));
        Ok(())
    })
}

#[test]
fn a_failed_write_on_same_file_description_update_fails_and_keeps_install_json() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::Fail).await?;
        let bytes = plugin_bytes(V1);
        let first = f
            .install(header(RUNNER, "1.0.0", &bytes), bytes.clone())
            .await?;
        let id = first.installed.runner_id.unwrap();
        let definition = f.row(&id).await.unwrap().definition;

        let relabel = f.install(header(RUNNER, "1.0.1", &bytes), bytes).await;

        assert!(relabel.is_err());
        assert_eq!(f.row(&id).await.unwrap().description, "InstalledTest 1.0.0");
        assert_eq!(f.registered_path(RUNNER).await, Some(definition.into()));
        let listed = f.install.find_installed_list().await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].artifact, first.installed.artifact);
        Ok(())
    })
}

#[test]
fn a_failed_write_on_lost_file_repair_with_new_description_restores_unloaded() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|_| OnUpdate::Fail).await?;
        let bytes = plugin_bytes(V1);
        let old_header = header(RUNNER, "1.0.0", &bytes);
        let location = InstalledLocation {
            plugin_id: PLUGIN_ID.to_string(),
            sha16: old_header.sha16().to_string(),
        };
        let definition = layout::version_dir(f.install.dir(), &location)
            .join(&old_header.artifact.file_name)
            .display()
            .to_string();
        // Row points at the missing file with empty description, unloaded.
        let id = f.add_row(RUNNER, &definition).await;

        let repair_relabel = f.install(header(RUNNER, "1.0.1", &bytes), bytes).await;

        assert!(repair_relabel.is_err());
        assert_eq!(f.registered_path(RUNNER).await, None);
        assert_eq!(f.row(&id).await.unwrap().description, "");
        Ok(())
    })
}

#[test]
fn a_row_deleted_during_the_update_leaves_no_registration() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture_with_update_hooks(|app| OnUpdate::DeleteRowFirst(app.runner_app.clone()))
            .await?;
        f.install_package(V1).await?;

        assert!(install_v2(&f).await.is_err());

        assert_eq!(f.registered_path(RUNNER).await, None);
        assert!(f.rows_named(RUNNER).await.is_empty());
        // The name is free again.
        assert!(!f.install_package(V1).await?.updated);
        Ok(())
    })
}

/// Holds the commit once started, to drop the install meanwhile.
#[derive(Default)]
pub(super) struct HeldCommit {
    pub(super) started: Notify,
    pub(super) release: Notify,
    pub(super) finished: Notify,
}

#[async_trait::async_trait]
impl InstallHooks for Arc<HeldCommit> {
    async fn commit_started(&self) {
        self.started.notify_one();
        self.release.notified().await;
    }
    async fn commit_finished(&self) {
        self.finished.notify_one();
    }
}

#[test]
fn a_commit_goes_on_after_the_install_is_dropped() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let held = Arc::new(HeldCommit::default());
        let f = fixture(InstallTestOptions {
            hooks: Some(Arc::new(held.clone())),
            ..InstallTestOptions::default()
        })
        .await?;

        {
            let install = f.install_package(V1);
            tokio::pin!(install);
            tokio::select! {
                _ = &mut install => panic!("finished while held"),
                _ = held.started.notified() => {}
            }
            // Dropped here, as tonic drops a handler when its client leaves.
        }
        held.release.notify_one();
        held.finished.notified().await;

        assert_eq!(f.rows_named(RUNNER).await.len(), 1);
        assert!(f.registered_path(RUNNER).await.is_some());
        Ok(())
    })
}

#[test]
fn installed_plugins_are_listed_with_their_state() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let state = |f: &Fixture| {
            let install = f.install.clone();
            async move {
                let listed = install.find_installed_list().await.unwrap();
                assert_eq!(listed.len(), 1, "{listed:?}");
                listed.into_iter().next().unwrap()
            }
        };
        let outcome = f.install_package(V1).await?;
        let loaded = state(&f).await;
        assert_eq!(loaded, outcome.installed);

        let other = built_plugin(V1);
        f.factory().plugins.replace_plugin(RUNNER, &other).await?;
        let elsewhere = state(&f).await;
        assert_eq!(
            elsewhere.state,
            InstalledPluginState::LoadedFromOtherPath as i32
        );
        assert_eq!(elsewhere.loaded_path, Some(other.display().to_string()));

        f.factory().unload_plugins(RUNNER).await?;
        assert_eq!(
            state(&f).await.state,
            InstalledPluginState::NotLoaded as i32
        );

        // The files stay until the next install's cleanup.
        f.app_module
            .runner_app
            .delete_runner(outcome.installed.runner_id.as_ref().unwrap())
            .await?;
        let files_only = state(&f).await;
        assert_eq!(files_only.state, InstalledPluginState::FilesOnly as i32);
        assert_eq!(files_only.runner_id, None);
        assert_eq!(files_only.artifact, outcome.installed.artifact);
        Ok(())
    })
}
