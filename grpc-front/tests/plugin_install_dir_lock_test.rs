//! Only one process uses a PLUGIN_INSTALL_DIR at a time: each deletes the
//! installed files no runner of its own points to, so a second process on
//! the same directory would delete the first one's plugins.

use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::ServerProcess;
use std::path::Path;
use std::time::Duration;

const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

fn start_front(install_dir: &Path) -> ServerProcess {
    let rdb_env = TEST_RUNTIME.block_on(infra::infra::test::rdb_env_for_child_process());
    let install_dir = install_dir.display().to_string();
    let mut envs: Vec<(&str, &str)> = rdb_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    envs.push(("PLUGIN_INSTALL_ENABLED", "true"));
    envs.push(("PLUGIN_INSTALL_DIR", &install_dir));
    ServerProcess::start(Path::new(env!("CARGO_BIN_EXE_grpc-front")), &envs)
}

#[test]
fn a_second_front_on_the_same_install_dir_does_not_start() {
    // Outside both processes' workspaces, as a shared directory would be.
    let install_dir = tempfile::tempdir().unwrap();
    let mut first = start_front(install_dir.path());
    first.wait_until_listening();

    let mut second = start_front(install_dir.path());
    let status = second
        .wait_for_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("the second front kept running:\n{}", second.log()));
    assert!(!status.success(), "{status:?}");
    assert!(
        second.log().contains("in use by another process"),
        "{}",
        second.log()
    );
    assert!(
        first.wait_for_exit(Duration::ZERO).is_none(),
        "the first front stopped:\n{}",
        first.log()
    );

    // The lock goes with the process, even one that is killed, so the
    // directory can be used again.
    first.signal("KILL");
    first
        .wait_for_exit(EXIT_TIMEOUT)
        .unwrap_or_else(|| panic!("the first front did not stop:\n{}", first.log()));
    start_front(install_dir.path()).wait_until_listening();
}
