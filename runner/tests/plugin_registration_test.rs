//! Snapshot and restore of a plugin's registration in the loader, used to
//! undo a failed version switch without loading anything again.

use jobworkerp_runner::runner::plugins::{PluginRegistration, Plugins};
use jobworkerp_runner::runner::test_common::{
    built_plugin, link_built_plugin, temp_dir_beside_built_plugins,
};
use std::path::{Path, PathBuf};

const NAME: &str = "RegistrationTestPlugin";

fn cancel_test_plugin() -> PathBuf {
    built_plugin("plugin_runner_cancel_test")
}

fn other_plugin() -> PathBuf {
    built_plugin("plugin_runner_test")
}

async fn register(plugins: &Plugins, path: &Path) -> PluginRegistration {
    plugins
        .load_plugin_file(Some(NAME), path.to_str().unwrap(), false)
        .await
        .expect("register the plugin");
    plugins
        .plugin_registration(NAME)
        .await
        .expect("registration just made")
}

async fn can_create_runner(plugins: &Plugins) -> bool {
    plugins
        .runner_plugins()
        .read()
        .await
        .find_plugin_runner_by_name(NAME)
        .await
        .is_some()
}

#[tokio::test]
async fn a_replaced_registration_is_restored_from_its_snapshot() {
    let plugins = Plugins::new();
    let original = register(&plugins, &cancel_test_plugin()).await;
    assert_eq!(original.path, cancel_test_plugin());

    let (metadata, snapshot) = plugins
        .replace_plugin(NAME, &other_plugin())
        .await
        .expect("replace the plugin");
    assert_eq!(metadata.name, NAME);
    assert_eq!(snapshot.as_ref(), Some(&original));
    assert_eq!(
        plugins.plugin_registration(NAME).await.map(|r| r.path),
        Some(other_plugin())
    );

    assert!(
        plugins
            .restore_plugin_registration(NAME, &other_plugin(), snapshot)
            .await
    );
    assert_eq!(plugins.plugin_registration(NAME).await, Some(original));
    assert!(can_create_runner(&plugins).await);
}

#[tokio::test]
async fn a_registration_is_restored_after_its_file_is_gone() {
    let dir = temp_dir_beside_built_plugins();
    let link = link_built_plugin("plugin_runner_cancel_test", dir.path());

    let plugins = Plugins::new();
    let original = register(&plugins, &link).await;
    let (_, snapshot) = plugins
        .replace_plugin(NAME, &other_plugin())
        .await
        .expect("replace the plugin");
    std::fs::remove_file(&link).expect("remove the link");

    assert!(
        plugins
            .restore_plugin_registration(NAME, &other_plugin(), snapshot)
            .await
    );
    assert_eq!(plugins.plugin_registration(NAME).await, Some(original));
    assert!(can_create_runner(&plugins).await);
}

#[tokio::test]
async fn restoring_an_empty_snapshot_removes_the_registration() {
    let plugins = Plugins::new();
    let (_, snapshot) = plugins
        .replace_plugin(NAME, &cancel_test_plugin())
        .await
        .expect("register through replace");
    assert_eq!(snapshot, None);

    assert!(
        plugins
            .restore_plugin_registration(NAME, &cancel_test_plugin(), None)
            .await
    );
    assert_eq!(plugins.plugin_registration(NAME).await, None);
    assert!(!can_create_runner(&plugins).await);
}

#[tokio::test]
async fn a_registration_changed_by_someone_else_is_left_alone() {
    let plugins = Plugins::new();
    let current = register(&plugins, &other_plugin()).await;

    // This call installed cancel_test, but the name now points elsewhere.
    assert!(
        !plugins
            .restore_plugin_registration(NAME, &cancel_test_plugin(), None)
            .await
    );
    assert_eq!(plugins.plugin_registration(NAME).await, Some(current));
}

#[tokio::test]
async fn nothing_is_restored_when_the_name_is_not_registered() {
    let plugins = Plugins::new();
    let snapshot = PluginRegistration {
        name: NAME.to_string(),
        description: "gone".to_string(),
        path: cancel_test_plugin(),
    };
    assert!(
        !plugins
            .restore_plugin_registration(NAME, &other_plugin(), Some(snapshot))
            .await
    );
    assert_eq!(plugins.plugin_registration(NAME).await, None);
}

/// Replaces the registration with `path`, expecting the replace to fail and
/// leave the registration it found.
async fn assert_failed_replace_keeps_registration(path: &Path) {
    let plugins = Plugins::new();
    let original = register(&plugins, &cancel_test_plugin()).await;

    let result = plugins.replace_plugin(NAME, path).await;

    assert!(result.is_err(), "replace with {path:?} succeeded");
    assert_eq!(plugins.plugin_registration(NAME).await, Some(original));
    assert!(can_create_runner(&plugins).await);
}

#[tokio::test]
async fn a_replace_with_a_missing_file_keeps_the_previous_registration() {
    assert_failed_replace_keeps_registration(Path::new("/nonexistent/libplugin.so")).await;
}

#[tokio::test]
async fn a_replace_with_a_library_that_cannot_be_opened_keeps_the_previous_registration() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).expect("create temp dir");
    let broken = dir.path().join(format!(
        "{}broken{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::write(&broken, b"not a shared library").expect("write the broken library");
    assert_failed_replace_keeps_registration(&broken).await;
}

#[tokio::test]
async fn a_replace_with_a_plugin_that_fails_to_start_keeps_the_previous_registration() {
    // Opens fine, but its V2 constructor panics, so reading its name fails
    // after the library is loaded.
    assert_failed_replace_keeps_registration(&built_plugin("plugin_runner_panic_ctor_test")).await;
}
