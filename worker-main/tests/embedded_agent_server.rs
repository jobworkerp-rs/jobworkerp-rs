//! The all-in-one binary runs Agent Server in the same process when
//! AGENT_SERVER_ENABLED is set, connected to its own gRPC server, and stops it
//! with the rest of the process.

use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::{ServerProcess, free_port};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

fn all_in_one() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_all-in-one"))
}

/// One HTTP/1.1 request; returns the status code and the body.
fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, WAIT).expect("connect to Agent Server");
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let status = response
        .split(' ')
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("not an HTTP response: {response}"));
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn agent_server_envs(addr: &str) -> Vec<(&'static str, String)> {
    vec![
        ("AGENT_SERVER_ENABLED", "true".to_owned()),
        ("AGENT_SERVER_ADDR", addr.to_owned()),
        ("AGENT_SERVER_AUTH_MODE", "local-no-token".to_owned()),
    ]
}

fn as_pairs<'a>(envs: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
    envs.iter().map(|(k, v)| (*k, v.as_str())).collect()
}

/// Starts the all-in-one and waits for its gRPC port. Agent Server binds before the gRPC server
/// starts, so its address is bound by then too.
fn spawn(envs: &[(&'static str, String)]) -> ServerProcess {
    ServerProcess::spawn(all_in_one(), &as_pairs(envs))
}

/// Starts the all-in-one without waiting, for a process expected to exit.
fn start(envs: &[(&'static str, String)]) -> ServerProcess {
    ServerProcess::start(all_in_one(), &as_pairs(envs))
}

fn local_addr() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], free_port()))
}

// The shared test RDB pool must live on TEST_RUNTIME (see CLAUDE.md).
#[test]
fn an_enabled_agent_server_uses_the_own_grpc_server_and_stops_with_the_process() {
    TEST_RUNTIME.block_on(async {
        let mut envs = infra::infra::test::rdb_env_for_child_process().await;
        let addr = local_addr();
        envs.extend(agent_server_envs(&addr.to_string()));
        let mut node = spawn(&envs);

        let (status, body) = http(addr, "GET", "/v1/tools", "");
        assert_eq!(status, 200, "{body}");
        assert_eq!(body, r#"{"tools":[]}"#);
        // Resolving the Worker needs the gRPC server: no endpoint was set, so
        // Agent Server reaches the one of this process, which has no worker 4242.
        let (status, body) = http(
            addr,
            "PUT",
            "/v1/tools/lookup",
            r#"{"description":"Looks up","workerId":4242,"method":"run","requiresApproval":true}"#,
        );
        assert_eq!(status, 400, "{body}\n{}", node.log());
        assert!(body.contains("worker 4242 was not found"), "{body}");

        node.signal("TERM");
        let status = node
            .wait_for_exit(WAIT)
            .unwrap_or_else(|| panic!("SIGTERM did not stop the all-in-one:\n{}", node.log()));
        assert!(status.success(), "{status:?}:\n{}", node.log());
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
    });
}

#[test]
fn agent_server_is_not_started_without_the_setting() {
    TEST_RUNTIME.block_on(async {
        let mut envs = infra::infra::test::rdb_env_for_child_process().await;
        let addr = local_addr();
        envs.push(("AGENT_SERVER_ADDR", addr.to_string()));
        let node = spawn(&envs);

        assert!(
            TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err(),
            "{}",
            node.log()
        );
    });
}

#[test]
fn an_invalid_agent_server_setting_stops_the_all_in_one_at_startup() {
    TEST_RUNTIME.block_on(async {
        let mut envs = infra::infra::test::rdb_env_for_child_process().await;
        envs.extend(agent_server_envs(&local_addr().to_string()));
        envs.push(("AGENT_SERVER_AUTH_MODE", "everyone".to_owned()));
        let mut node = start(&envs);

        let status = node
            .wait_for_exit(WAIT)
            .unwrap_or_else(|| panic!("the all-in-one kept running:\n{}", node.log()));
        assert!(!status.success(), "{}", node.log());
        assert!(
            node.log().contains("invalid Agent Server configuration"),
            "{}",
            node.log()
        );
        assert!(
            TcpStream::connect_timeout(&node.addr(), Duration::from_millis(200)).is_err(),
            "the gRPC server started:\n{}",
            node.log()
        );
    });
}

#[test]
fn an_agent_server_failing_after_startup_stops_the_whole_process() {
    TEST_RUNTIME.block_on(async {
        let mut envs = infra::infra::test::rdb_env_for_child_process().await;
        let directory = tempfile::tempdir().unwrap();
        // The registry is read only once the gRPC server answers, after the other services start.
        let registry = directory.path().join("tools.json");
        std::fs::write(&registry, "not a registry").unwrap();
        let addr = local_addr();
        envs.extend(agent_server_envs(&addr.to_string()));
        envs.push((
            "AGENT_SERVER_TOOL_REGISTRY_PATH",
            registry.display().to_string(),
        ));
        let mut node = start(&envs);

        let status = node
            .wait_for_exit(WAIT)
            .unwrap_or_else(|| panic!("the all-in-one kept running:\n{}", node.log()));
        assert!(!status.success(), "{}", node.log());
        assert!(
            node.log()
                .contains("could not load the Agent Server ToolRegistry"),
            "{}",
            node.log()
        );
        assert_cleaned_up(&node);
    });
}

#[test]
fn a_failing_grpc_server_stops_agent_server_and_the_process() {
    TEST_RUNTIME.block_on(async {
        let mut envs = infra::infra::test::rdb_env_for_child_process().await;
        // Another process holds the gRPC port. It accepts connections but never answers, so
        // Agent Server cannot reach a jobworkerp there either.
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        envs.extend(agent_server_envs(&local_addr().to_string()));
        envs.push(("GRPC_ADDR", occupied.local_addr().unwrap().to_string()));
        let mut node = start(&envs);

        // Shorter than Agent Server waits for the gRPC server: the failure must stop it at once.
        let status = node
            .wait_for_exit(Duration::from_secs(15))
            .unwrap_or_else(|| panic!("the all-in-one kept running:\n{}", node.log()));
        assert!(!status.success(), "{}", node.log());
        assert!(node.log().contains("gRPC server failed"), "{}", node.log());
        assert_cleaned_up(&node);
    });
}

/// The shutdown steps after the services (unregistering, waiting for jobs) also run when a
/// service failed, and the worker stops with the others instead of being cut off.
fn assert_cleaned_up(node: &ServerProcess) {
    let log = node.log();
    assert!(
        log.contains("waiting shutdown signal"),
        "the shutdown steps were skipped:\n{log}"
    );
    assert!(
        !log.contains("shutdown timeout - forcing exit"),
        "the worker did not stop with the other services:\n{log}"
    );
}
