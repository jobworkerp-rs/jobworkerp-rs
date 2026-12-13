//! Plugins installed through the app run on the worker, and an update
//! reaches workers that keep their runner instances (`use_static`).

use anyhow::{Context, Result, anyhow};
use app::app::plugin_install::header::InstallHeader;
use app::app::plugin_install::test::{artifact_for, start_install_test_app};
use app::app::plugin_install::{InstallHooks, InstallTestOptions, PluginInstallApp};
use app::module::AppModule;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_runner::runner::test_common::built_plugin;
use prost::bytes::Bytes;
use proto::jobworkerp::data::{ResponseType, RunnerId, StreamingType, WorkerData, WorkerId};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tests_with_worker::start_test_worker;

const RUNNER: &str = "WorkerInstalledTest";

async fn install(
    install: &Arc<PluginInstallApp>,
    package: &str,
    version: &str,
) -> Result<RunnerId> {
    let bytes = std::fs::read(built_plugin(package))?;
    let header = InstallHeader {
        plugin_id: "worker-install-test".to_string(),
        runner_name: RUNNER.to_string(),
        description: format!("{package} {version}"),
        artifact: artifact_for(&bytes, version, "libworker_install_test"),
    };
    let chunks = futures::stream::iter([Ok(Bytes::from(bytes))]);
    install
        .install(header, chunks)
        .await?
        .installed
        .runner_id
        .context("runner id")
}

async fn create_worker(app: &AppModule, runner_id: RunnerId, use_static: bool) -> Result<WorkerId> {
    app.worker_app
        .create(&WorkerData {
            name: format!(
                "{RUNNER}_{use_static}_{}",
                app.job_app.generate_job_id()?.value
            ),
            runner_id: Some(runner_id),
            use_static,
            response_type: ResponseType::Direct as i32,
            ..Default::default()
        })
        .await
}

/// The output of a job on `worker`: the name of the plugin version it ran.
async fn run(app: &AppModule, worker: &WorkerId) -> Result<String> {
    let (_, result, _) = app
        .job_app
        .enqueue_job(
            Arc::new(HashMap::new()),
            Some(worker),
            None,
            b"args".to_vec(),
            None,
            0,
            0,
            30_000,
            None,
            StreamingType::None,
            None,
            None,
        )
        .await?;
    let output = result
        .and_then(|r| r.data)
        .and_then(|d| d.output)
        .context("a direct result")?
        .items;
    Ok(String::from_utf8(output)?)
}

#[test]
fn installed_plugins_run_and_updates_reach_every_worker() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let test_app = start_install_test_app(
            PluginInstallConfig::default(),
            InstallTestOptions::default(),
        )
        .await?;
        let app = test_app.app_module.clone();
        let installer = test_app.installer().clone();
        let worker = start_test_worker(app.clone()).await?;

        let runner_id = install(&installer, "plugin_runner_install_test_v1", "1.0.0").await?;
        let fresh = create_worker(&app, runner_id, false).await?;
        let kept = create_worker(&app, runner_id, true).await?;
        assert_eq!(run(&app, &fresh).await?, "install_test_v1");
        assert_eq!(run(&app, &kept).await?, "install_test_v1");

        let updated = install(&installer, "plugin_runner_install_test_v2", "2.0.0").await?;
        assert_eq!(updated, runner_id);

        assert_eq!(run(&app, &fresh).await?, "install_test_v2");
        wait_for_output(&app, &kept, "install_test_v2").await?;
        worker.shutdown().await;
        Ok(())
    })
}

/// The static pool is dropped through an asynchronous notification, so a
/// static worker moves to `expected` some time after the install returns.
async fn wait_for_output(app: &AppModule, worker: &WorkerId, expected: &str) -> Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let output = run(app, worker).await?;
        if output == expected {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the static worker still runs {output}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// While the new version is loaded and before the row write, which then
/// fails, runs the first job of a static worker: its pool is built from the
/// new version.
#[derive(Default)]
struct JobBeforeFailedWrite {
    target: OnceLock<(Arc<AppModule>, WorkerId)>,
    output: OnceLock<String>,
}

#[tonic::async_trait]
impl InstallHooks for JobBeforeFailedWrite {
    async fn before_update(&self, _runner_id: &RunnerId) -> Result<()> {
        let (app, worker) = self.target.get().context("no static worker yet")?;
        let output = run(app, worker).await?;
        let _ = self.output.set(output);
        Err(anyhow!("the row write fails"))
    }
}

#[test]
fn a_rolled_back_update_does_not_stay_in_static_pools() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let hooks = Arc::new(JobBeforeFailedWrite::default());
        let test_app = start_install_test_app(
            PluginInstallConfig::default(),
            InstallTestOptions {
                hooks: Some(hooks.clone()),
                ..InstallTestOptions::default()
            },
        )
        .await?;
        let app = test_app.app_module.clone();
        let installer = test_app.installer().clone();
        let worker = start_test_worker(app.clone()).await?;

        let runner_id = install(&installer, "plugin_runner_install_test_v1", "1.0.0").await?;
        // No job yet: the pool is first built inside the update.
        let kept = create_worker(&app, runner_id, true).await?;
        let _ = hooks.target.set((app.clone(), kept));

        assert!(
            install(&installer, "plugin_runner_install_test_v2", "2.0.0")
                .await
                .is_err()
        );

        assert_eq!(
            hooks.output.get().map(String::as_str),
            Some("install_test_v2")
        );
        wait_for_output(&app, &kept, "install_test_v1").await?;
        worker.shutdown().await;
        Ok(())
    })
}

#[test]
fn a_forced_uninstall_drops_static_pools() -> Result<()> {
    use infra::infra::runner::rdb::RunnerRepository;
    use infra::infra::runner::rows::RunnerRow;
    use proto::jobworkerp::data::RunnerType;
    TEST_RUNTIME.block_on(async {
        let test_app = start_install_test_app(
            PluginInstallConfig::default(),
            InstallTestOptions::default(),
        )
        .await?;
        let app = test_app.app_module.clone();
        let installer = test_app.installer().clone();
        let worker = start_test_worker(app.clone()).await?;
        let runner_id = install(&installer, "plugin_runner_install_test_v1", "1.0.0").await?;
        let kept = create_worker(&app, runner_id, true).await?;
        assert_eq!(run(&app, &kept).await?, "install_test_v1");

        installer
            .uninstall("worker-install-test".to_string(), true)
            .await?;

        // A job right after fails before reaching the pool, as the runner is
        // gone. The same runner (id and name) on another version shows
        // whether the pool still holds the old one.
        let repository = &app
            .repositories
            .rdb_module
            .as_ref()
            .context("RDB repositories")?
            .runner_repository;
        let other_version = built_plugin("plugin_runner_install_test_v2").canonicalize()?;
        let definition = other_version.to_str().context("UTF-8 path")?;
        // Created, so the uninstall removed the row.
        assert!(
            repository
                .create(&RunnerRow {
                    id: runner_id.value,
                    name: RUNNER.to_string(),
                    description: String::new(),
                    definition: definition.to_string(),
                    r#type: RunnerType::Plugin as i32,
                    created_at: 0,
                })
                .await?
        );
        repository
            .load_plugin(Some(RUNNER), definition, false)
            .await?;
        wait_for_output(&app, &kept, "install_test_v2").await?;
        worker.shutdown().await;
        Ok(())
    })
}
