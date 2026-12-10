//! Verifies that `AUTH_TOKEN` protects every business gRPC service (not only selected RPCs)
//! while health and reflection stay open, for both plain gRPC and gRPC-Web.
//!
//! `AUTH_TOKEN` is process-global, so run with `--test-threads=1`.

use app::module::test::create_rdb_chan_test_app;
use grpc_front::front::server::start_server_with_shutdown;
use grpc_utils::GrpcWebCorsOrigins;
use infra_utils::infra::test::TEST_RUNTIME;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tonic::Code;
use tonic::codegen::http::uri::PathAndQuery;
use tonic::transport::{Channel, Endpoint};

const TOKEN: &str = "integration-test-token";
const AUTH_HEADER: &str = "jobworkerp-auth";
const WEB_ORIGIN: &str = "http://localhost:5173";

/// Unary RPCs that are safe to call with an empty message against the test database.
const UNARY_RPCS: &[&str] = &[
    "/jobworkerp.service.WorkerService/Create",
    "/jobworkerp.service.WorkerService/Delete",
    "/jobworkerp.service.WorkerService/Find",
    "/jobworkerp.service.WorkerService/Count",
    "/jobworkerp.service.RunnerService/Delete",
    "/jobworkerp.service.RunnerService/Find",
    "/jobworkerp.service.RunnerService/Count",
    "/jobworkerp.service.JobService/Enqueue",
    "/jobworkerp.service.JobService/Delete",
    "/jobworkerp.service.JobService/Find",
    "/jobworkerp.service.JobService/Count",
    "/jobworkerp.service.JobResultService/Delete",
    "/jobworkerp.service.JobResultService/Find",
    "/jobworkerp.service.JobResultService/Count",
    "/jobworkerp.service.JobProcessingStatusService/Find",
    "/jobworkerp.function.service.FunctionSetService/Delete",
    "/jobworkerp.function.service.FunctionSetService/Find",
    "/jobworkerp.function.service.FunctionSetService/Count",
    "/jobworkerp.function.service.FunctionService/Find",
    "/jobworkerp.function.service.FunctionService/CreateWorker",
    "/jobworkerp.function.service.FunctionService/UpsertWorker",
    "/jobworkerp.service.WorkerInstanceService/Count",
    "/jobworkerp.service.WorkerInstanceService/Find",
];
/// Rejected without a token like the others, but not executed with a valid token
/// (they mutate state or stream their response).
const REJECT_ONLY_RPCS: &[&str] = &[
    "/jobworkerp.service.JobRestoreService/Restore",
    "/jobworkerp.service.JobProcessingStatusService/Cleanup",
    "/jobworkerp.service.JobProcessingStatusService/PurgeStaleJobs",
    "/jobworkerp.function.service.FunctionService/Call",
];

fn set_auth_token(token: Option<&str>) {
    // SAFETY: tests in this binary run single-threaded (`--test-threads=1`).
    unsafe {
        match token {
            Some(v) => std::env::set_var("AUTH_TOKEN", v),
            None => std::env::remove_var("AUTH_TOKEN"),
        }
    }
}

fn free_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl TestServer {
    async fn start(use_web: bool) -> Self {
        let app_module = Arc::new(create_rdb_chan_test_app(true, false).await.unwrap());
        let addr = free_addr();
        let origins = if use_web {
            GrpcWebCorsOrigins::parse(WEB_ORIGIN).unwrap()
        } else {
            GrpcWebCorsOrigins::Disabled
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = start_server_with_shutdown(app_module, addr, use_web, origins, None, rx).await;
        });
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return Self {
                    addr,
                    shutdown: Some(tx),
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("server did not start on {addr}");
    }

    async fn channel(&self) -> Channel {
        Endpoint::from_shared(format!("http://{}", self.addr))
            .unwrap()
            .connect()
            .await
            .unwrap()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn call(channel: &Channel, path: &'static str, token: Option<&str>) -> Code {
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready().await.unwrap();
    let mut request = tonic::Request::new(());
    if let Some(token) = token {
        request
            .metadata_mut()
            .insert(AUTH_HEADER, token.parse().unwrap());
    }
    let codec = tonic_prost::ProstCodec::<(), ()>::default();
    match grpc
        .unary(request, PathAndQuery::from_static(path), codec)
        .await
    {
        Ok(_) => Code::Ok,
        Err(status) => status.code(),
    }
}

async fn health_code(channel: &Channel) -> Code {
    let mut client = tonic_health::pb::health_client::HealthClient::new(channel.clone());
    match client
        .check(tonic_health::pb::HealthCheckRequest {
            service: String::new(),
        })
        .await
    {
        Ok(_) => Code::Ok,
        Err(status) => status.code(),
    }
}

async fn reflection_lists_services(channel: &Channel) -> bool {
    use tonic_reflection::pb::v1::server_reflection_client::ServerReflectionClient;
    use tonic_reflection::pb::v1::server_reflection_request::MessageRequest;
    use tonic_reflection::pb::v1::{ServerReflectionRequest, server_reflection_response};

    let mut client = ServerReflectionClient::new(channel.clone());
    let request = ServerReflectionRequest {
        host: String::new(),
        message_request: Some(MessageRequest::ListServices(String::new())),
    };
    let Ok(response) = client
        .server_reflection_info(tokio_stream::once(request))
        .await
    else {
        return false;
    };
    matches!(
        response.into_inner().message().await,
        Ok(Some(message))
            if matches!(
                message.message_response,
                Some(server_reflection_response::MessageResponse::ListServicesResponse(_))
            )
    )
}

/// Sends a raw HTTP/1.1 request (gRPC-Web is plain HTTP/1.1) and returns the lowercased response.
async fn raw_http(addr: SocketAddr, request: String, body: &[u8]) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
        .await
        .expect("response timed out")
        .unwrap();
    String::from_utf8_lossy(&response).to_lowercase()
}

async fn grpc_web_unary(addr: SocketAddr, path: &str, token: Option<&str>) -> String {
    let auth = token
        .map(|t| format!("{AUTH_HEADER}: {t}\r\n"))
        .unwrap_or_default();
    // Empty message: 1 flag byte + 4 length bytes.
    let body = [0u8; 5];
    let request = format!(
        "POST {path} HTTP/1.1\r\nhost: {addr}\r\norigin: {WEB_ORIGIN}\r\n\
         content-type: application/grpc-web+proto\r\nx-grpc-web: 1\r\n{auth}\
         content-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    raw_http(addr, request, &body).await
}

fn is_unauthenticated(response: &str) -> bool {
    response.contains("grpc-status: 16") || response.contains("grpc-status:16")
}

async fn assert_all_rejected(channel: &Channel, token: Option<&str>) {
    for path in UNARY_RPCS.iter().chain(REJECT_ONLY_RPCS) {
        assert_eq!(
            call(channel, path, token).await,
            Code::Unauthenticated,
            "{path} must reject token {token:?}"
        );
    }
}

fn run_grpc_scenario(use_web: bool) {
    TEST_RUNTIME.block_on(async {
        let server = TestServer::start(use_web).await;
        let channel = server.channel().await;

        // (a) AUTH_TOKEN unset: everything works as before.
        set_auth_token(None);
        for path in UNARY_RPCS {
            assert_ne!(
                call(&channel, path, None).await,
                Code::Unauthenticated,
                "{path} must pass without AUTH_TOKEN"
            );
        }

        set_auth_token(Some(TOKEN));
        // (b) missing header, (c) wrong token.
        assert_all_rejected(&channel, None).await;
        assert_all_rejected(&channel, Some("wrong-token")).await;
        assert_all_rejected(&channel, Some(&TOKEN[..TOKEN.len() - 1])).await;

        // (d) correct token reaches the handler.
        for path in UNARY_RPCS {
            assert_ne!(
                call(&channel, path, Some(TOKEN)).await,
                Code::Unauthenticated,
                "{path} must accept the valid token"
            );
        }
        assert_eq!(
            call(
                &channel,
                "/jobworkerp.service.WorkerService/Count",
                Some(TOKEN)
            )
            .await,
            Code::Ok
        );

        // (e) health and reflection never require the token.
        assert_eq!(health_code(&channel).await, Code::Ok);
        assert!(reflection_lists_services(&channel).await);

        set_auth_token(None);
    });
}

#[test]
fn grpc_services_require_token_when_auth_token_is_set() {
    run_grpc_scenario(false);
}

#[test]
fn grpc_services_require_token_when_grpc_web_is_enabled() {
    run_grpc_scenario(true);
}

// (f) gRPC-Web requests go through the same check, and CORS preflight is not blocked by it.
#[test]
fn grpc_web_requests_are_checked_and_preflight_is_not_blocked() {
    TEST_RUNTIME.block_on(async {
        let server = TestServer::start(true).await;
        set_auth_token(Some(TOKEN));

        for path in UNARY_RPCS {
            let rejected = grpc_web_unary(server.addr, path, None).await;
            assert!(
                is_unauthenticated(&rejected),
                "{path} without token: {rejected}"
            );
            let wrong = grpc_web_unary(server.addr, path, Some("wrong-token")).await;
            assert!(
                is_unauthenticated(&wrong),
                "{path} with wrong token: {wrong}"
            );
            let accepted = grpc_web_unary(server.addr, path, Some(TOKEN)).await;
            assert!(
                !is_unauthenticated(&accepted),
                "{path} with token: {accepted}"
            );
        }

        let preflight = format!(
            "OPTIONS /jobworkerp.service.WorkerService/Delete HTTP/1.1\r\nhost: {}\r\n\
             origin: {WEB_ORIGIN}\r\naccess-control-request-method: POST\r\n\
             access-control-request-headers: content-type,x-grpc-web,{AUTH_HEADER}\r\n\
             connection: close\r\n\r\n",
            server.addr
        );
        let response = raw_http(server.addr, preflight, &[]).await;
        assert!(
            response.starts_with("http/1.1 200"),
            "preflight must not require auth: {response}"
        );
        assert!(response.contains("access-control-allow-origin"));

        set_auth_token(None);
    });
}
