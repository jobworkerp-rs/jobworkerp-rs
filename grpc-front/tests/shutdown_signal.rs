//! The grpc-front binary stops on SIGTERM as on SIGINT: process managers
//! (systemd, Docker, Kubernetes) stop services with SIGTERM.

use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::ServerProcess;
use std::path::Path;
use std::time::Duration;

const STOP_TIMEOUT: Duration = Duration::from_secs(30);

fn assert_stops_cleanly_on(signal: &str) {
    let rdb_env = TEST_RUNTIME.block_on(infra::infra::test::rdb_env_for_child_process());
    let envs: Vec<(&str, &str)> = rdb_env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut front = ServerProcess::spawn(Path::new(env!("CARGO_BIN_EXE_grpc-front")), &envs);
    front.signal(signal);
    let status = front
        .wait_for_exit(STOP_TIMEOUT)
        .unwrap_or_else(|| panic!("SIG{signal} did not stop grpc-front:\n{}", front.log()));
    assert!(
        status.success(),
        "SIG{signal} must exit with 0, got {status:?}:\n{}",
        front.log()
    );
}

#[test]
fn sigterm_stops_the_front() {
    assert_stops_cleanly_on("TERM");
}

#[test]
fn sigint_stops_the_front() {
    assert_stops_cleanly_on("INT");
}
