//! PluginService: what it reports and how it refuses while installing is
//! unavailable, and that it is reachable over plain gRPC only.
//!
//! The servers here run without AUTH_TOKEN; run with `--test-threads=1`, as
//! the auth tests change it process-wide.

#[path = "support/test_server.rs"]
mod test_server;

use app::app::plugin_install::host_probe::{cuda_sonames, x86_64_level};
use app::app::plugin_install::{PluginInstallContext, PreparedPluginInstallContext};
use grpc_front::proto::jobworkerp::service::plugin_service_client::PluginServiceClient;
use grpc_front::proto::jobworkerp::service::{
    FindInstalledPluginListRequest, GetPluginInstallCapabilitiesRequest, InstallPluginHeader,
    InstallPluginRequest, UninstallPluginRequest, install_plugin_request,
};
use grpc_front::service::plugin::ERROR_DOMAIN;
use infra_utils::infra::test::TEST_RUNTIME;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_runner::runner::plugins::ffi::{PLUGIN_V2_ABI_MAJOR, PLUGIN_V2_ABI_MINOR};
use proto::jobworkerp::data::{
    PluginAbiVersion, PluginInstallCapabilities, PluginInstallUnavailableReason, StorageType,
};
use std::path::Path;
use test_server::{
    NO_PLUGINS_RUNNER_DIR, TestServer, WEB_ORIGIN, raw_http, reflect, reflected_services,
};
use tonic::transport::Channel;
use tonic::{Code, Status};
use tonic_reflection::pb::v1::server_reflection_request::MessageRequest;
use tonic_reflection::pb::v1::server_reflection_response::MessageResponse;
use tonic_types::StatusExt;

const GET_CAPABILITIES: &str = "/jobworkerp.service.PluginService/GetCapabilities";

fn client(channel: &Channel) -> PluginServiceClient<Channel> {
    PluginServiceClient::new(channel.clone())
}

async fn capabilities(channel: &Channel) -> PluginInstallCapabilities {
    client(channel)
        .get_capabilities(GetPluginInstallCapabilitiesRequest {})
        .await
        .expect("GetCapabilities")
        .into_inner()
}

/// The result of each RPC other than GetCapabilities, with an empty header
/// for Install.
async fn other_rpc_results(channel: &Channel) -> Vec<(&'static str, Result<(), Status>)> {
    let mut client = client(channel);
    let header = InstallPluginRequest {
        request: Some(install_plugin_request::Request::Header(
            InstallPluginHeader::default(),
        )),
    };
    vec![
        (
            "Install",
            client.install(tokio_stream::once(header)).await.map(|_| ()),
        ),
        (
            "Uninstall",
            client
                .uninstall(UninstallPluginRequest::default())
                .await
                .map(|_| ()),
        ),
        (
            "FindInstalledList",
            client
                .find_installed_list(FindInstalledPluginListRequest {})
                .await
                .map(|_| ()),
        ),
    ]
}

/// The code and ErrorInfo reason of a result that is an error.
fn error_of(rpc: &'static str, result: Result<(), Status>) -> (&'static str, Code, Option<String>) {
    let status = result.expect_err(rpc);
    let reason = status.get_details_error_info().map(|info| {
        assert_eq!(info.domain, ERROR_DOMAIN, "{rpc}");
        info.reason
    });
    (rpc, status.code(), reason)
}

async fn other_rpc_errors(channel: &Channel) -> Vec<(&'static str, Code, Option<String>)> {
    other_rpc_results(channel)
        .await
        .into_iter()
        .map(|(rpc, result)| error_of(rpc, result))
        .collect()
}

#[test]
fn a_server_with_install_disabled_reports_why_and_refuses_the_rest() {
    TEST_RUNTIME.block_on(async {
        let server = TestServer::start(false).await;
        let channel = server.channel().await;

        let capabilities = capabilities(&channel).await;
        assert!(!capabilities.enabled);
        assert_eq!(
            capabilities.unavailable_reason,
            Some(PluginInstallUnavailableReason::Disabled as i32)
        );
        assert_eq!(capabilities.target, env!("JOBWORKERP_BUILD_TARGET"));
        assert!(capabilities.target.contains('-'), "{}", capabilities.target);
        assert_eq!(
            capabilities.abi,
            Some(PluginAbiVersion {
                major: u32::from(PLUGIN_V2_ABI_MAJOR),
                minor: u32::from(PLUGIN_V2_ABI_MINOR),
            })
        );
        assert_eq!(
            capabilities.max_file_bytes,
            PluginInstallConfig::DEFAULT_MAX_BYTES
        );
        assert_eq!(capabilities.free_bytes, None);
        // The CPU is reported either way; the CUDA libraries only when installing.
        assert_eq!(capabilities.x86_64_level, x86_64_level());
        assert_eq!(
            capabilities.x86_64_level.is_some(),
            cfg!(target_arch = "x86_64")
        );
        assert_eq!(capabilities.cuda_libraries, None);

        for (rpc, code, reason) in other_rpc_errors(&channel).await {
            assert_eq!(code, Code::FailedPrecondition, "{rpc}");
            assert_eq!(reason.as_deref(), Some("DISABLED"), "{rpc}");
        }
    });
}

#[test]
fn a_scalable_server_reports_scalable() {
    TEST_RUNTIME.block_on(async {
        let scalable = PluginInstallContext::prepare(
            PluginInstallConfig {
                enabled: true,
                ..PluginInstallConfig::default()
            },
            NO_PLUGINS_RUNNER_DIR,
            StorageType::Scalable,
            true,
        )
        .unwrap();
        let server = TestServer::start_with(false, scalable).await;
        let channel = server.channel().await;

        let capabilities = capabilities(&channel).await;
        assert_eq!(
            capabilities.unavailable_reason,
            Some(PluginInstallUnavailableReason::Scalable as i32)
        );
        assert_eq!(capabilities.cuda_libraries, None);
        for (rpc, code, reason) in other_rpc_errors(&channel).await {
            assert_eq!(code, Code::FailedPrecondition, "{rpc}");
            assert_eq!(reason.as_deref(), Some("SCALABLE"), "{rpc}");
        }
    });
}

fn enabled_context(dir: &Path) -> PreparedPluginInstallContext {
    let config = PluginInstallConfig {
        enabled: true,
        dir: Some(dir.to_path_buf()),
        ..PluginInstallConfig::default()
    };
    PluginInstallContext::prepare(config, NO_PLUGINS_RUNNER_DIR, StorageType::Standalone, true)
        .unwrap()
}

#[test]
fn a_server_with_install_enabled_reports_free_space() {
    TEST_RUNTIME.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let server = TestServer::start_with(false, enabled_context(dir.path())).await;
        let channel = server.channel().await;

        let capabilities = capabilities(&channel).await;
        assert!(capabilities.enabled);
        assert_eq!(capabilities.unavailable_reason, None);
        assert!(capabilities.free_bytes.is_some_and(|bytes| bytes > 0));
        assert_eq!(capabilities.x86_64_level, x86_64_level());
        let cuda = capabilities.cuda_libraries;
        assert_eq!(cuda.is_some(), cfg!(target_os = "linux"), "{cuda:?}");
        let known = cuda_sonames();
        assert!(
            cuda.iter()
                .flat_map(|c| &c.loadable)
                .all(|s| known.contains(s)),
            "{cuda:?}"
        );

        let mut results = other_rpc_results(&channel).await;
        let (listing, listed) = results.pop().unwrap();
        assert_eq!(listing, "FindInstalledList");
        assert!(listed.is_ok(), "{listed:?}");
        let errors: Vec<_> = results
            .into_iter()
            .map(|(rpc, r)| error_of(rpc, r))
            .collect();
        assert_eq!(
            errors,
            vec![
                (
                    "Install",
                    Code::InvalidArgument,
                    Some("INVALID_HEADER".to_string())
                ),
                (
                    "Uninstall",
                    Code::NotFound,
                    Some("PLUGIN_NOT_FOUND".to_string())
                ),
            ]
        );
    });
}

#[test]
fn plain_grpc_reaches_the_service_with_or_without_grpc_web() {
    TEST_RUNTIME.block_on(async {
        for use_web in [false, true] {
            let server = TestServer::start(use_web).await;
            let channel = server.channel().await;

            assert!(!capabilities(&channel).await.enabled, "use_web={use_web}");
            let services = reflected_services(&channel).await.unwrap_or_default();
            assert!(
                services
                    .iter()
                    .any(|s| s == "jobworkerp.service.PluginService"),
                "use_web={use_web}: {services:?}"
            );
        }
    });
}

/// Whether the server's reflection answers `request` with file descriptors.
async fn reflects(channel: &Channel, request: MessageRequest) -> bool {
    matches!(
        reflect(channel, request).await,
        Some(MessageResponse::FileDescriptorResponse(files))
            if !files.file_descriptor_proto.is_empty()
    )
}

#[test]
fn the_error_details_are_described_by_reflection() {
    TEST_RUNTIME.block_on(async {
        let server = TestServer::start(false).await;
        let channel = server.channel().await;
        let symbol = |name: &str| MessageRequest::FileContainingSymbol(name.to_string());

        assert!(reflects(&channel, symbol("google.rpc.ErrorInfo")).await);
        // A client builds the type from its file's dependencies too.
        assert!(
            reflects(
                &channel,
                MessageRequest::FileByFilename("google/protobuf/duration.proto".to_string())
            )
            .await
        );
        assert!(reflects(&channel, symbol("jobworkerp.service.PluginService")).await);
        assert!(!reflects(&channel, symbol("google.rpc.NoSuchType")).await);
    });
}

#[test]
fn other_content_types_over_http2_are_refused_with_or_without_grpc_web() {
    use tonic::codegen::http::{Request, StatusCode, header::CONTENT_TYPE};
    use tower::ServiceExt;

    TEST_RUNTIME.block_on(async {
        for use_web in [false, true] {
            let server = TestServer::start(use_web).await;
            let channel = server.channel().await;
            for content_type in ["text/plain", "application/grpc-web+proto"] {
                let request = Request::post(format!("http://{}{GET_CAPABILITIES}", server.addr))
                    .header(CONTENT_TYPE, content_type)
                    .body(tonic::body::Body::empty())
                    .unwrap();
                let response = channel.clone().oneshot(request).await.unwrap();
                assert_eq!(
                    response.status(),
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "use_web={use_web}, {content_type}"
                );
            }
        }
    });
}

#[test]
fn browsers_cannot_reach_the_service_on_a_grpc_web_server() {
    TEST_RUNTIME.block_on(async {
        let server = TestServer::start(true).await;
        // Empty message: 1 flag byte + 4 length bytes.
        let body = [0u8; 5];
        let post = |content_type: &str| {
            format!(
                "POST {GET_CAPABILITIES} HTTP/1.1\r\nhost: {}\r\norigin: {WEB_ORIGIN}\r\n\
                 content-type: {content_type}\r\nx-grpc-web: 1\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n",
                server.addr,
                body.len()
            )
        };
        let preflight = format!(
            "OPTIONS {GET_CAPABILITIES} HTTP/1.1\r\nhost: {}\r\norigin: {WEB_ORIGIN}\r\n\
             access-control-request-method: POST\r\n\
             access-control-request-headers: content-type,x-grpc-web\r\n\
             connection: close\r\n\r\n",
            server.addr
        );
        for (what, request, body) in [
            ("gRPC-Web", post("application/grpc-web+proto"), &body[..]),
            ("text/plain", post("text/plain"), &body[..]),
            // What a page that reaches the server through DNS rebinding can
            // send: gRPC framing over HTTP/1.1, same-origin to the browser.
            ("gRPC over HTTP/1.1", post("application/grpc"), &body[..]),
            ("preflight", preflight, &[][..]),
        ] {
            let response = raw_http(server.addr, request, body).await;
            assert!(response.starts_with("http/1.1 415"), "{what}: {response}");
            assert!(
                !response.contains("access-control-allow-origin"),
                "{what}: {response}"
            );
        }
    });
}
