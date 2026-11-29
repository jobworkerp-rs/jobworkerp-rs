//! The all-in-one binary registers itself with a conductor when
//! CONDUCTOR_URL is set, reports its host through WorkerInstanceService, and
//! unregisters when it stops.

use grpc_front::proto::jobworkerp::service::FindInstanceListRequest;
use grpc_front::proto::jobworkerp::service::worker_instance_service_client::WorkerInstanceServiceClient;
use grpc_front::proto::jobworkerp_outbound::registry::v1::NodeKind;
use grpc_front::registration::testing::{Call, Recorder, start};
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::test_process::ServerProcess;
use std::path::Path;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(30);

async fn wait_until(what: &str, process: &ServerProcess, mut done: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !done() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}:\n{}",
            process.log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// The shared test RDB pool must live on TEST_RUNTIME (see CLAUDE.md).
#[test]
fn an_all_in_one_registers_reports_its_host_and_unregisters() {
    TEST_RUNTIME.block_on(registers_reports_its_host_and_unregisters());
}

async fn registers_reports_its_host_and_unregisters() {
    let rdb_env = infra::infra::test::rdb_env_for_child_process().await;
    let recorder = Recorder::default();
    let conductor = start(recorder.clone()).await;
    let conductor_url = format!("http://{conductor}");
    let mut envs = vec![
        ("CONDUCTOR_URL", conductor_url.as_str()),
        ("CONDUCTOR_JOIN_TOKEN", "secret"),
        ("CONDUCTOR_NODE_NAME", "test-node"),
        ("WORKER_INSTANCE_LABELS", "role=test"),
        ("WORKER_INSTANCE_HEARTBEAT_INTERVAL_SEC", "1"),
    ];
    envs.extend(rdb_env.iter().map(|(k, v)| (*k, v.as_str())));
    let mut node = ServerProcess::spawn(Path::new(env!("CARGO_BIN_EXE_all-in-one")), &envs);

    wait_until("a registration", &node, || {
        recorder.count(|call| matches!(call, Call::Register(_))) > 0
    })
    .await;
    let Call::Register(register) = &recorder.calls()[0] else {
        panic!("{:?}", recorder.calls());
    };
    assert_eq!(register.name, "test-node");
    assert_eq!(register.kind, NodeKind::Standalone as i32);
    assert_eq!(
        register.url,
        node.url(),
        "a specific listen address is the node URL"
    );

    let mut client = WorkerInstanceServiceClient::connect(node.url())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + WAIT;
    let instance = loop {
        let mut stream = client
            .find_list(FindInstanceListRequest::default())
            .await
            .unwrap()
            .into_inner();
        let mut instances = Vec::new();
        while let Some(instance) = stream.message().await.unwrap() {
            instances.push(instance);
        }
        let reported = instances.into_iter().find(|instance| {
            instance
                .data
                .as_ref()
                .is_some_and(|data| data.host_status.is_some())
        });
        if let Some(instance) = reported {
            break instance;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no instance reported its host status:\n{}",
            node.log()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    let data = instance.data.unwrap();
    let host_info = data.host_info.expect("the host info is registered");
    assert!(host_info.cpu_cores > 0, "{host_info:?}");
    assert!(host_info.memory_total_bytes > 0, "{host_info:?}");
    assert_eq!(
        host_info.labels.get("role").map(String::as_str),
        Some("test")
    );
    assert!(data.host_status.unwrap().updated_at > 0);

    node.signal("TERM");
    let status = node
        .wait_for_exit(WAIT)
        .unwrap_or_else(|| panic!("SIGTERM did not stop the all-in-one:\n{}", node.log()));
    assert!(status.success(), "{status:?}:\n{}", node.log());
    let calls = recorder.calls();
    let Some(Call::Unregister(unregister)) = calls.last() else {
        panic!("no unregister after SIGTERM: {calls:?}\n{}", node.log());
    };
    assert_eq!(unregister.registrar_id, register.registrar_id);
}
