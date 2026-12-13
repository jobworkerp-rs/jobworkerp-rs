use crate::proto::jobworkerp::service::{
    FindInstalledPluginListRequest, GetPluginInstallCapabilitiesRequest, InstallPluginHeader,
    InstallPluginRequest, InstallPluginResponse, UninstallPluginRequest, UninstallPluginResponse,
    install_plugin_request, plugin_service_server::PluginService,
};
use app::app::plugin_install::error::{
    PluginInstallError, PluginInstallErrorClass, PluginInstallErrorReason,
};
use app::app::plugin_install::header::InstallHeader;
use app::app::plugin_install::receive::stalled;
use app::app::plugin_install::{PluginInstallApp, PluginInstallContext};
use command_utils::trace::Tracing;
use futures::StreamExt;
use futures::stream::BoxStream;
use jobworkerp_runner::runner::plugins::ffi::{PLUGIN_V2_ABI_MAJOR, PLUGIN_V2_ABI_MINOR};
use proto::jobworkerp::data::{
    InstalledPlugin, PluginAbiVersion, PluginInstallCapabilities, PluginInstallUnavailableReason,
};
use std::collections::HashMap;
use std::fmt::Debug;
use std::sync::Arc;
use tonic::{Code, Request, Response, Status, Streaming};
use tonic_types::{ErrorDetails, StatusExt};

/// `google.rpc.ErrorInfo` domain of PluginService errors.
pub const ERROR_DOMAIN: &str = "jobworkerp.plugin_install";

/// A PluginService error that a client tells apart by `reason` rather than
/// by message (see the service's proto for the reasons).
pub(crate) fn plugin_install_status(
    code: Code,
    reason: &str,
    message: impl Into<String>,
    metadata: HashMap<String, String>,
) -> Status {
    Status::with_error_details(
        code,
        message,
        ErrorDetails::with_error_info(reason, ERROR_DOMAIN, metadata),
    )
}

pub trait PluginGrpc {
    fn context(&self) -> &PluginInstallContext;
}

fn capabilities(context: &PluginInstallContext) -> PluginInstallCapabilities {
    PluginInstallCapabilities {
        enabled: context.app().is_some(),
        unavailable_reason: context.unavailable_reason().map(|reason| reason as i32),
        target: env!("JOBWORKERP_BUILD_TARGET").to_string(),
        abi: Some(PluginAbiVersion {
            major: u32::from(PLUGIN_V2_ABI_MAJOR),
            minor: u32::from(PLUGIN_V2_ABI_MINOR),
        }),
        max_file_bytes: context.config().max_bytes,
        free_bytes: context.app().and_then(|app| app.free_bytes()),
    }
}

/// The installer, or the refusal of an install, uninstall or listing when
/// installing is not available here.
#[allow(clippy::result_large_err)]
fn available(context: &PluginInstallContext) -> Result<&Arc<PluginInstallApp>, Status> {
    context.availability().map_err(|reason| {
        status_of(&PluginInstallError::new(
            reason.into(),
            unavailable_message(reason),
        ))
    })
}

fn unavailable_message(reason: PluginInstallUnavailableReason) -> &'static str {
    match reason {
        PluginInstallUnavailableReason::Scalable => {
            "plugin install is not available in the Scalable configuration"
        }
        PluginInstallUnavailableReason::Disabled | PluginInstallUnavailableReason::Unspecified => {
            "plugin install is disabled on this server (PLUGIN_INSTALL_ENABLED)"
        }
    }
}

fn status_of(error: &PluginInstallError) -> Status {
    let code = match error.reason.class() {
        PluginInstallErrorClass::InvalidArgument => Code::InvalidArgument,
        PluginInstallErrorClass::FailedPrecondition => Code::FailedPrecondition,
        PluginInstallErrorClass::ResourceExhausted => Code::ResourceExhausted,
        PluginInstallErrorClass::DeadlineExceeded => Code::DeadlineExceeded,
        PluginInstallErrorClass::NotFound => Code::NotFound,
    };
    plugin_install_status(
        code,
        error.reason.as_str(),
        error.message.clone(),
        error.metadata.clone(),
    )
}

/// Failures without a reason (I/O, database) are logged here and reach the
/// client only as internal errors.
fn status_of_failure(rpc: &str, error: anyhow::Error) -> Status {
    if let Some(error) = error.downcast_ref::<PluginInstallError>() {
        return status_of(error);
    }
    if let Some(status) = error.downcast_ref::<Status>() {
        return status.clone();
    }
    tracing::error!("PluginService.{rpc} failed: {error:#}");
    Status::internal(format!("PluginService.{rpc} failed; see the server log"))
}

fn unexpected_message(what: &str) -> PluginInstallError {
    PluginInstallError::new(PluginInstallErrorReason::UnexpectedMessage, what)
}

/// The header that opens an install stream, waited for no longer than the
/// chunks after it.
async fn first_header(
    stream: &mut Streaming<InstallPluginRequest>,
    app: &PluginInstallApp,
) -> anyhow::Result<InstallHeader> {
    let timeout = app.receive_timeout();
    let first = tokio::time::timeout(timeout, stream.message())
        .await
        .map_err(|_| stalled(timeout))??;
    match first.and_then(|m| m.request) {
        Some(install_plugin_request::Request::Header(InstallPluginHeader {
            plugin_id,
            runner_name,
            description,
            artifact,
        })) => Ok(InstallHeader {
            plugin_id,
            runner_name,
            description,
            // Without one, the header check reports the missing fields.
            artifact: artifact.unwrap_or_default(),
        }),
        Some(install_plugin_request::Request::Chunk(_)) => {
            Err(unexpected_message("the first message is a chunk, not the header").into())
        }
        None => Err(unexpected_message("the stream does not start with the header").into()),
    }
}

/// Starts the span of an RPC without the request's metadata, which holds the
/// `jobworkerp-auth` token that guards plugin installs. The span ends when
/// the returned value is dropped.
#[must_use]
fn trace<S: Tracing, R: Debug>(rpc: &'static str, request: &Request<R>) -> impl Sized + use<S, R> {
    S::trace_request("plugin", rpc, &super::without_metadata(request))
}

#[tonic::async_trait]
impl<T: PluginGrpc + Tracing + Send + Debug + Sync + 'static> PluginService for T {
    #[tracing::instrument(
        level = "info",
        skip(self, request),
        fields(method = "get_capabilities")
    )]
    async fn get_capabilities(
        &self,
        request: Request<GetPluginInstallCapabilitiesRequest>,
    ) -> Result<Response<PluginInstallCapabilities>, Status> {
        let _s = trace::<Self, _>("get_capabilities", &request);
        Ok(Response::new(capabilities(self.context())))
    }

    #[tracing::instrument(level = "info", skip(self, request), fields(method = "install"))]
    async fn install(
        &self,
        request: Request<Streaming<InstallPluginRequest>>,
    ) -> Result<Response<InstallPluginResponse>, Status> {
        let _s = trace::<Self, _>("install", &request);
        let app = available(self.context())?;
        let mut stream = request.into_inner();
        let header = first_header(&mut stream, app)
            .await
            .map_err(|e| status_of_failure("Install", e))?;
        let chunks = stream.map(|message| match message {
            Ok(InstallPluginRequest {
                request: Some(install_plugin_request::Request::Chunk(chunk)),
            }) => Ok(prost::bytes::Bytes::from(chunk)),
            Ok(_) => Err(unexpected_message("a message after the header is not a chunk").into()),
            Err(status) => Err(anyhow::Error::new(status)),
        });
        let outcome = app
            .install(header, chunks)
            .await
            .map_err(|e| status_of_failure("Install", e))?;
        Ok(Response::new(InstallPluginResponse {
            installed: Some(outcome.installed),
            previous: outcome.previous,
            updated: outcome.updated,
        }))
    }

    #[tracing::instrument(level = "info", skip(self, request), fields(method = "uninstall"))]
    async fn uninstall(
        &self,
        request: Request<UninstallPluginRequest>,
    ) -> Result<Response<UninstallPluginResponse>, Status> {
        let _s = trace::<Self, _>("uninstall", &request);
        let app = available(self.context())?;
        let UninstallPluginRequest { plugin_id, force } = request.into_inner();
        let outcome = app
            .uninstall(plugin_id, force)
            .await
            .map_err(|e| status_of_failure("Uninstall", e))?;
        Ok(Response::new(UninstallPluginResponse {
            removed_runner_id: outcome.removed_runner_id,
        }))
    }

    type FindInstalledListStream = BoxStream<'static, Result<InstalledPlugin, Status>>;
    #[tracing::instrument(
        level = "info",
        skip(self, request),
        fields(method = "find_installed_list")
    )]
    async fn find_installed_list(
        &self,
        request: Request<FindInstalledPluginListRequest>,
    ) -> Result<Response<Self::FindInstalledListStream>, Status> {
        let _s = trace::<Self, _>("find_installed_list", &request);
        let list = available(self.context())?
            .find_installed_list()
            .await
            .map_err(|e| status_of_failure("FindInstalledList", e))?;
        Ok(Response::new(
            futures::stream::iter(list.into_iter().map(Ok)).boxed(),
        ))
    }
}

#[derive(Debug)]
pub(crate) struct PluginGrpcImpl {
    context: PluginInstallContext,
}

impl PluginGrpcImpl {
    pub fn new(context: PluginInstallContext) -> Self {
        Self { context }
    }
}

impl PluginGrpc for PluginGrpcImpl {
    fn context(&self) -> &PluginInstallContext {
        &self.context
    }
}

impl Tracing for PluginGrpcImpl {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::jobworkerp::service::plugin_service_server::PluginService;
    use jobworkerp_base::plugin_install_config::PluginInstallConfig;
    use opentelemetry::global;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};

    const TOKEN: &str = "private-auth-token";

    fn with_token<T>(body: T) -> Request<T> {
        let mut request = Request::new(body);
        request
            .metadata_mut()
            .insert("jobworkerp-auth", TOKEN.parse().unwrap());
        request
    }

    #[tokio::test]
    async fn the_traced_request_leaves_out_the_auth_token() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let previous = global::tracer_provider();
        global::set_tracer_provider(provider.clone());

        let service = PluginGrpcImpl::new(PluginInstallContext::new(
            PluginInstallConfig::default(),
            Err(PluginInstallUnavailableReason::Disabled),
        ));
        let _ = service
            .get_capabilities(with_token(GetPluginInstallCapabilitiesRequest {}))
            .await;
        let _ = service
            .uninstall(with_token(UninstallPluginRequest {
                plugin_id: "traced-plugin".to_string(),
                force: false,
            }))
            .await;
        let _ = service
            .find_installed_list(with_token(FindInstalledPluginListRequest {}))
            .await;

        provider.force_flush().unwrap();
        let spans = exporter.get_finished_spans().unwrap();
        global::set_tracer_provider(previous);

        let rendered: Vec<String> = spans
            .iter()
            .filter(|span| span.instrumentation_scope.name() == "plugin")
            .flat_map(|span| &span.attributes)
            .filter(|kv| kv.key.as_str() == "request")
            .map(|kv| kv.value.to_string())
            .collect();
        assert_eq!(rendered.len(), 3, "{spans:?}");
        assert!(rendered.iter().any(|r| r.contains("traced-plugin")));
        for request in &rendered {
            assert!(!request.contains(TOKEN), "{request}");
        }
    }
}
