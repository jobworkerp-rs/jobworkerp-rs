//! RunnerService.Delete over gRPC: the static workers of a deleted runner
//! are told to drop the runner instances they keep.

// Shared by several test binaries, each using a part of it.
#[allow(dead_code)]
#[path = "support/test_server.rs"]
mod test_server;

use app::module::test::create_rdb_chan_test_app;
use grpc_front::proto::jobworkerp::service::CreateRunnerRequest;
use grpc_front::proto::jobworkerp::service::runner_service_client::RunnerServiceClient;
use infra::infra::worker::pubsub::UseChanWorkerPubSubRepository;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use jobworkerp_runner::runner::test_common::built_plugin;
use proto::jobworkerp::data::{ResponseType, RunnerType, Worker, WorkerData};
use std::sync::Arc;
use std::time::Duration;
use test_server::{TestServer, install_disabled};

#[test]
fn deleting_a_runner_releases_its_static_workers() {
    TEST_RUNTIME.block_on(async {
        let app_module = Arc::new(create_rdb_chan_test_app(false, false).await.unwrap());
        let plugin_install = install_disabled().start(&app_module).await.unwrap();
        let server = TestServer::start_with_app(false, app_module.clone(), plugin_install).await;
        let mut client = RunnerServiceClient::new(server.channel().await);
        let runner_id = client
            .create(CreateRunnerRequest {
                name: "DeletedWithStaticWorker".to_string(),
                description: String::new(),
                runner_type: RunnerType::Plugin as i32,
                definition: built_plugin("plugin_runner_cancel_test")
                    .canonicalize()
                    .unwrap()
                    .display()
                    .to_string(),
            })
            .await
            .unwrap()
            .into_inner()
            .id
            .unwrap();
        let kept = app_module
            .worker_app
            .create(&WorkerData {
                name: format!("StaticOfDeleted_{}", runner_id.value),
                runner_id: Some(runner_id),
                use_static: true,
                response_type: ResponseType::Direct as i32,
                ..Default::default()
            })
            .await
            .unwrap();
        let mut released = app_module
            .repositories
            .rdb_module
            .as_ref()
            .unwrap()
            .chan_worker_pubsub_repository()
            .subscribe()
            .await;

        assert!(
            client
                .delete(runner_id)
                .await
                .unwrap()
                .into_inner()
                .is_success
        );

        let message = tokio::time::timeout(Duration::from_secs(5), released.recv())
            .await
            .expect("no release")
            .unwrap();
        let notified: Worker = ProstMessageCodec::deserialize_message(&message).unwrap();
        assert_eq!(notified.id, Some(kept));
    });
}
