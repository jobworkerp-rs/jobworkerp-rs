use crate::proto::FILE_DESCRIPTOR_SET;
use crate::proto::jobworkerp::function::service::function_service_server::FunctionServiceServer;
use crate::proto::jobworkerp::function::service::function_set_service_server::FunctionSetServiceServer;
use crate::proto::jobworkerp::service::job_processing_status_service_server::JobProcessingStatusServiceServer;
use crate::proto::jobworkerp::service::job_restore_service_server::JobRestoreServiceServer;
use crate::proto::jobworkerp::service::job_result_service_server::JobResultServiceServer;
use crate::proto::jobworkerp::service::job_service_server::JobServiceServer;
use crate::proto::jobworkerp::service::runner_service_server::RunnerServiceServer;
use crate::proto::jobworkerp::service::worker_instance_service_server::WorkerInstanceServiceServer;
use crate::proto::jobworkerp::service::worker_service_server::WorkerServiceServer;
use crate::service::function::FunctionGrpcImpl;
use crate::service::function_set::FunctionSetGrpcImpl;
use crate::service::job::JobGrpcImpl;
use crate::service::job_restore::JobRestoreGrpcImpl;
use crate::service::job_result::JobResultGrpcImpl;
use crate::service::job_status::JobProcessingStatusGrpcImpl;
use crate::service::runner::RunnerGrpcImpl;
use crate::service::worker::WorkerGrpcImpl;
use crate::service::worker_instance::WorkerInstanceGrpcImpl;
use anyhow::Result;
use anyhow::anyhow;
use app::module::AppModule;
use command_utils::util::shutdown::ShutdownLock;
use grpc_utils::{GrpcWebCorsOrigins, enable_grpc_web};
use std::net::SocketAddr;
use std::sync::Arc;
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

pub async fn start_server(
    app_module: Arc<AppModule>,
    lock: ShutdownLock,
    addr: SocketAddr,
    use_web: bool,
    grpc_web_origins: GrpcWebCorsOrigins,
    max_frame_size: Option<u32>,
) -> Result<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                tracing::info!("received ctrl_c");
                let _ = tx.send(()).inspect_err(|e| {
                    tracing::error!("failed to send shutdown signal: {:?}", e);
                });
            }
            Err(e) => tracing::error!("failed to listen for ctrl_c: {:?}", e),
        }
    });

    let result = start_server_with_shutdown(
        app_module,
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
        .build_v1()
        .unwrap();

    if use_web {
        Server::builder()
            .accept_http1(true) // for gRPC-web
            .max_frame_size(max_frame_size)
            .add_service(enable_grpc_web(
                RunnerServiceServer::new(RunnerGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                WorkerServiceServer::new(WorkerGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                JobServiceServer::new(JobGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                JobProcessingStatusServiceServer::new(JobProcessingStatusGrpcImpl::new(
                    app_module.clone(),
                )),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                JobRestoreServiceServer::new(JobRestoreGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                JobResultServiceServer::new(JobResultGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                FunctionSetServiceServer::new(FunctionSetGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                FunctionServiceServer::new(FunctionGrpcImpl::new(app_module.clone())),
                &grpc_web_origins,
            ))
            .add_service(enable_grpc_web(
                WorkerInstanceServiceServer::new(WorkerInstanceGrpcImpl::new(app_module)),
                &grpc_web_origins,
            ))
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
            .add_service(RunnerServiceServer::new(RunnerGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(WorkerServiceServer::new(WorkerGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(JobServiceServer::new(JobGrpcImpl::new(app_module.clone())))
            .add_service(JobProcessingStatusServiceServer::new(
                JobProcessingStatusGrpcImpl::new(app_module.clone()),
            ))
            .add_service(JobRestoreServiceServer::new(JobRestoreGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(JobResultServiceServer::new(JobResultGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(FunctionSetServiceServer::new(FunctionSetGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(FunctionServiceServer::new(FunctionGrpcImpl::new(
                app_module.clone(),
            )))
            .add_service(WorkerInstanceServiceServer::new(
                WorkerInstanceGrpcImpl::new(app_module),
            ))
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
