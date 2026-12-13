//! PluginService.Install and FindInstalledList over gRPC.
//!
//! The servers here run without AUTH_TOKEN; run with `--test-threads=1`, as
//! the auth tests change it process-wide.

// Shared by several test binaries, each using a part of it.
#[allow(dead_code)]
#[path = "support/plugin_install_client.rs"]
mod plugin_install_client;
#[allow(dead_code)]
#[path = "support/test_server.rs"]
mod test_server;

use app::app::plugin_install::test::{InstallTestApp, start_install_test_app};
use app::app::plugin_install::{InstallHooks, InstallTestOptions};
use grpc_front::proto::jobworkerp::service::InstallPluginRequest;
use grpc_front::proto::jobworkerp::service::plugin_service_client::PluginServiceClient;
use grpc_front::service::plugin::ERROR_DOMAIN;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use plugin_install_client::{
    chunk_messages, find_by_name, find_installed_list, header, header_message, install,
    install_messages, plugin, uninstall,
};
use proto::jobworkerp::data::{InstalledPluginState, ResponseType, WorkerData};
use std::sync::Arc;
use std::time::Duration;
use test_server::TestServer;
use tokio::sync::Notify;
use tonic::{Code, Status};
use tonic_types::StatusExt;

const PLUGIN_ID: &str = "grpc-install-test";
const RUNNER: &str = "GrpcInstalledTest";

struct Server {
    // Stopped before the install directory goes.
    server: TestServer,
    app: InstallTestApp,
}

async fn start(options: InstallTestOptions) -> Server {
    let app = start_install_test_app(PluginInstallConfig::default(), options)
        .await
        .unwrap();
    let server =
        TestServer::start_with_app(false, app.app_module.clone(), app.context.clone()).await;
    Server { server, app }
}

fn reason(status: &Status) -> Option<String> {
    status.get_details_error_info().map(|info| {
        assert_eq!(info.domain, ERROR_DOMAIN);
        info.reason
    })
}

#[test]
fn an_installed_runner_is_found_by_name_and_listed() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions::default()).await;
        let channel = s.server.channel().await;
        // A "not found" cached before the install must not hide the runner.
        assert!(find_by_name(&channel, RUNNER).await.is_none());

        let response = install(&channel, install_messages(PLUGIN_ID, RUNNER))
            .await
            .unwrap();

        assert!(!response.updated);
        let installed = response.installed.unwrap();
        let runner = find_by_name(&channel, RUNNER).await.expect("installed");
        assert_eq!(runner.id, installed.runner_id);
        let definition = runner.data.unwrap().definition;
        assert!(
            std::path::Path::new(&definition).starts_with(s.app.dir.path().canonicalize().unwrap()),
            "{definition}"
        );
        let listed = find_installed_list(&channel).await;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, InstalledPluginState::Loaded as i32);
        assert_eq!(listed[0], installed);
    });
}

#[test]
fn messages_out_of_order_are_unexpected() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions::default()).await;
        let channel = s.server.channel().await;
        let bytes = plugin();
        let first_header = header(PLUGIN_ID, RUNNER, &bytes);
        let chunks = chunk_messages(&bytes);
        let empty = InstallPluginRequest { request: None };
        for (what, messages) in [
            ("a chunk first", chunks.clone()),
            ("an empty message first", vec![empty.clone()]),
            (
                "a second header",
                vec![
                    header_message(first_header.clone()),
                    chunks[0].clone(),
                    header_message(first_header.clone()),
                ],
            ),
            (
                "an empty message after the header",
                vec![header_message(first_header.clone()), empty],
            ),
        ] {
            let status = install(&channel, messages).await.expect_err(what);
            assert_eq!(status.code(), Code::InvalidArgument, "{what}: {status:?}");
            assert_eq!(
                reason(&status).as_deref(),
                Some("UNEXPECTED_MESSAGE"),
                "{what}"
            );
        }
        assert!(find_by_name(&channel, RUNNER).await.is_none());
    });
}

#[test]
fn a_bad_header_is_invalid() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions::default()).await;
        let channel = s.server.channel().await;
        let bytes = plugin();
        let mut bad = header("../escape", RUNNER, &bytes);
        bad.artifact.as_mut().unwrap().file_name = "../libescape.so".to_string();
        let mut messages = vec![header_message(bad)];
        messages.extend(chunk_messages(&bytes));

        let status = install(&channel, messages).await.unwrap_err();

        assert_eq!(status.code(), Code::InvalidArgument);
        assert_eq!(reason(&status).as_deref(), Some("INVALID_HEADER"));
    });
}

#[test]
fn a_client_that_stops_sending_is_cut_off() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions {
            receive_timeout: Some(Duration::from_millis(300)),
            ..InstallTestOptions::default()
        })
        .await;
        let channel = s.server.channel().await;
        let bytes = plugin();
        for (what, sent) in [
            ("no header", vec![]),
            (
                "a header only",
                vec![header_message(header(PLUGIN_ID, RUNNER, &bytes))],
            ),
        ] {
            // The sender stays open: the stream neither ends nor sends.
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            for message in sent {
                tx.send(message).await.unwrap();
            }
            let status = tokio::time::timeout(
                Duration::from_secs(10),
                PluginServiceClient::new(channel.clone())
                    .install(tokio_stream::wrappers::ReceiverStream::new(rx)),
            )
            .await
            .unwrap_or_else(|_| panic!("{what}: not cut off"))
            .expect_err(what);

            assert_eq!(status.code(), Code::DeadlineExceeded, "{what}: {status:?}");
            assert_eq!(
                reason(&status).as_deref(),
                Some("RECEIVE_STALLED"),
                "{what}"
            );
            assert!(!has_partial_file(s.app.dir.path()), "{what}");
        }
    });
}

fn has_partial_file(dir: &std::path::Path) -> bool {
    std::fs::read_dir(dir).unwrap().any(|e| {
        let name = e.unwrap().file_name().into_string().unwrap();
        name.starts_with(".installing-") && name.ends_with(".part")
    })
}

#[test]
fn a_slow_client_does_not_hold_up_another_install() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions::default()).await;
        let channel = s.server.channel().await;
        let bytes = plugin();
        let (slow_tx, slow_rx) = tokio::sync::mpsc::channel(4);
        slow_tx
            .send(header_message(header(
                "slow-plugin",
                "SlowInstalled",
                &bytes,
            )))
            .await
            .unwrap();
        slow_tx
            .send(chunk_messages(&bytes[..4096]).remove(0))
            .await
            .unwrap();
        let slow_channel = channel.clone();
        let slow = tokio::spawn(async move {
            PluginServiceClient::new(slow_channel)
                .install(tokio_stream::wrappers::ReceiverStream::new(slow_rx))
                .await
        });
        // Wait until the slow install is receiving.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !has_partial_file(s.app.dir.path()) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the slow install did not start"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let other = tokio::time::timeout(
            Duration::from_secs(30),
            install(&channel, install_messages(PLUGIN_ID, RUNNER)),
        )
        .await
        .expect("held up by the slow client");

        assert!(other.is_ok(), "{other:?}");
        slow.abort();
        drop(slow_tx);
    });
}

/// Holds the commit once started, to drop the call meanwhile.
#[derive(Default)]
struct HeldCommit {
    started: Notify,
    release: Notify,
    finished: Notify,
}

#[tonic::async_trait]
impl InstallHooks for HeldCommitHooks {
    async fn commit_started(&self) {
        self.0.started.notify_one();
        self.0.release.notified().await;
    }
    async fn commit_finished(&self) {
        self.0.finished.notify_one();
    }
}

struct HeldCommitHooks(Arc<HeldCommit>);

#[test]
fn a_client_leaving_after_the_last_chunk_does_not_stop_the_commit() {
    TEST_RUNTIME.block_on(async {
        let held = Arc::new(HeldCommit::default());
        let s = start(InstallTestOptions {
            hooks: Some(Arc::new(HeldCommitHooks(held.clone()))),
            ..InstallTestOptions::default()
        })
        .await;
        let channel = s.server.channel().await;
        let call_channel = channel.clone();
        let call = tokio::spawn(async move {
            install(&call_channel, install_messages(PLUGIN_ID, RUNNER)).await
        });
        held.started.notified().await;

        // Dropping the call resets the stream; the server drops the handler.
        call.abort();
        let _ = call.await;
        // The reset reaches the server asynchronously; releasing at once
        // could let a commit tied to the handler finish before the drop.
        tokio::time::sleep(Duration::from_millis(500)).await;
        held.release.notify_one();
        tokio::time::timeout(Duration::from_secs(30), held.finished.notified())
            .await
            .expect("the commit did not finish");

        assert!(find_by_name(&channel, RUNNER).await.is_some());
    });
}

#[test]
fn a_runner_in_use_is_uninstalled_only_with_force() {
    TEST_RUNTIME.block_on(async {
        let s = start(InstallTestOptions::default()).await;
        let channel = s.server.channel().await;
        let installed = install(&channel, install_messages(PLUGIN_ID, RUNNER))
            .await
            .unwrap()
            .installed
            .unwrap();
        let runner_id = installed.runner_id.unwrap();
        let worker = format!("GrpcUninstallWorker_{}", runner_id.value);
        s.app
            .app_module
            .worker_app
            .create(&WorkerData {
                name: worker.clone(),
                runner_id: Some(runner_id),
                response_type: ResponseType::Direct as i32,
                ..Default::default()
            })
            .await
            .unwrap();
        // Found (and cached) before, gone after.
        assert!(find_by_name(&channel, RUNNER).await.is_some());

        let status = uninstall(&channel, PLUGIN_ID, false).await.unwrap_err();

        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        assert_eq!(reason(&status).as_deref(), Some("IN_USE"));
        let info = status.get_details_error_info().expect("ErrorInfo");
        assert_eq!(info.metadata["workers"], format!("[\"{worker}\"]"));
        assert_eq!(info.metadata["worker_count"], "1");
        assert!(find_by_name(&channel, RUNNER).await.is_some());

        let removed = uninstall(&channel, PLUGIN_ID, true).await.unwrap();

        assert_eq!(removed, Some(runner_id.value));
        assert!(find_by_name(&channel, RUNNER).await.is_none());
        assert!(find_installed_list(&channel).await.is_empty());
    });
}
