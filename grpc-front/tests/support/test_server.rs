//! A gRPC server started inside the test process, shared by the tests here.

use app::app::plugin_install::{PluginInstallContext, PreparedPluginInstallContext};
use app::module::AppModule;
use app::module::test::create_rdb_chan_test_app;
use grpc_front::front::server::start_server_with_shutdown;
use grpc_utils::GrpcWebCorsOrigins;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_base::test_process::free_port;
use proto::jobworkerp::data::StorageType;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tonic::transport::{Channel, Endpoint};
use tonic_reflection::pb::v1::server_reflection_request::MessageRequest;
use tonic_reflection::pb::v1::server_reflection_response::MessageResponse;

pub const WEB_ORIGIN: &str = "http://localhost:5173";
/// A `PLUGINS_RUNNER_DIR` for the startup checks that overlaps nothing.
pub const NO_PLUGINS_RUNNER_DIR: &str = "/no/such/plugins";

pub struct TestServer {
    pub addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl TestServer {
    /// A server with plugin install disabled.
    pub async fn start(use_web: bool) -> Self {
        Self::start_with(use_web, install_disabled()).await
    }

    /// A server whose plugin install starts from `plugin_install` once the
    /// server's app module exists, as in a process's startup.
    pub async fn start_with(use_web: bool, plugin_install: PreparedPluginInstallContext) -> Self {
        let app_module = Arc::new(create_rdb_chan_test_app(true, false).await.unwrap());
        let plugin_install = plugin_install.start(&app_module).await.unwrap();
        Self::start_with_app(use_web, app_module, plugin_install).await
    }

    /// A server on `app_module`, e.g. one built for installing plugins.
    pub async fn start_with_app(
        use_web: bool,
        app_module: Arc<AppModule>,
        plugin_install: PluginInstallContext,
    ) -> Self {
        let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let origins = if use_web {
            GrpcWebCorsOrigins::parse(WEB_ORIGIN).unwrap()
        } else {
            GrpcWebCorsOrigins::Disabled
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = start_server_with_shutdown(
                app_module,
                plugin_install,
                addr,
                use_web,
                origins,
                None,
                rx,
            )
            .await;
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

    pub async fn channel(&self) -> Channel {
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

/// Plugin install as a server without its settings starts it: disabled.
pub fn install_disabled() -> PreparedPluginInstallContext {
    PluginInstallContext::prepare(
        PluginInstallConfig::default(),
        NO_PLUGINS_RUNNER_DIR,
        StorageType::Standalone,
        true,
    )
    .unwrap()
}

/// Sends a raw HTTP/1.1 request (gRPC-Web is plain HTTP/1.1) and returns the lowercased response.
pub async fn raw_http(addr: SocketAddr, request: String, body: &[u8]) -> String {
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

/// The server's reflection reply to `request`.
pub async fn reflect(channel: &Channel, request: MessageRequest) -> Option<MessageResponse> {
    use tonic_reflection::pb::v1::ServerReflectionRequest;
    use tonic_reflection::pb::v1::server_reflection_client::ServerReflectionClient;

    let mut client = ServerReflectionClient::new(channel.clone());
    let request = ServerReflectionRequest {
        host: String::new(),
        message_request: Some(request),
    };
    let response = client
        .server_reflection_info(tokio_stream::once(request))
        .await
        .ok()?;
    response
        .into_inner()
        .message()
        .await
        .ok()??
        .message_response
}

/// The names of the services the server's reflection lists.
pub async fn reflected_services(channel: &Channel) -> Option<Vec<String>> {
    match reflect(channel, MessageRequest::ListServices(String::new())).await {
        Some(MessageResponse::ListServicesResponse(list)) => {
            Some(list.service.into_iter().map(|s| s.name).collect())
        }
        _ => None,
    }
}
