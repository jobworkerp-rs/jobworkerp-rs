//! A gRPC client of PluginService for the tests here: installs the small
//! test plugin and looks runners up.

use app::app::plugin_install::test::artifact_for;
use grpc_front::proto::jobworkerp::service::plugin_service_client::PluginServiceClient;
use grpc_front::proto::jobworkerp::service::runner_service_client::RunnerServiceClient;
use grpc_front::proto::jobworkerp::service::{
    InstallPluginHeader, InstallPluginRequest, InstallPluginResponse, RunnerNameRequest,
    UninstallPluginRequest, install_plugin_request,
};
use jobworkerp_runner::runner::test_common::built_plugin;
use proto::jobworkerp::data::Runner;
use tonic::Status;
use tonic::transport::Channel;

pub fn plugin() -> Vec<u8> {
    std::fs::read(built_plugin("plugin_runner_install_test_v1")).unwrap()
}

pub fn header(plugin_id: &str, runner_name: &str, bytes: &[u8]) -> InstallPluginHeader {
    InstallPluginHeader {
        plugin_id: plugin_id.to_string(),
        runner_name: runner_name.to_string(),
        description: "installed over gRPC".to_string(),
        artifact: Some(artifact_for(bytes, "1.0.0", "libgrpc_install_test")),
    }
}

pub fn header_message(header: InstallPluginHeader) -> InstallPluginRequest {
    InstallPluginRequest {
        request: Some(install_plugin_request::Request::Header(header)),
    }
}

pub fn chunk_messages(bytes: &[u8]) -> Vec<InstallPluginRequest> {
    bytes
        .chunks(1 << 20)
        .map(|chunk| InstallPluginRequest {
            request: Some(install_plugin_request::Request::Chunk(chunk.to_vec())),
        })
        .collect()
}

pub fn install_messages(plugin_id: &str, runner_name: &str) -> Vec<InstallPluginRequest> {
    let bytes = plugin();
    let mut messages = vec![header_message(header(plugin_id, runner_name, &bytes))];
    messages.extend(chunk_messages(&bytes));
    messages
}

pub async fn install(
    channel: &Channel,
    messages: Vec<InstallPluginRequest>,
) -> Result<InstallPluginResponse, Status> {
    PluginServiceClient::new(channel.clone())
        .install(futures::stream::iter(messages))
        .await
        .map(|r| r.into_inner())
}

pub async fn find_by_name(channel: &Channel, name: &str) -> Option<Runner> {
    RunnerServiceClient::new(channel.clone())
        .find_by_name(RunnerNameRequest {
            name: name.to_string(),
        })
        .await
        .unwrap()
        .into_inner()
        .data
}

pub async fn uninstall(
    channel: &Channel,
    plugin_id: &str,
    force: bool,
) -> Result<Option<i64>, Status> {
    PluginServiceClient::new(channel.clone())
        .uninstall(UninstallPluginRequest {
            plugin_id: plugin_id.to_string(),
            force,
        })
        .await
        .map(|r| r.into_inner().removed_runner_id.map(|id| id.value))
}

pub async fn find_installed_list(
    channel: &Channel,
) -> Vec<proto::jobworkerp::data::InstalledPlugin> {
    use futures::StreamExt;
    use grpc_front::proto::jobworkerp::service::FindInstalledPluginListRequest;
    PluginServiceClient::new(channel.clone())
        .find_installed_list(FindInstalledPluginListRequest {})
        .await
        .unwrap()
        .into_inner()
        .map(Result::unwrap)
        .collect()
        .await
}
