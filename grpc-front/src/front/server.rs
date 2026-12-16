use super::plain_grpc::require_plain_grpc;
use crate::proto::FILE_DESCRIPTOR_SET;
use crate::proto::jobworkerp::function::service::function_service_server::FunctionServiceServer;
use crate::proto::jobworkerp::function::service::function_set_service_server::FunctionSetServiceServer;
use crate::proto::jobworkerp::service::job_processing_status_service_server::JobProcessingStatusServiceServer;
use crate::proto::jobworkerp::service::job_restore_service_server::JobRestoreServiceServer;
use crate::proto::jobworkerp::service::job_result_service_server::JobResultServiceServer;
use crate::proto::jobworkerp::service::job_service_server::JobServiceServer;
use crate::proto::jobworkerp::service::plugin_service_server::PluginServiceServer;
use crate::proto::jobworkerp::service::runner_service_server::RunnerServiceServer;
use crate::proto::jobworkerp::service::worker_instance_service_server::WorkerInstanceServiceServer;
use crate::proto::jobworkerp::service::worker_service_server::WorkerServiceServer;
use crate::service::auth_interceptor;
use crate::service::function::FunctionGrpcImpl;
use crate::service::function_set::FunctionSetGrpcImpl;
use crate::service::job::JobGrpcImpl;
use crate::service::job_restore::JobRestoreGrpcImpl;
use crate::service::job_result::JobResultGrpcImpl;
use crate::service::job_status::JobProcessingStatusGrpcImpl;
use crate::service::plugin::PluginGrpcImpl;
use crate::service::runner::RunnerGrpcImpl;
use crate::service::worker::WorkerGrpcImpl;
use crate::service::worker_instance::WorkerInstanceGrpcImpl;
use anyhow::Result;
use anyhow::anyhow;
use app::app::plugin_install::PluginInstallContext;
use app::module::AppModule;
use command_utils::util::shutdown::ShutdownLock;
use grpc_utils::{GrpcWebCorsOrigins, enable_grpc_web};
use std::net::SocketAddr;
use std::sync::Arc;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::Server;
// use tonic_tracing_opentelemetry::middleware::filters;
// use tonic_tracing_opentelemetry::middleware::server;
// use tower::ServiceBuilder;

/// Builds the gRPC-Web CORS policy from `GRPC_WEB_ALLOWED_ORIGINS`.
///
/// The value is ignored when gRPC-Web is disabled, so it cannot block startup there.
pub fn grpc_web_origins_from_env() -> Result<GrpcWebCorsOrigins> {
    if !*jobworkerp_base::USE_WEB {
        return Ok(GrpcWebCorsOrigins::Disabled);
    }
    let origins = GrpcWebCorsOrigins::parse(&jobworkerp_base::GRPC_WEB_ALLOWED_ORIGINS)
        .map_err(|e| anyhow!("invalid GRPC_WEB_ALLOWED_ORIGINS: {e}"))?;
    match &origins {
        GrpcWebCorsOrigins::Any => tracing::warn!(
            "GRPC_WEB_ALLOWED_ORIGINS=* allows every origin to call the API from browsers; use it for development only"
        ),
        GrpcWebCorsOrigins::Disabled => tracing::info!(
            "gRPC-Web enabled without GRPC_WEB_ALLOWED_ORIGINS: cross-origin browser access is rejected"
        ),
        GrpcWebCorsOrigins::List(_) => {}
    }
    Ok(origins)
}

/// Interceptor type shared by every business service.
type AuthInterceptor = fn(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status>;

/// Protects a whole service with `AUTH_TOKEN`. Applied per service (not per RPC) so a new RPC
/// cannot be left unauthenticated by forgetting a check. Health and reflection are not wrapped.
fn protected<S>(service: S) -> InterceptedService<S, AuthInterceptor> {
    InterceptedService::new(service, auth_interceptor)
}

/// Serves until `shutdown` turns true. The caller owns the signal handling,
/// so SIGTERM stops the server just like SIGINT.
// Each argument is a separate setting of the process; a struct for them
// would only be unpacked again here.
#[allow(clippy::too_many_arguments)]
pub async fn start_server(
    app_module: Arc<AppModule>,
    plugin_install: PluginInstallContext,
    lock: ShutdownLock,
    addr: SocketAddr,
    use_web: bool,
    grpc_web_origins: GrpcWebCorsOrigins,
    max_frame_size: Option<u32>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        crate::shutdown::wait_for_shutdown(&mut shutdown).await;
        tracing::info!("shutting down the gRPC server");
        let _ = tx.send(());
    });

    let result = start_server_with_shutdown(
        app_module,
        plugin_install,
        addr,
        use_web,
        grpc_web_origins,
        max_frame_size,
        rx,
    )
    .await;
    lock.unlock();
    result
}

/// Start gRPC server with external shutdown receiver.
/// Used when shutdown signal is managed by the caller (e.g., boot_all_in_one_mcp).
pub async fn start_server_with_shutdown(
    app_module: Arc<AppModule>,
    plugin_install: PluginInstallContext,
    addr: SocketAddr,
    use_web: bool,
    grpc_web_origins: GrpcWebCorsOrigins,
    max_frame_size: Option<u32>,
    shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    let (mut _health_reporter, health_service) = tonic_health::server::health_reporter();
    // reflection
    let reflection = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(FILE_DESCRIPTOR_SET)
        // The google.rpc types, so that clients such as grpcurl can decode the
        // ErrorInfo details of PluginService errors.
        .register_encoded_file_descriptor_set(tonic_types::pb::FILE_DESCRIPTOR_SET)
        .build_v1()
        .unwrap();
    // Plain gRPC only, in both branches: installing a plugin runs its code,
    // so it must not be reachable from browsers.
    let plugin_service = require_plain_grpc(protected(PluginServiceServer::new(
        PluginGrpcImpl::new(plugin_install),
    )));

    if use_web {
        Server::builder()
            .accept_http1(true) // for gRPC-web
            .max_frame_size(max_frame_size)
            .add_service(enable_grpc_web(
                protected(RunnerServiceServer::new(RunnerGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(WorkerServiceServer::new(WorkerGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(JobServiceServer::new(JobGrpcImpl::new(app_module.clone()))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(JobProcessingStatusServiceServer::new(
                    JobProcessingStatusGrpcImpl::new(app_module.clone()),
                )),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(JobRestoreServiceServer::new(JobRestoreGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(JobResultServiceServer::new(JobResultGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(FunctionSetServiceServer::new(FunctionSetGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(FunctionServiceServer::new(FunctionGrpcImpl::new(
                    app_module.clone(),
                ))),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                protected(WorkerInstanceServiceServer::new(
                    WorkerInstanceGrpcImpl::new(app_module),
                )),
                &grpc_web_origins,
            ))
            .add_service(plugin_service)
            .add_service(reflection)
            .add_service(health_service)
            .serve_with_shutdown(addr, async {
                shutdown_rx.await.ok();
            })
            .await
            .map_err(|e| anyhow!("grpc web server error: {:?}", e))?;
    } else {
        Server::builder()
            .max_frame_size(max_frame_size)
            .add_service(protected(RunnerServiceServer::new(RunnerGrpcImpl::new(
                app_module.clone(),
            ))))
            .add_service(protected(WorkerServiceServer::new(WorkerGrpcImpl::new(
                app_module.clone(),
            ))))
            .add_service(protected(JobServiceServer::new(JobGrpcImpl::new(
                app_module.clone(),
            ))))
            .add_service(protected(JobProcessingStatusServiceServer::new(
                JobProcessingStatusGrpcImpl::new(app_module.clone()),
            )))
            .add_service(protected(JobRestoreServiceServer::new(
                JobRestoreGrpcImpl::new(app_module.clone()),
            )))
            .add_service(protected(JobResultServiceServer::new(
                JobResultGrpcImpl::new(app_module.clone()),
            )))
            .add_service(protected(FunctionSetServiceServer::new(
                FunctionSetGrpcImpl::new(app_module.clone()),
            )))
            .add_service(protected(FunctionServiceServer::new(
                FunctionGrpcImpl::new(app_module.clone()),
            )))
            .add_service(protected(WorkerInstanceServiceServer::new(
                WorkerInstanceGrpcImpl::new(app_module),
            )))
            .add_service(plugin_service)
            .add_service(reflection)
            .add_service(health_service)
            .serve_with_shutdown(addr, async {
                shutdown_rx.await.ok();
            })
            .await
            .map_err(|e| anyhow!("grpc server error: {:?}", e))?;
    }
    Ok(())
}
