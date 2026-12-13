//! What a restarted process finds: the app built again on the same database
//! and install directory (see [`InstallTestApp::restart`]).

use super::install_tests::{PLUGIN_ID, RUNNER, V1, V2, fixture, header, plugin_bytes};
use super::layout::tests::entries;
use super::receive::TEMP_PREFIX;
use super::*;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_runner::runner::test_common::link_built_plugin;
use std::path::PathBuf;

/// `package` placed as an installed version would be, without any row
/// pointing to it.
fn place_version(root: &Path, package: &str) -> PathBuf {
    let header = header(RUNNER, "0.0.0", &plugin_bytes(package));
    let dir = layout::version_dir(
        root,
        &InstalledLocation {
            plugin_id: header.plugin_id.clone(),
            sha16: header.sha16().to_string(),
        },
    );
    let placed = link_built_plugin(package, &dir);
    std::fs::rename(placed, dir.join(&header.artifact.file_name)).unwrap();
    dir
}

#[test]
fn an_installed_runner_is_loaded_from_its_row_after_a_restart() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let definition = f.row(&id).await.unwrap().definition;

        let f = f.restart(InstallTestOptions::default()).await?;

        assert_eq!(
            f.registered_path(RUNNER).await,
            Some(PathBuf::from(&definition))
        );
        let listed = f.install.find_installed_list().await?;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].state, InstalledPluginState::Loaded as i32);
        assert_eq!(listed[0].runner_id, Some(id));
        Ok(())
    })
}

#[test]
fn an_uninstalled_plugin_does_not_come_back_after_a_restart() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        f.install.uninstall(PLUGIN_ID.to_string(), false).await?;

        let f = f.restart(InstallTestOptions::default()).await?;

        assert!(f.row(&id).await.is_none());
        assert_eq!(f.registered_path(RUNNER).await, None);
        assert!(f.install.find_installed_list().await?.is_empty());
        assert!(f.holds_nothing());
        Ok(())
    })
}

#[test]
fn what_a_stopped_process_left_is_removed_at_startup() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let root = f.install.dir().to_path_buf();
        let library = PathBuf::from(f.row(&id).await.unwrap().definition);
        let version = library.parent().unwrap().to_path_buf();
        let elsewhere = tempfile::tempdir()?;
        std::fs::write(root.join(format!("{TEMP_PREFIX}a.part")), b"x")?;
        std::fs::create_dir_all(root.join(format!("{TEMP_PREFIX}work")).join("inner"))?;
        std::fs::write(version.join(format!("{TEMP_PREFIX}json")), b"{")?;
        let unreferenced = place_version(&root, V2);
        std::fs::create_dir(root.join("empty-plugin"))?;
        std::fs::create_dir(root.join("Upper"))?;
        std::os::unix::fs::symlink(elsewhere.path(), root.join("linked"))?;

        let f = f.restart(InstallTestOptions::default()).await?;

        assert_eq!(entries(&root), [".lock", "Upper", PLUGIN_ID, "linked"]);
        assert_eq!(
            f.versions(),
            [version.file_name().unwrap().to_str().unwrap()]
        );
        assert!(!unreferenced.exists());
        let library_name = library.file_name().unwrap().to_str().unwrap();
        assert_eq!(entries(&version), [layout::INSTALL_JSON, library_name]);
        assert!(elsewhere.path().exists());
        Ok(())
    })
}

#[test]
fn an_update_stopped_before_its_row_was_written_keeps_the_old_version() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let old = f.row(&id).await.unwrap().definition;
        // The new version placed (and loaded), the row not written yet.
        let new_version = place_version(f.install.dir(), V2);

        let f = f.restart(InstallTestOptions::default()).await?;

        assert_eq!(f.registered_path(RUNNER).await, Some(PathBuf::from(&old)));
        assert!(!new_version.exists());
        assert!(Path::new(&old).is_file());
        Ok(())
    })
}

#[test]
fn an_update_stopped_after_its_row_was_written_keeps_the_new_version() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        f.install_package(V1).await?;
        let bytes = plugin_bytes(V2);
        let updated = f.install(header(RUNNER, "2.0.0", &bytes), bytes).await?;
        let id = updated.installed.runner_id.unwrap();
        let new = f.row(&id).await.unwrap().definition;
        // The old version's directory not removed yet.
        let old_version = place_version(f.install.dir(), V1);

        let f = f.restart(InstallTestOptions::default()).await?;

        assert_eq!(f.registered_path(RUNNER).await, Some(PathBuf::from(&new)));
        assert!(!old_version.exists());
        assert!(Path::new(&new).is_file());
        Ok(())
    })
}

#[test]
fn a_restart_refuses_while_the_installer_is_held() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app = test::start_install_test_app(
            PluginInstallConfig::default(),
            InstallTestOptions::default(),
        )
        .await?;
        let held = app.installer().clone();

        let error = app
            .restart(InstallTestOptions::default())
            .await
            .err()
            .expect("refused");

        assert!(error.to_string().contains("held"), "{error:#}");
        drop(held);
        Ok(())
    })
}
