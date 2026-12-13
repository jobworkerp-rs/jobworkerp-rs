/// A plugin library of this workspace's `plugins/` built by
/// `cargo build --workspace`, from the profile the tests run in (as
/// `TEST_PLUGIN_DIR` does), whether the tests run in the workspace root or
/// in a crate directory.
#[cfg(any(test, feature = "test-utils"))]
pub fn built_plugin(package: &str) -> std::path::PathBuf {
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let file = library_file_name(package);
    ["..", "."]
        .iter()
        .map(|root| std::path::PathBuf::from(format!("{root}/target/{profile}/{file}")))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{file} not found; run `cargo build --workspace` first"))
}

/// The file name of the library `stem` on this host, e.g. `libstem.so`.
#[cfg(any(test, feature = "test-utils"))]
pub fn library_file_name(stem: &str) -> String {
    format!(
        "{}{stem}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )
}

/// A temporary directory on the file system of the built plugins, so that
/// [`link_built_plugin`] can link instead of copying a debug build of
/// several hundred MB. The plugin directory scans of the tests do not look
/// into subdirectories, so it does not add plugins to them.
#[cfg(any(test, feature = "test-utils"))]
pub fn temp_dir_beside_built_plugins() -> tempfile::TempDir {
    let built = built_plugin("plugin_runner_cancel_test");
    tempfile::tempdir_in(built.parent().expect("target directory"))
        .expect("create a temp dir beside the built plugins")
}

/// Places [`built_plugin`]`(package)` in `dir` (created if missing) under its
/// own file name, as a path of its own: a hard link, or a copy across file
/// systems.
#[cfg(any(test, feature = "test-utils"))]
pub fn link_built_plugin(package: &str, dir: &std::path::Path) -> std::path::PathBuf {
    let source = built_plugin(package);
    std::fs::create_dir_all(dir).expect("create the plugin directory");
    let placed = dir.join(source.file_name().expect("library file name"));
    std::fs::hard_link(&source, &placed)
        .or_else(|_| std::fs::copy(&source, &placed).map(|_| ()))
        .expect("place the plugin");
    placed
}

#[cfg(any(test, feature = "test-utils"))]
pub mod mock {
    use super::super::cancellation::{CancellationSetupResult, RunnerCancellationManager};
    use anyhow::Result;
    use async_trait::async_trait;
    use proto::jobworkerp::data::{JobData, JobId};
    use tokio_util::sync::CancellationToken;

    /// Common MockCancellationManager for testing
    #[derive(Debug)]
    pub struct MockCancellationManager {
        token: Option<CancellationToken>,
    }

    impl Default for MockCancellationManager {
        fn default() -> Self {
            Self::new()
        }
    }

    impl MockCancellationManager {
        pub fn new_with_token(token: CancellationToken) -> Self {
            Self { token: Some(token) }
        }

        pub fn new() -> Self {
            Self { token: None }
        }
    }

    #[async_trait]
    impl RunnerCancellationManager for MockCancellationManager {
        async fn setup_monitoring(
            &mut self,
            _job_id: &JobId,
            _job_data: &JobData,
        ) -> Result<CancellationSetupResult> {
            Ok(CancellationSetupResult::MonitoringStarted)
        }

        async fn cleanup_monitoring(&mut self) -> Result<()> {
            Ok(())
        }

        async fn get_token(&self) -> CancellationToken {
            self.token.clone().unwrap_or_default()
        }

        fn is_cancelled(&self) -> bool {
            self.token.as_ref().is_some_and(|t| t.is_cancelled())
        }
    }
}
