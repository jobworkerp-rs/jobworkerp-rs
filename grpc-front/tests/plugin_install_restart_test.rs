//! Installed plugins across restarts of the grpc-front process: a restarted
//! process loads what the runner rows point to, its plugin directory scan
//! does not register the installed files, and an uninstalled plugin does
//! not come back.

#[allow(dead_code)]
#[path = "support/plugin_install_client.rs"]
mod plugin_install_client;

use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::ServerProcess;
use jobworkerp_runner::runner::test_common::temp_dir_beside_built_plugins;
use plugin_install_client::{
    find_by_name, find_installed_list, install, install_messages, uninstall,
};
use proto::jobworkerp::data::InstalledPluginState;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tonic::transport::{Channel, Endpoint};

const EXIT_TIMEOUT: Duration = Duration::from_secs(30);
/// The name the test plugin gives itself, under which a directory scan
/// would register it.
const SELF_DECLARED_NAME: &str = "install_test_v1";

/// The settings both processes share: one database and one install
/// directory, as a restarted server has.
struct Deployment {
    db_env: Vec<(&'static str, String)>,
    install_dir: tempfile::TempDir,
    // Holds the SQLite file, when that is the database.
    _db_dir: tempfile::TempDir,
}

impl Deployment {
    fn new() -> Self {
        let db_dir = tempfile::tempdir().unwrap();
        let mut db_env = TEST_RUNTIME.block_on(infra::infra::test::rdb_env_for_child_process());
        if db_env.is_empty() {
            db_env.push((
                "SQLITE_URL",
                format!(
                    "sqlite://{}?mode=rwc",
                    db_dir.path().join("jobworkerp.sqlite3").display()
                ),
            ));
        }
        Self {
            db_env,
            // dlopen needs a file system mounted with exec, which /tmp may not be.
            install_dir: temp_dir_beside_built_plugins(),
            _db_dir: db_dir,
        }
    }

    fn start(&self, plugins_runner_dir: Option<&Path>) -> ServerProcess {
        let install_dir = self.install_dir.path().display().to_string();
        let plugins_runner_dir = plugins_runner_dir.map(|d| d.display().to_string());
        let mut envs: Vec<(&str, &str)> =
            self.db_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        envs.push(("PLUGIN_INSTALL_ENABLED", "true"));
        envs.push(("PLUGIN_INSTALL_DIR", &install_dir));
        if let Some(dir) = &plugins_runner_dir {
            envs.push(("PLUGINS_RUNNER_DIR", dir));
        }
        ServerProcess::spawn(Path::new(env!("CARGO_BIN_EXE_grpc-front")), &envs)
    }
}

/// Runs `f` with a channel to `server`, closed before the server is
/// stopped, so that its graceful shutdown does not wait on the connection.
fn with_channel<T>(server: &ServerProcess, f: impl AsyncFnOnce(&Channel) -> T) -> T {
    TEST_RUNTIME.block_on(async {
        let channel = Endpoint::from_shared(server.url())
            .unwrap()
            .connect()
            .await
            .unwrap();
        f(&channel).await
    })
}

fn stop(mut server: ServerProcess) {
    server.signal("TERM");
    let status = server
        .wait_for_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("the server did not stop:\n{}", server.log()));
    assert!(status.success(), "{status:?}\n{}", server.log());
}

#[test]
fn installed_plugins_survive_a_restart_and_uninstalled_ones_do_not() {
    let deployment = Deployment::new();
    // Rows of a failed earlier run may stay in a shared MySQL database.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let plugin_id = format!("restart-test-{unique}");
    let runner = format!("RestartTest{unique}");

    let first = deployment.start(None);
    let (runner_id, definition) = with_channel(&first, async |channel| {
        let response = install(channel, install_messages(&plugin_id, &runner))
            .await
            .unwrap();
        let runner_id = response.installed.unwrap().runner_id.unwrap();
        let definition = find_by_name(channel, &runner)
            .await
            .expect("installed")
            .data
            .unwrap()
            .definition;
        (runner_id, PathBuf::from(definition))
    });
    stop(first);

    // A link into the install directory, which the scan must leave alone.
    let scanned = tempfile::tempdir().unwrap();
    let link = scanned.path().join(format!(
        "{}linked{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::os::unix::fs::symlink(&definition, &link).unwrap();
    let second = deployment.start(Some(scanned.path()));
    with_channel(&second, async |channel| {
        let found = find_by_name(channel, &runner).await.expect("loaded again");
        assert_eq!(found.id, Some(runner_id));
        let listed = find_installed_list(channel).await;
        let ours: Vec<_> = listed.iter().filter(|p| p.plugin_id == plugin_id).collect();
        assert_eq!(ours.len(), 1, "{listed:?}");
        assert_eq!(ours[0].state, InstalledPluginState::Loaded as i32);
        let scanned_runner = find_by_name(channel, SELF_DECLARED_NAME)
            .await
            .and_then(|r| r.data)
            .map(|d| d.definition);
        assert_ne!(scanned_runner, Some(link.display().to_string()));

        let removed = uninstall(channel, &plugin_id, false).await.unwrap();
        assert_eq!(removed, Some(runner_id.value));
    });
    // The scan's own account: in a shared database, a row of the plugin's
    // name left by other tests could hide what the scan loaded.
    let log = second.log();
    assert!(
        log.contains(&format!("skipping plugin file {}", link.display())),
        "{log}"
    );
    assert!(
        !log.contains(&format!("plugin file: {}", link.display())),
        "{log}"
    );
    stop(second);

    let third = deployment.start(Some(scanned.path()));
    with_channel(&third, async |channel| {
        assert!(find_by_name(channel, &runner).await.is_none());
        let listed = find_installed_list(channel).await;
        assert!(
            listed.iter().all(|p| p.plugin_id != plugin_id),
            "{listed:?}"
        );
    });
    stop(third);
    assert!(!deployment.install_dir.path().join(&plugin_id).exists());
}
