//! Uninstalls through the app, against the test database and loader.

use super::error::{PluginInstallError, PluginInstallErrorReason as Reason};
use super::install_tests::{Fixture, HeldCommit, PLUGIN_ID, RUNNER, V1, fixture};
use super::layout;
use super::*;
use crate::app::function::function_set::FunctionSetApp;
use infra::infra::runner::rows::RunnerWithSchema;
use infra_utils::infra::test::TEST_RUNTIME;
use proto::jobworkerp::data::{ResponseType, WorkerData};
use proto::jobworkerp::function::data::{
    FunctionId, FunctionSetData, FunctionSetId, FunctionUsing, function_id,
};

impl Fixture {
    async fn uninstall(&self, plugin_id: &str, force: bool) -> Result<UninstallOutcome> {
        self.install.uninstall(plugin_id.to_string(), force).await
    }

    fn has_plugin_dir(&self) -> bool {
        layout::has_plugin_dir(self.install.dir(), PLUGIN_ID)
    }

    /// A name no earlier run left in the shared test database.
    fn unique_name(&self, prefix: &str) -> String {
        format!(
            "{prefix}_{}",
            self.app_module.job_app.generate_job_id().unwrap().value
        )
    }

    async fn add_worker(&self, runner_id: RunnerId, use_static: bool) -> String {
        let name = self.unique_name("UninstallWorker");
        self.app_module
            .worker_app
            .create(&WorkerData {
                name: name.clone(),
                runner_id: Some(runner_id),
                use_static,
                response_type: ResponseType::Direct as i32,
                ..Default::default()
            })
            .await
            .unwrap();
        name
    }

    async fn add_function_set(&self, runner_id: RunnerId) -> (FunctionSetId, String) {
        let name = self.unique_name("UninstallSet");
        let id = self
            .app_module
            .function_set_app
            .create_function_set(&FunctionSetData {
                name: name.clone(),
                description: String::new(),
                category: 0,
                targets: vec![FunctionUsing {
                    function_id: Some(FunctionId {
                        id: Some(function_id::Id::RunnerId(runner_id)),
                    }),
                    using: None,
                }],
            })
            .await
            .unwrap();
        (id, name)
    }
}

fn error_of(result: Result<UninstallOutcome>) -> PluginInstallError {
    result
        .expect_err("uninstalled")
        .downcast::<PluginInstallError>()
        .expect("a plugin install error")
}

#[test]
fn an_uninstall_removes_the_runner_its_files_and_every_cached_view() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let runner_app = &f.app_module.runner_app;
        // Cached before, all must go.
        assert!(runner_app.find_runner(&id).await?.is_some());
        assert!(runner_app.find_runner_by_name(RUNNER).await?.is_some());
        let listed = |list: Vec<RunnerWithSchema>| list.iter().any(|r| r.id == Some(id));
        assert!(listed(runner_app.find_runner_all_list(false).await?));
        f.cache_descriptor(&id).await;

        let outcome = f.uninstall(PLUGIN_ID, false).await?;

        assert_eq!(outcome.removed_runner_id, Some(id));
        assert!(f.row(&id).await.is_none());
        assert_eq!(f.registered_path(RUNNER).await, None);
        assert!(!f.has_plugin_dir());
        assert!(f.holds_nothing());
        assert!(runner_app.find_runner(&id).await?.is_none());
        assert!(runner_app.find_runner_by_name(RUNNER).await?.is_none());
        assert!(!listed(runner_app.find_runner_all_list(false).await?));
        assert!(!f.descriptor_cached(&id).await);
        Ok(())
    })
}

#[test]
fn a_runner_without_install_json_is_uninstalled() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let definition = f.row(&id).await.unwrap().definition;
        std::fs::remove_file(Path::new(&definition).with_file_name(layout::INSTALL_JSON))?;

        let outcome = f.uninstall(PLUGIN_ID, false).await?;

        assert_eq!(outcome.removed_runner_id, Some(id));
        assert!(!f.has_plugin_dir());
        Ok(())
    })
}

#[test]
fn files_left_without_a_runner_are_uninstalled() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        f.repository().remove(&id).await?;
        assert!(f.has_plugin_dir());

        let outcome = f.uninstall(PLUGIN_ID, false).await?;

        assert_eq!(outcome.removed_runner_id, None);
        assert!(f.holds_nothing());
        Ok(())
    })
}

#[test]
fn a_runner_in_use_is_kept_unless_forced() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let worker = f.add_worker(id, false).await;
        let (set_id, set) = f.add_function_set(id).await;

        let error = error_of(f.uninstall(PLUGIN_ID, false).await);

        assert_eq!(error.reason, Reason::InUse);
        let names = |key: &str| -> Vec<String> {
            serde_json::from_str(&error.metadata[key]).expect("a JSON array")
        };
        assert_eq!(names("workers"), [worker]);
        assert_eq!(error.metadata["worker_count"], "1");
        assert_eq!(names("function_sets"), [set]);
        assert_eq!(error.metadata["function_set_count"], "1");
        assert!(f.row(&id).await.is_some());
        assert!(f.registered_path(RUNNER).await.is_some());
        assert!(f.has_plugin_dir());

        let outcome = f.uninstall(PLUGIN_ID, true).await?;

        assert_eq!(outcome.removed_runner_id, Some(id));
        assert!(f.row(&id).await.is_none());
        assert!(!f.has_plugin_dir());
        f.app_module
            .function_set_app
            .delete_function_set(&set_id)
            .await?;
        Ok(())
    })
}

#[test]
fn the_names_in_use_are_capped() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        for _ in 0..21 {
            f.add_worker(id, false).await;
        }

        let error = error_of(f.uninstall(PLUGIN_ID, false).await);

        let workers: Vec<String> = serde_json::from_str(&error.metadata["workers"])?;
        assert_eq!(workers.len(), 20);
        assert_eq!(error.metadata["worker_count"], "21");
        assert_eq!(error.metadata["function_sets"], "[]");
        assert_eq!(error.metadata["function_set_count"], "0");
        Ok(())
    })
}

#[test]
fn two_runners_on_one_plugin_are_ambiguous() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        let id = f.install_package(V1).await?.installed.runner_id.unwrap();
        let other = f
            .install
            .dir()
            .join(PLUGIN_ID)
            .join("fedcba9876543210")
            .join("libother.so");
        f.add_row("AnotherInstalledTest", other.to_str().unwrap())
            .await;

        let error = error_of(f.uninstall(PLUGIN_ID, true).await);

        assert_eq!(error.reason, Reason::AmbiguousRunner);
        assert!(f.row(&id).await.is_some());
        assert!(f.has_plugin_dir());
        Ok(())
    })
}

#[test]
fn an_unknown_or_malformed_plugin_id_is_not_found() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let f = fixture(InstallTestOptions::default()).await?;
        f.install_package(V1).await?;
        // Beside the install directory, where a malformed id would lead.
        let beside = tempfile::Builder::new()
            .prefix("uninstall-beside")
            .tempdir_in(f.install.dir().parent().unwrap())?;
        let beside_name = beside.path().file_name().unwrap().to_str().unwrap();
        let escaping = format!("../{beside_name}");

        for plugin_id in ["no-such-plugin", &escaping, ".lock", "", "Upper"] {
            let error = error_of(f.uninstall(plugin_id, true).await);
            assert_eq!(error.reason, Reason::PluginNotFound, "{plugin_id:?}");
        }
        assert!(beside.path().is_dir());
        assert!(f.has_plugin_dir());
        assert!(f.install.dir().join(".lock").exists());
        Ok(())
    })
}

#[test]
fn an_uninstall_goes_on_after_it_is_dropped() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let held = Arc::new(HeldCommit::default());
        let f = fixture(InstallTestOptions {
            hooks: Some(Arc::new(held.clone())),
            ..InstallTestOptions::default()
        })
        .await?;
        // The install holds on its commit too.
        let (installed, ()) = tokio::join!(f.install_package(V1), async {
            held.started.notified().await;
            held.release.notify_one();
            held.finished.notified().await;
        });
        let id = installed?.installed.runner_id.unwrap();

        {
            let uninstall = f.uninstall(PLUGIN_ID, false);
            tokio::pin!(uninstall);
            tokio::select! {
                _ = &mut uninstall => panic!("finished while held"),
                _ = held.started.notified() => {}
            }
            // Dropped here, as tonic drops a handler when its client leaves.
        }
        held.release.notify_one();
        tokio::time::timeout(Duration::from_secs(30), held.finished.notified())
            .await
            .expect("the uninstall did not finish");

        assert!(f.row(&id).await.is_none());
        assert!(!f.has_plugin_dir());
        Ok(())
    })
}
