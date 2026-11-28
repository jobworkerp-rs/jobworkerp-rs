mod exec_slot;
mod execution;
mod labels;
mod method;
mod result;
#[cfg(test)]
mod stream_tests;

use super::cancellation_helper::{CancelMonitoringHelper, UseCancelMonitoringHelper};
use super::client_feed::open_client_feed;
use super::terminal_session::{TerminalSize, stream_timeout};
use super::{FeedData, RunnerSpec, RunnerTrait};
use crate::jobworkerp::runner::{DockerArgs, DockerRunnerSettings};
use crate::schema_to_json_string;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bollard::container::AttachContainerResults;
use bollard::exec::{CreateExecOptions, ResizeExecOptions, StartExecOptions, StartExecResults};
use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    AttachContainerOptions, CreateContainerOptions, CreateImageOptionsBuilder,
    ResizeContainerTTYOptions, StartContainerOptions, StopContainerOptions,
};
use bollard::{API_DEFAULT_VERSION, Docker};
use exec_slot::ExecSlot;
use execution::{
    ContainerGuard, ExecGuard, ExecutionClock, ExecutionTarget, StartedExecution, kill_container,
    remove_container_forced, spawn_on_current_runtime,
};
use futures::stream::BoxStream;
use futures::{TryFutureExt, TryStreamExt};
use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
use jobworkerp_base::error::JobWorkerError;
use labels::{JobContext, container_labels};
use method::Method;
use proto::jobworkerp::data::{JobData, JobId, JobResult, ResultOutputItem};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// Default timeout: 1 hour (in seconds)
const DEFAULT_DOCKER_TIMEOUT_SEC: u64 = 3600;
const DEFAULT_DOCKER_SOCKET_PATH: &str = "/var/run/docker.sock";

// Bollard panics when rustls has multiple crypto backends and no process-level provider is set.
fn install_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Create Docker client with custom timeout, respecting DOCKER_HOST environment variable
/// and rootless Docker socket locations.
///
/// Connection priority:
/// 1. DOCKER_HOST environment variable (supports unix://, tcp://, http://, https://)
/// 2. XDG_RUNTIME_DIR/docker.sock (rootless Docker)
/// 3. /var/run/docker.sock (default)
///
/// For HTTPS connections, certificates are read from DOCKER_CERT_PATH directory
/// (expects key.pem, cert.pem, ca.pem files).
fn connect_docker_with_timeout(timeout_sec: u64) -> Result<Docker> {
    if let Ok(docker_host) = std::env::var("DOCKER_HOST") {
        if let Some(socket_path) = docker_host.strip_prefix("unix://") {
            tracing::debug!("Connecting to Docker via unix socket: {}", socket_path);
            Docker::connect_with_socket(socket_path, timeout_sec, API_DEFAULT_VERSION).map_err(
                |e| {
                    anyhow!(
                        "Failed to connect to Docker via unix socket '{}': {}",
                        socket_path,
                        e
                    )
                },
            )
        } else if docker_host.starts_with("tcp://") || docker_host.starts_with("http://") {
            // Check if TLS is requested for tcp:// connections
            // DOCKER_TLS_VERIFY must be "1" or "true" (case-insensitive) to enable TLS
            // DOCKER_CERT_PATH being present and non-empty also enables TLS
            let tls_verify_enabled = std::env::var("DOCKER_TLS_VERIFY")
                .ok()
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            let cert_path_present = std::env::var("DOCKER_CERT_PATH")
                .ok()
                .map(|v| !v.is_empty())
                .unwrap_or(false);
            let use_tls = tls_verify_enabled || cert_path_present;
            if use_tls {
                // Convert tcp:// to https:// for SSL connection
                let https_host = docker_host
                    .replace("tcp://", "https://")
                    .replace("http://", "https://");
                tracing::debug!(
                    "Connecting to Docker via HTTPS (TLS enabled): {}",
                    https_host
                );
                connect_with_ssl_from_env(&https_host, timeout_sec)
            } else {
                tracing::debug!("Connecting to Docker via HTTP: {}", docker_host);
                Docker::connect_with_http(&docker_host, timeout_sec, API_DEFAULT_VERSION).map_err(
                    |e| {
                        anyhow!(
                            "Failed to connect to Docker via HTTP '{}': {}",
                            docker_host,
                            e
                        )
                    },
                )
            }
        } else if docker_host.starts_with("https://") {
            tracing::debug!("Connecting to Docker via HTTPS: {}", docker_host);
            connect_with_ssl_from_env(&docker_host, timeout_sec)
        } else {
            Err(anyhow!(
                "Unsupported DOCKER_HOST scheme: '{}'. Supported schemes are: unix://, tcp://, http://, https://",
                docker_host
            ))
        }
    } else {
        connect_to_default_socket(timeout_sec)
    }
}

/// Connect to Docker via SSL/TLS using certificates from DOCKER_CERT_PATH or default ~/.docker
fn connect_with_ssl_from_env(docker_host: &str, timeout_sec: u64) -> Result<Docker> {
    // Try DOCKER_CERT_PATH first, then fall back to ~/.docker
    let cert_path = match std::env::var("DOCKER_CERT_PATH") {
        Ok(path) if !path.is_empty() => path,
        _ => {
            // Fall back to default docker directory
            let home_dir = std::env::var("HOME").map_err(|_| {
                anyhow!(
                    "Could not determine home directory (HOME not set) for default Docker certificates path for HTTPS connection to '{}'",
                    docker_host
                )
            })?;
            format!("{}/.docker", home_dir)
        }
    };

    let cert_dir = std::path::Path::new(&cert_path);
    let key_path = cert_dir.join("key.pem");
    let cert_file_path = cert_dir.join("cert.pem");
    let ca_path = cert_dir.join("ca.pem");

    // Validate that required certificate files exist
    if !key_path.exists() {
        return Err(anyhow!(
            "Docker TLS key file not found: '{}' (cert_path: '{}')",
            key_path.display(),
            cert_path
        ));
    }
    if !cert_file_path.exists() {
        return Err(anyhow!(
            "Docker TLS certificate file not found: '{}' (cert_path: '{}')",
            cert_file_path.display(),
            cert_path
        ));
    }
    if !ca_path.exists() {
        return Err(anyhow!(
            "Docker TLS CA certificate file not found: '{}' (cert_path: '{}')",
            ca_path.display(),
            cert_path
        ));
    }

    install_rustls_provider();
    Docker::connect_with_ssl(
        docker_host,
        &key_path,
        &cert_file_path,
        &ca_path,
        timeout_sec,
        API_DEFAULT_VERSION,
    )
    .map_err(|e| {
        anyhow!(
            "Failed to connect to Docker via HTTPS '{}' with certificates from '{}': {}",
            docker_host,
            cert_path,
            e
        )
    })
}

/// Connect to Docker socket using default paths (rootless or system)
fn connect_to_default_socket(timeout_sec: u64) -> Result<Docker> {
    // Check for rootless Docker socket first
    if let Ok(xdg_runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        let rootless_socket = format!("{}/docker.sock", xdg_runtime_dir);
        if std::path::Path::new(&rootless_socket).exists() {
            tracing::debug!("Connecting to rootless Docker socket: {}", rootless_socket);
            return Docker::connect_with_socket(&rootless_socket, timeout_sec, API_DEFAULT_VERSION)
                .map_err(|e| {
                    anyhow!(
                        "Failed to connect to rootless Docker socket '{}': {}",
                        rootless_socket,
                        e
                    )
                });
        }
    }

    // Fall back to default system socket
    tracing::debug!(
        "Connecting to default Docker socket: {}",
        DEFAULT_DOCKER_SOCKET_PATH
    );
    Docker::connect_with_socket(DEFAULT_DOCKER_SOCKET_PATH, timeout_sec, API_DEFAULT_VERSION)
        .map_err(|e| {
            anyhow!(
                "Failed to connect to Docker socket '{}': {}",
                DEFAULT_DOCKER_SOCKET_PATH,
                e
            )
        })
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct CreateRunnerOptions<T>
where
    T: Into<String> + Serialize + std::fmt::Debug + Clone,
{
    /// Name of the image to pull. The name may include a tag or digest. This parameter may only be
    /// used when pulling an image. The pull is cancelled if the HTTP connection is closed.
    pub from_image: Option<T>,
    /// Source to import. The value may be a URL from which the image can be retrieved or `-` to
    /// read the image from the request body. This parameter may only be used when importing an
    /// image.
    pub from_src: Option<T>,
    /// Repository name given to an image when it is imported. The repo may include a tag. This
    /// parameter may only be used when importing an image.
    pub repo: Option<T>,
    /// Tag or digest. If empty when pulling an image, this causes all tags for the given image to
    /// be pulled.
    pub tag: Option<T>,
    /// Platform in the format `os[/arch[/variant]]`
    pub platform: Option<T>,

    //////////////////////
    // for docker exec
    /// A list of environment variables to set inside the container in the form `[\"VAR=value\", ...]`. A variable without `=` is removed from the environment, rather than to have an empty value.
    pub env: Option<Vec<String>>,

    /// An object mapping mount point paths inside the container to empty objects.
    pub volumes: Option<HashMap<String, HashMap<(), ()>>>,

    /// The working directory for commands to run in.
    pub working_dir: Option<String>,

    /// The entry point for the container as a string or an array of strings.  If the array consists of exactly one empty string (`[\"\"]`) then the entry point is reset to system default (i.e., the entry point used by docker when there is no `ENTRYPOINT` instruction in the `Dockerfile`).
    pub entrypoint: Option<Vec<String>>,
    // An object mapping ports to an empty object in the form:  `{\"<port>/<tcp|udp|sctp>\": {}}`
    // pub exposed_ports: Option<HashMap<String, HashMap<(), ()>>>,

    // Disable networking for the container.
    // pub network_disabled: Option<bool>,

    // MAC address of the container.  Deprecated: this field is deprecated in API v1.44 and up. Use EndpointSettings.MacAddress instead.
    // pub mac_address: Option<String>,
}
impl<T> CreateRunnerOptions<T>
where
    T: Into<String> + Serialize + std::fmt::Debug + Clone + Default,
{
    pub fn new(from_image: Option<T>) -> CreateRunnerOptions<T>
    where
        T: Into<String>,
    {
        CreateRunnerOptions {
            from_image,
            ..Default::default()
        }
    }
    pub fn to_docker(&self) -> bollard::query_parameters::CreateImageOptions {
        let mut builder = CreateImageOptionsBuilder::default();
        if let Some(ref image) = self.from_image {
            let image_str: String = image.clone().into();
            builder = builder.from_image(&image_str);
        }
        if let Some(ref src) = self.from_src {
            let src_str: String = src.clone().into();
            builder = builder.from_src(&src_str);
        }
        if let Some(ref repo) = self.repo {
            let repo_str: String = repo.clone().into();
            builder = builder.repo(&repo_str);
        }
        if let Some(ref tag) = self.tag {
            let tag_str: String = tag.clone().into();
            builder = builder.tag(&tag_str);
        }
        if let Some(ref platform) = self.platform {
            let platform_str: String = platform.clone().into();
            builder = builder.platform(&platform_str);
        }
        builder.build()
    }
    pub fn to_docker_exec_config(&self) -> ContainerCreateBody {
        // Convert volumes HashMap to Vec<String> for bollard 0.20
        let volumes = self.volumes.as_ref().map(|v| v.keys().cloned().collect());
        ContainerCreateBody {
            image: self.from_image.clone().map(|s| s.into()),
            env: self.env.clone(),
            volumes,
            working_dir: self.working_dir.clone(),
            entrypoint: self.entrypoint.clone(),
            ..Default::default()
        }
    }
}

// implement From for proto.jobworkerp.data.RunnerSettings(DockerRunnerSettings)
impl<T> From<crate::jobworkerp::runner::DockerRunnerSettings> for CreateRunnerOptions<T>
where
    T: Into<String> + Serialize + std::fmt::Debug + Clone + From<String> + Default,
{
    fn from(op: crate::jobworkerp::runner::DockerRunnerSettings) -> Self {
        CreateRunnerOptions {
            from_image: op.from_image.map(|s| s.into()),
            from_src: op.from_src.map(|s| s.into()),
            repo: op.repo.map(|s| s.into()),
            tag: op.tag.map(|s| s.into()),
            platform: op.platform.map(|s| s.into()),
            //exposed_ports: if op.exposed_ports.is_empty() {
            //    None
            //} else {
            //    Some(
            //        op.exposed_ports
            //            .iter()
            //            .cloned()
            //            .map(|port| (port, HashMap::new()))
            //            .collect::<HashMap<_, _>>(),
            //    )
            //},
            env: if op.env.is_empty() {
                None
            } else {
                Some(op.env)
            },
            volumes: if op.volumes.is_empty() {
                None
            } else {
                Some(
                    op.volumes
                        .iter()
                        .cloned()
                        .map(|volume| (volume, HashMap::new()))
                        .collect::<HashMap<_, _>>(),
                )
            },
            working_dir: op.working_dir,
            entrypoint: if op.entrypoint.is_empty() {
                None
            } else {
                Some(op.entrypoint)
            },
            // network_disabled: op.network_disabled,
            // mac_address: op.mac_address,
        }
    }
}

/// Runner name, as `RunnerType::Docker`; also the origin of stream errors and a container label.
const RUNNER_NAME: &str = "DOCKER";
/// Method that streams the output; `run` (the default method) returns it at once.
pub const METHOD_RUN_STREAM: &str = "run_stream";
/// Method that runs the command on a terminal, writing client stream input to its stdin.
pub use super::terminal_session::METHOD_RUN_WITH_CLIENT;
const EXEC_MODE: &str = "exec";
const RUN_MODE: &str = "run";

fn cancelled(message: &str) -> anyhow::Error {
    tracing::info!("{}", message);
    JobWorkerError::CancelledError(message.to_string()).into()
}

/// Awaits a Docker call unless the job is cancelled first.
async fn or_cancel<T, E>(
    cancel: &CancellationToken,
    call: impl std::future::Future<Output = std::result::Result<T, E>>,
    cancelled_message: &str,
) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    tokio::select! {
        result = call => result.map_err(Into::into),
        _ = cancel.cancelled() => Err(cancelled(cancelled_message)),
    }
}

fn loaded_docker(docker: &Option<Docker>) -> Result<Docker> {
    docker
        .clone()
        .ok_or_else(|| anyhow!("docker instance is not found"))
}

/// Client input of a `run_with_client` execution, which runs on a terminal.
struct ClientSession {
    feed: mpsc::Receiver<FeedData>,
    size: Option<TerminalSize>,
}

/// Decodes and validates the arguments of a `run` call.
fn prepare_run(arg: &[u8], using: Option<&str>) -> Result<DockerArgs> {
    method::ensure_run_method(using)?;
    let args = ProstMessageCodec::deserialize_message::<DockerArgs>(arg)?;
    method::validate_args(&args, Method::Run)?;
    Ok(args)
}

/// Decodes and validates the arguments of a streaming call, with its overall
/// time limit and, for `run_with_client`, the client input registered before.
fn prepare_stream(
    arg: &[u8],
    using: Option<&str>,
    default_stream_timeout_ms: Option<u64>,
    feed: &mut Option<mpsc::Receiver<FeedData>>,
) -> Result<(
    DockerArgs,
    Option<std::time::Duration>,
    Option<ClientSession>,
)> {
    let method = method::streaming_method(using)?;
    let args = ProstMessageCodec::deserialize_message::<DockerArgs>(arg)?;
    let size = method::validate_args(&args, method)?;
    let timeout = stream_timeout(args.stream_timeout_ms, default_stream_timeout_ms)?;
    let session = if method == Method::RunWithClient {
        let feed = feed.take().ok_or_else(|| {
            super::invalid(
                "the DOCKER run_with_client method requires client input; request it with EnqueueWithClientStream",
            )
        })?;
        Some(ClientSession { feed, size })
    } else {
        None
    };
    Ok((args, timeout, session))
}

//
// run with docker tty and exec with shell
//
#[derive(Debug)]
pub struct DockerExecRunner {
    docker: Option<Docker>,
    instant_id: String,
    // Helper for dependency injection integration (optional for backward compatibility)
    cancel_helper: Option<CancelMonitoringHelper>,
    // Current Docker API timeout in seconds
    current_timeout_sec: u64,
    // Settings of the resident container, kept to recreate it when it cannot be restarted
    create_options: Option<CreateRunnerOptions<String>>,
    default_stream_timeout_ms: Option<u64>,
    // Shared with the output streams so that unfinished execs are stopped
    exec_slot: Arc<ExecSlot>,
    // Client input registered for the next run_with_client execution
    feed_receiver: Option<mpsc::Receiver<FeedData>>,
}

impl DockerExecRunner {
    /// Constructor without cancellation monitoring (for backward compatibility)
    pub fn new() -> Self {
        DockerExecRunner {
            docker: None,
            instant_id: "".to_string(),
            cancel_helper: None,
            current_timeout_sec: DEFAULT_DOCKER_TIMEOUT_SEC,
            create_options: None,
            default_stream_timeout_ms: None,
            exec_slot: Arc::default(),
            feed_receiver: None,
        }
    }

    /// Constructor with cancellation monitoring (DI integration version)
    pub fn new_with_cancel_monitoring(cancel_helper: CancelMonitoringHelper) -> Self {
        let mut runner = Self::new();
        runner.cancel_helper = Some(cancel_helper);
        runner
    }

    /// Unified cancellation token retrieval
    async fn get_cancellation_token(&self) -> CancellationToken {
        if let Some(helper) = &self.cancel_helper {
            helper.get_cancellation_token().await
        } else {
            CancellationToken::new()
        }
    }
    // create and start container
    pub async fn create(
        &mut self,
        image_options: &CreateRunnerOptions<String>,
        timeout_sec: u64,
    ) -> Result<()> {
        let docker = connect_docker_with_timeout(timeout_sec)?;
        self.current_timeout_sec = timeout_sec;
        match docker
            .create_image(Some(image_options.to_docker()), None, None)
            .try_collect::<Vec<_>>()
            .await
        {
            Ok(_d) => {
                let mut config = image_options.to_docker_exec_config();
                config.tty = Some(true);
                config.labels = Some(container_labels(EXEC_MODE, None));

                let id = docker
                    .create_container(None::<CreateContainerOptions>, config)
                    .await
                    .map_err(JobWorkerError::DockerError)?
                    .id;
                tracing::info!("container id: {}", &id);
                docker
                    .start_container(&id, None::<StartContainerOptions>)
                    .await
                    .map_err(JobWorkerError::DockerError)?;

                self.docker = Some(docker);
                self.instant_id = id;
                self.create_options = Some(image_options.clone());
                Ok(())
            }
            Err(e) => Err(JobWorkerError::DockerError(e).into()),
        }
    }

    fn trans_exec_arg(&self, arg: &DockerArgs) -> CreateExecOptions<String> {
        CreateExecOptions {
            cmd: (!arg.cmd.is_empty()).then(|| arg.cmd.clone()),
            user: arg.user.clone(),
            privileged: None,
            env: (!arg.env.is_empty()).then(|| arg.env.clone()),
            working_dir: arg.working_dir.clone(),
            ..Default::default()
        }
    }

    /// Restarts the resident container after its process was killed (the
    /// container ID and file system are kept), recreating it only when it
    /// cannot be started.
    async fn restart_container(&mut self) -> Result<()> {
        let docker = loaded_docker(&self.docker)?;
        let Err(e) = docker
            .start_container(&self.instant_id, None::<StartContainerOptions>)
            .await
        else {
            return Ok(());
        };
        tracing::warn!(
            "failed to restart Docker exec container {}: {}; recreating it",
            self.instant_id,
            e
        );
        if let Err(e) = remove_container_forced(&docker, &self.instant_id).await {
            tracing::debug!(
                "failed to remove Docker exec container {}: {}",
                self.instant_id,
                e
            );
        }
        let options = self
            .create_options
            .clone()
            .ok_or_else(|| anyhow!("Docker exec container settings are not loaded"))?;
        self.create(&options, self.current_timeout_sec).await
    }

    /// Makes the resident container ready for a new exec: an exec left running
    /// by an earlier job is stopped and the container restarted.
    async fn prepare_container(&mut self) -> Result<()> {
        let Some(docker) = self.docker.clone() else {
            return Ok(());
        };
        let slot = self.exec_slot.clone();
        let kill = kill_container(docker, self.instant_id.clone());
        slot.recover(kill, || self.restart_container()).await
    }

    /// Starts an exec in the resident container, after stopping and
    /// restarting it if an earlier exec was left running.
    async fn start(
        &mut self,
        args: &DockerArgs,
        cancel: &CancellationToken,
        session: Option<ClientSession>,
    ) -> Result<StartedExecution> {
        self.prepare_container().await?;
        let clock = ExecutionClock::start();
        let docker = loaded_docker(&self.docker)?;
        let mut options = self.trans_exec_arg(args);
        options.attach_stdout = Some(true);
        options.attach_stderr = Some(true);
        if session.is_some() {
            options.attach_stdin = Some(true);
            options.tty = Some(true);
        }

        if cancel.is_cancelled() {
            return Err(cancelled(
                "Docker exec execution was cancelled before create_exec",
            ));
        }
        let exec_id = or_cancel(
            cancel,
            docker.create_exec(&self.instant_id, options),
            "Docker exec creation was cancelled",
        )
        .await?
        .id;
        // Guarded before the start: once requested, the daemon may run the
        // exec even if the call is then cancelled, dropped or fails.
        let guard = ExecGuard::new(
            self.exec_slot.clone(),
            docker.clone(),
            self.instant_id.clone(),
            exec_id.clone(),
        );
        let start_options = session.is_some().then(|| StartExecOptions {
            tty: true,
            ..Default::default()
        });
        let started = or_cancel(
            cancel,
            docker.start_exec(&exec_id, start_options),
            "Docker exec start was cancelled",
        )
        .await?;
        let StartExecResults::Attached { output, input } = started else {
            tracing::error!("unexpected error: cannot attach container (exec)");
            return Err(anyhow!("unexpected error: cannot attach container (exec)"));
        };
        // The size is only an initial setting, and a command that already
        // exited cannot be resized, so a failure does not fail the job.
        if let Some(size) = session.as_ref().and_then(|session| session.size) {
            let resize = ResizeExecOptions {
                height: size.rows,
                width: size.cols,
            };
            if let Err(e) = docker.resize_exec(&exec_id, resize).await {
                tracing::warn!("failed to set the terminal size of Docker exec {exec_id}: {e}");
            }
        }
        let started = StartedExecution::new(output, ExecutionTarget::Exec(guard), clock);
        Ok(match session {
            Some(session) => started.with_client_feed(session.feed, input, cancel),
            None => started,
        })
    }
}

impl Default for DockerExecRunner {
    fn default() -> Self {
        Self::new()
    }
}
impl RunnerSpec for DockerExecRunner {
    fn name(&self) -> String {
        RUNNER_NAME.to_string()
    }
    fn runner_settings_proto(&self) -> String {
        include_str!("../../protobuf/jobworkerp/runner/docker_runner.proto").to_string()
    }
    fn method_proto_map(&self) -> HashMap<String, proto::jobworkerp::data::MethodSchema> {
        method::method_schemas(EXEC_MODE)
    }

    fn settings_schema(&self) -> String {
        schema_to_json_string!(DockerRunnerSettings, "settings_schema")
    }

    fn collect_stream(
        &self,
        stream: BoxStream<'static, ResultOutputItem>,
        using: Option<&str>,
    ) -> super::CollectStreamFuture {
        method::collect_stream(stream, using)
    }
}
#[async_trait]
impl RunnerTrait for DockerExecRunner {
    // create and start container
    async fn load(&mut self, settings: Vec<u8>) -> Result<()> {
        let op = ProstMessageCodec::deserialize_message::<DockerRunnerSettings>(&settings)?;
        let timeout_sec = op.timeout_sec.unwrap_or(DEFAULT_DOCKER_TIMEOUT_SEC);
        self.default_stream_timeout_ms = op.default_stream_timeout_ms;
        self.create(&op.into(), timeout_sec).await
    }

    async fn run(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> (Result<Vec<u8>>, HashMap<String, String>) {
        let cancellation_token = self.get_cancellation_token().await;
        let result = async {
            let req = prepare_run(arg, using)?;
            let started = self.start(&req, &cancellation_token, None).await?;
            let docker_result = started.collect_result(cancellation_token, &req).await?;
            ProstMessageCodec::serialize_message(&docker_result)
        }
        .await;
        (result, metadata)
    }

    async fn run_stream(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        let cancellation_token = self.get_cancellation_token().await;
        let (req, timeout, session) = prepare_stream(
            arg,
            using,
            self.default_stream_timeout_ms,
            &mut self.feed_receiver,
        )?;
        let started = self.start(&req, &cancellation_token, session).await?;
        Ok(started.into_result_stream(cancellation_token, timeout, req, metadata))
    }

    fn supports_client_stream(&self, using: Option<&str>) -> bool {
        Method::is_client_stream(using)
    }

    fn setup_client_stream_channel(
        &mut self,
        using: Option<&str>,
    ) -> Option<mpsc::Sender<FeedData>> {
        self.supports_client_stream(using)
            .then(|| open_client_feed(&mut self.feed_receiver))
    }

    fn skip_stream_idle_timeout(&self, using: Option<&str>) -> bool {
        self.supports_client_stream(using)
    }
}

//
// docker one time runner (not use tty)
//
#[derive(Debug)]
pub struct DockerRunner {
    docker: Option<Docker>,
    // Helper for dependency injection integration (optional for backward compatibility)
    cancel_helper: Option<CancelMonitoringHelper>,
    // Current Docker API timeout in seconds
    current_timeout_sec: u64,
    default_stream_timeout_ms: Option<u64>,
    // Job of the next container, used for its labels
    job_context: Option<JobContext>,
    // Client input registered for the next run_with_client execution
    feed_receiver: Option<mpsc::Receiver<FeedData>>,
}

impl DockerRunner {
    /// Constructor without cancellation monitoring (for backward compatibility)
    pub fn new() -> Self {
        DockerRunner {
            docker: None,
            cancel_helper: None,
            current_timeout_sec: DEFAULT_DOCKER_TIMEOUT_SEC,
            default_stream_timeout_ms: None,
            job_context: None,
            feed_receiver: None,
        }
    }

    /// Constructor with cancellation monitoring (DI integration version)
    pub fn new_with_cancel_monitoring(cancel_helper: CancelMonitoringHelper) -> Self {
        DockerRunner {
            cancel_helper: Some(cancel_helper),
            ..Self::new()
        }
    }

    /// Unified cancellation token retrieval
    async fn get_cancellation_token(&self) -> CancellationToken {
        if let Some(helper) = &self.cancel_helper {
            helper.get_cancellation_token().await
        } else {
            CancellationToken::new()
        }
    }
    pub async fn create(
        &mut self,
        image_options: &CreateRunnerOptions<String>,
        timeout_sec: u64,
    ) -> Result<()> {
        self.current_timeout_sec = timeout_sec;

        // Only create docker client and pull image if from_image or from_src is specified
        // This avoids creating an unused client when image will be specified in run()
        if image_options.from_image.is_some() || image_options.from_src.is_some() {
            let docker = connect_docker_with_timeout(timeout_sec)?;
            let image_name = image_options.from_image.clone().unwrap_or_default();

            // Check if image exists locally, pull only if not present
            let image_exists = docker.inspect_image(&image_name).await.is_ok();

            if !image_exists {
                tracing::info!("Image {} not found locally, pulling...", &image_name);
                docker
                    .create_image(Some(image_options.to_docker()), None, None)
                    .try_collect::<Vec<_>>()
                    .await
                    .map_err(JobWorkerError::DockerError)?;
            } else {
                tracing::info!("Image {} found locally, skipping pull", &image_name);
            }
            self.docker = Some(docker);
        } else {
            tracing::debug!(
                "docker image is not specified in settings, will be specified in run() method"
            );
        }
        Ok(())
    }
    fn trans_docker_arg_to_config(&self, arg: &DockerArgs) -> ContainerCreateBody {
        // Separate volumes into bind mounts (containing ':') and volume declarations (no ':')
        // This allows docker run -v style syntax: "host:container[:mode]"
        let (binds, volume_declarations): (Vec<_>, Vec<_>) =
            arg.volumes.iter().cloned().partition(|v| v.contains(':'));

        // In bollard 0.20, volumes is Vec<String> instead of HashMap
        let volumes = if volume_declarations.is_empty() {
            None
        } else {
            Some(volume_declarations)
        };

        let binds = (!binds.is_empty()).then_some(binds);
        let network_mode = arg.network_mode.clone().filter(|n| !n.is_empty());
        let host_config = (binds.is_some() || network_mode.is_some()).then(|| HostConfig {
            binds,
            network_mode,
            ..Default::default()
        });

        ContainerCreateBody {
            image: arg.image.clone(),
            cmd: if arg.cmd.is_empty() {
                None
            } else {
                Some(arg.cmd.clone())
            },
            user: arg.user.clone(),
            exposed_ports: if arg.exposed_ports.is_empty() {
                None
            } else {
                Some(arg.exposed_ports.clone())
            },
            env: if arg.env.is_empty() {
                None
            } else {
                Some(arg.env.clone())
            },
            volumes,
            working_dir: arg.working_dir.clone(),
            entrypoint: if arg.entrypoint.is_empty() {
                None
            } else {
                Some(arg.entrypoint.clone())
            },
            network_disabled: arg.network_disabled,
            // mac_address is deprecated since API v1.44
            shell: if arg.shell.is_empty() {
                None
            } else {
                Some(arg.shell.clone())
            },
            host_config,
            ..Default::default()
        }
    }

    /// Creates, attaches and starts a container for one execution. The
    /// returned execution owns the container, so it is removed even when the
    /// runner is dropped first (non-static runners are dropped right after
    /// `run_stream` returns).
    async fn start(
        &mut self,
        arg: &DockerArgs,
        cancel: &CancellationToken,
        session: Option<ClientSession>,
    ) -> Result<StartedExecution> {
        let clock = ExecutionClock::start();
        let create_option = CreateRunnerOptions::new(arg.image.clone());
        // Get timeout from DockerArgs, fallback to current settings timeout
        let timeout_sec = arg.timeout_sec.unwrap_or(self.current_timeout_sec);
        // Reconnect if timeout changed or docker not initialized
        if self.docker.is_none() || timeout_sec != self.current_timeout_sec {
            self.create(&create_option, timeout_sec).await?;
        }
        let docker = loaded_docker(&self.docker)?;
        if cancel.is_cancelled() {
            return Err(cancelled(
                "Docker execution was cancelled before create_image",
            ));
        }

        // Check if image exists locally, pull only if not present
        let image_name = arg.image.clone().unwrap_or_default();
        if image_name.is_empty() {
            return Err(JobWorkerError::InvalidParameter(
                "Docker image name is required but was not provided or is empty".to_string(),
            )
            .into());
        }
        if docker.inspect_image(&image_name).await.is_ok() {
            tracing::info!("Image {} found locally, skipping pull", &image_name);
        } else {
            tracing::info!("Image {} not found locally, pulling...", &image_name);
            or_cancel(
                cancel,
                docker
                    .create_image(Some(create_option.to_docker()), None, None)
                    .try_collect::<Vec<_>>()
                    .map_err(JobWorkerError::DockerError),
                "Docker image creation was cancelled",
            )
            .await?;
        }

        let mut config = self.trans_docker_arg_to_config(arg);
        config.attach_stdout = Some(true);
        config.attach_stderr = Some(true);
        config.labels = Some(container_labels(RUN_MODE, self.job_context));
        if session.is_some() {
            config.open_stdin = Some(true);
            config.stdin_once = Some(true);
            config.tty = Some(true);
            config.attach_stdin = Some(true);
        }

        let created = or_cancel(
            cancel,
            docker.create_container(None::<CreateContainerOptions>, config),
            "Docker container creation was cancelled",
        )
        .await?;
        tracing::info!("container id: {}", &created.id);
        let guard = ContainerGuard::new(docker.clone(), created.id);

        // Attach before start so that no output is missed.
        let attach_options = AttachContainerOptions {
            stdin: session.is_some(),
            stdout: true,
            stderr: true,
            stream: true,
            ..Default::default()
        };
        let AttachContainerResults { output, input } = or_cancel(
            cancel,
            docker.attach_container(guard.id(), Some(attach_options)),
            "Docker container attach was cancelled",
        )
        .await?;
        or_cancel(
            cancel,
            docker.start_container(guard.id(), None::<StartContainerOptions>),
            "Docker container start was cancelled",
        )
        .await?;
        // The size is only an initial setting, and a container that already
        // exited cannot be resized, so a failure does not fail the job.
        if let Some(size) = session.as_ref().and_then(|session| session.size) {
            let resize = ResizeContainerTTYOptions {
                h: size.rows.into(),
                w: size.cols.into(),
            };
            let id = guard.id();
            if let Err(e) = docker.resize_container_tty(id, resize).await {
                tracing::warn!("failed to set the terminal size of Docker container {id}: {e}");
            }
        }
        let started = StartedExecution::new(output, ExecutionTarget::Container(guard), clock);
        Ok(match session {
            Some(session) => started.with_client_feed(session.feed, input, cancel),
            None => started,
        })
    }
}

impl Default for DockerRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl RunnerSpec for DockerRunner {
    fn name(&self) -> String {
        RUNNER_NAME.to_string()
    }
    fn runner_settings_proto(&self) -> String {
        include_str!("../../protobuf/jobworkerp/runner/docker_runner.proto").to_string()
    }
    fn method_proto_map(&self) -> HashMap<String, proto::jobworkerp::data::MethodSchema> {
        method::method_schemas(RUN_MODE)
    }
    fn settings_schema(&self) -> String {
        schema_to_json_string!(DockerRunnerSettings, "settings_schema")
    }

    fn collect_stream(
        &self,
        stream: BoxStream<'static, ResultOutputItem>,
        using: Option<&str>,
    ) -> super::CollectStreamFuture {
        method::collect_stream(stream, using)
    }
}

#[async_trait]
impl RunnerTrait for DockerRunner {
    // create and start container
    async fn load(&mut self, settings: Vec<u8>) -> Result<()> {
        let op = ProstMessageCodec::deserialize_message::<DockerRunnerSettings>(&settings)?;
        let timeout_sec = op.timeout_sec.unwrap_or(DEFAULT_DOCKER_TIMEOUT_SEC);
        self.default_stream_timeout_ms = op.default_stream_timeout_ms;
        self.create(&op.into(), timeout_sec).await
    }
    async fn run(
        &mut self,
        args: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> (Result<Vec<u8>>, HashMap<String, String>) {
        let cancellation_token = self.get_cancellation_token().await;
        let result = async {
            let arg = prepare_run(args, using)?;
            let started = self.start(&arg, &cancellation_token, None).await?;
            let docker_result = started.collect_result(cancellation_token, &arg).await?;
            ProstMessageCodec::serialize_message(&docker_result)
        }
        .await;
        (result, metadata)
    }
    async fn run_stream(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> Result<BoxStream<'static, ResultOutputItem>> {
        let cancellation_token = self.get_cancellation_token().await;
        let (arg, timeout, session) = prepare_stream(
            arg,
            using,
            self.default_stream_timeout_ms,
            &mut self.feed_receiver,
        )?;
        let started = self.start(&arg, &cancellation_token, session).await?;
        Ok(started.into_result_stream(cancellation_token, timeout, arg, metadata))
    }

    fn supports_client_stream(&self, using: Option<&str>) -> bool {
        Method::is_client_stream(using)
    }

    fn setup_client_stream_channel(
        &mut self,
        using: Option<&str>,
    ) -> Option<mpsc::Sender<FeedData>> {
        self.supports_client_stream(using)
            .then(|| open_client_feed(&mut self.feed_receiver))
    }

    fn skip_stream_idle_timeout(&self, using: Option<&str>) -> bool {
        self.supports_client_stream(using)
    }
}

// CancelMonitoring implementation for DockerExecRunner
#[async_trait]
impl super::cancellation::CancelMonitoring for DockerExecRunner {
    /// Initialize cancellation monitoring for specific job
    async fn setup_cancellation_monitoring(
        &mut self,
        job_id: JobId,
        job_data: &JobData,
    ) -> Result<Option<JobResult>> {
        tracing::debug!(
            "Setting up cancellation monitoring for DockerExecRunner job {}",
            job_id.value
        );

        // Clear branching based on helper availability
        if let Some(helper) = &mut self.cancel_helper {
            helper.setup_monitoring_impl(job_id, job_data).await
        } else {
            tracing::trace!("No cancel helper available, continuing with normal execution");
            Ok(None) // Continue with normal execution
        }
    }

    /// Cleanup cancellation monitoring. Also runs when a pooled runner is
    /// reused, after the pool cancelled the previous job's token.
    async fn cleanup_cancellation_monitoring(&mut self) -> Result<()> {
        tracing::trace!("Cleaning up cancellation monitoring for DockerExecRunner");
        self.feed_receiver = None;
        if let Some(helper) = &mut self.cancel_helper {
            helper.cleanup_monitoring_impl().await?;
        }
        Ok(())
    }

    /// Signals the cancellation token and stops a running exec. The pool calls
    /// this whenever the runner is reused, so without a running exec it only
    /// cancels the token; it never fails because the pool unwraps the result.
    async fn request_cancellation(&mut self) -> Result<()> {
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if !token.is_cancelled() {
                token.cancel();
                tracing::debug!("DockerExecRunner: cancellation token signaled");
            }
        } else {
            tracing::warn!("DockerExecRunner: no cancellation helper available");
        }
        if let Some(docker) = self.docker.clone()
            && self
                .exec_slot
                .abort(None, kill_container(docker, self.instant_id.clone()))
        {
            tracing::info!(
                "DockerExecRunner: stopping the running exec by killing container {}",
                self.instant_id
            );
        }
        Ok(())
    }
}

impl UseCancelMonitoringHelper for DockerExecRunner {
    fn cancel_monitoring_helper(&self) -> Option<&CancelMonitoringHelper> {
        self.cancel_helper.as_ref()
    }
}

impl Drop for DockerExecRunner {
    fn drop(&mut self) {
        // Clean up the resident container when DockerExecRunner is dropped
        let Some(docker) = self.docker.take() else {
            return;
        };
        let container_id = std::mem::take(&mut self.instant_id);
        if container_id.is_empty() {
            return;
        }
        let what = format!("clean up Docker exec container {container_id}");
        spawn_on_current_runtime(
            async move {
                // Graceful stop (SIGTERM with 10 second timeout), then force remove
                let stop = StopContainerOptions {
                    t: Some(10),
                    ..Default::default()
                };
                if let Err(e) = docker.stop_container(&container_id, Some(stop)).await {
                    tracing::warn!(
                        "DockerExecRunner Drop: failed to stop container {}: {}",
                        container_id,
                        e
                    );
                }
                if let Err(e) = remove_container_forced(&docker, &container_id).await {
                    tracing::warn!(
                        "DockerExecRunner Drop: failed to remove container {}: {}",
                        container_id,
                        e
                    );
                }
                tracing::info!(
                    "DockerExecRunner Drop: container {} stopped and removed",
                    container_id
                );
            },
            &what,
        );
    }
}

// CancelMonitoring implementation for DockerRunner
#[async_trait]
impl super::cancellation::CancelMonitoring for DockerRunner {
    /// Initialize cancellation monitoring for specific job
    async fn setup_cancellation_monitoring(
        &mut self,
        job_id: JobId,
        job_data: &JobData,
    ) -> Result<Option<JobResult>> {
        tracing::debug!(
            "Setting up cancellation monitoring for DockerRunner job {}",
            job_id.value
        );
        self.job_context = Some(JobContext {
            job_id: job_id.value,
            worker_id: job_data.worker_id.map(|id| id.value),
        });

        // Clear branching based on helper availability
        if let Some(helper) = &mut self.cancel_helper {
            helper.setup_monitoring_impl(job_id, job_data).await
        } else {
            tracing::trace!("No cancel helper available, continuing with normal execution");
            Ok(None) // Continue with normal execution
        }
    }

    /// Cleanup cancellation monitoring
    async fn cleanup_cancellation_monitoring(&mut self) -> Result<()> {
        tracing::trace!("Cleaning up cancellation monitoring for DockerRunner");
        self.job_context = None;
        self.feed_receiver = None;
        if let Some(helper) = &mut self.cancel_helper {
            helper.cleanup_monitoring_impl().await?;
        }
        Ok(())
    }

    /// Signals the cancellation token. The container of a running execution is
    /// removed by the execution itself when it observes the cancellation or is dropped.
    async fn request_cancellation(&mut self) -> Result<()> {
        if let Some(helper) = &self.cancel_helper {
            let token = helper.get_cancellation_token().await;
            if !token.is_cancelled() {
                token.cancel();
                tracing::debug!("DockerRunner: cancellation token signaled");
            }
        }
        Ok(())
    }
}

impl UseCancelMonitoringHelper for DockerRunner {
    fn cancel_monitoring_helper(&self) -> Option<&CancelMonitoringHelper> {
        self.cancel_helper.as_ref()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::jobworkerp::runner::DockerResult;
    use crate::runner::cancellation::{
        CancelMonitoring, CancellationSetupResult, RunnerCancellationManager,
    };
    use async_trait::async_trait;
    use proto::DEFAULT_METHOD_NAME;
    use proto::jobworkerp::data::RunnerType;
    use proto::jobworkerp::data::{JobData, JobId};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn rustls_provider_setup_is_idempotent() {
        install_rustls_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());

        install_rustls_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    /// Test stub for RunnerCancellationManager
    /// Simple implementation that wraps a CancellationToken for unit testing
    #[derive(Debug)]
    struct TestCancellationManager {
        token: CancellationToken,
        is_cancelled: Arc<AtomicBool>,
    }

    impl TestCancellationManager {
        fn new() -> Self {
            Self {
                token: CancellationToken::new(),
                is_cancelled: Arc::new(AtomicBool::new(false)),
            }
        }

        fn new_cancelled() -> Self {
            let manager = Self::new();
            manager.token.cancel();
            manager.is_cancelled.store(true, Ordering::SeqCst);
            manager
        }
    }

    #[async_trait]
    impl RunnerCancellationManager for TestCancellationManager {
        async fn setup_monitoring(
            &mut self,
            _job_id: &JobId,
            _job_data: &JobData,
        ) -> Result<CancellationSetupResult> {
            if self.is_cancelled.load(Ordering::SeqCst) {
                Ok(CancellationSetupResult::AlreadyCancelled)
            } else {
                Ok(CancellationSetupResult::MonitoringStarted)
            }
        }

        async fn cleanup_monitoring(&mut self) -> Result<()> {
            Ok(())
        }

        async fn get_token(&self) -> CancellationToken {
            self.token.clone()
        }

        fn is_cancelled(&self) -> bool {
            self.is_cancelled.load(Ordering::SeqCst)
        }
    }

    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn run_test() -> Result<()> {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let mut runner1 = DockerRunner::new();
        runner1
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await?;
        let mut runner2 = DockerRunner::new();
        runner2
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await?;
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["ls".to_string(), "-alh".to_string(), "/".to_string()],
            ..Default::default()
        })?;
        let handle1 = tokio::spawn(async move {
            let res = runner1.run(&arg, HashMap::new(), None).await;
            tracing::info!("result:{:?}", &res);
            res
        });

        let arg2 = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["echo".to_string(), "run in docker container".to_string()],
            ..Default::default()
        })?;
        let handle2 = tokio::spawn(async move {
            let res = runner2.run(&arg2, HashMap::new(), None).await;
            tracing::info!("result:{:?}", &res);
            res
        });

        let r = tokio::join!(handle1, handle2);
        tracing::info!("result:{:?}", &r);

        Ok(())
    }

    /// Test that DockerRunner returns properly encoded DockerResult with separated stdout/stderr
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_result_decode() {
        eprintln!("=== Testing DockerRunner result decoding ===");

        let mut runner = DockerRunner::new();

        // Run a command that outputs to both stdout and stderr
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo 'stdout message' && echo 'stderr message' >&2".to_string(),
            ],
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        let result_bytes = result.expect("DockerRunner should succeed");
        let docker_result: DockerResult = ProstMessageCodec::deserialize_message(&result_bytes)
            .expect("Should decode DockerResult");

        eprintln!("DockerResult: {:?}", docker_result);

        // Verify stdout contains expected output
        assert!(
            docker_result
                .stdout
                .as_ref()
                .is_some_and(|s| s.contains("stdout message")),
            "stdout should contain 'stdout message', got: {:?}",
            docker_result.stdout
        );

        // Verify stderr contains expected output
        assert!(
            docker_result
                .stderr
                .as_ref()
                .is_some_and(|s| s.contains("stderr message")),
            "stderr should contain 'stderr message', got: {:?}",
            docker_result.stderr
        );

        // Verify exit code is 0
        assert_eq!(docker_result.exit_code, Some(0), "exit_code should be 0");

        // Verify container_id is present
        assert!(
            docker_result.container_id.is_some(),
            "container_id should be present"
        );

        // Verify timing fields are present
        assert!(
            docker_result.execution_time_ms.is_some(),
            "execution_time_ms should be present"
        );
        assert!(
            docker_result.started_at.is_some(),
            "started_at should be present"
        );

        eprintln!("=== DockerRunner result decode test completed ===");
    }

    /// Test that DockerExecRunner returns properly encoded DockerResult with separated stdout/stderr
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_exec_runner_result_decode() {
        eprintln!("=== Testing DockerExecRunner result decoding ===");

        let mut runner = DockerExecRunner::new();
        runner
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await
            .expect("Failed to create Docker container");

        // Run a command that outputs to both stdout and stderr
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            cmd: vec![
                "sh".to_string(),
                "-c".to_string(),
                "echo 'exec stdout' && echo 'exec stderr' >&2".to_string(),
            ],
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        let result_bytes = result.expect("DockerExecRunner should succeed");
        let docker_result: DockerResult = ProstMessageCodec::deserialize_message(&result_bytes)
            .expect("Should decode DockerResult");

        eprintln!("DockerResult: {:?}", docker_result);

        // Verify stdout contains expected output
        assert!(
            docker_result
                .stdout
                .as_ref()
                .is_some_and(|s| s.contains("exec stdout")),
            "stdout should contain 'exec stdout', got: {:?}",
            docker_result.stdout
        );

        // Verify stderr contains expected output
        assert!(
            docker_result
                .stderr
                .as_ref()
                .is_some_and(|s| s.contains("exec stderr")),
            "stderr should contain 'exec stderr', got: {:?}",
            docker_result.stderr
        );

        // Verify exit code is 0
        assert_eq!(docker_result.exit_code, Some(0), "exit_code should be 0");

        // Verify container_id is present
        assert!(
            docker_result.container_id.is_some(),
            "container_id should be present"
        );

        eprintln!("=== DockerExecRunner result decode test completed ===");
    }

    /// Test DockerRunner with non-zero exit code
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_nonzero_exit_code() {
        eprintln!("=== Testing DockerRunner with non-zero exit code ===");

        let mut runner = DockerRunner::new();

        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 42".to_string()],
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        let result_bytes =
            result.expect("DockerRunner should return result even with non-zero exit");
        let docker_result: DockerResult = ProstMessageCodec::deserialize_message(&result_bytes)
            .expect("Should decode DockerResult");

        eprintln!("DockerResult: {:?}", docker_result);

        // Verify exit code is 42
        assert_eq!(
            docker_result.exit_code,
            Some(42),
            "exit_code should be 42, got: {:?}",
            docker_result.exit_code
        );

        eprintln!("=== DockerRunner non-zero exit code test completed ===");
    }

    /// Test DockerRunner with treat_nonzero_as_error enabled
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_treat_nonzero_as_error() {
        eprintln!("=== Testing DockerRunner with treat_nonzero_as_error ===");

        let mut runner = DockerRunner::new();

        // Test with non-zero exit code and treat_nonzero_as_error=true
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()],
            treat_nonzero_as_error: true,
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        // Should return an error
        assert!(
            result.is_err(),
            "DockerRunner should return error when treat_nonzero_as_error=true and exit code is non-zero"
        );

        let err = result.unwrap_err();
        let err_str = err.to_string();
        eprintln!("Error: {}", err_str);
        assert!(
            err_str.contains("exited with code"),
            "Error message should mention exit code: {}",
            err_str
        );

        eprintln!("=== DockerRunner treat_nonzero_as_error test completed ===");
    }

    /// Test DockerRunner with custom success_exit_codes
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_custom_success_exit_codes() {
        eprintln!("=== Testing DockerRunner with custom success_exit_codes ===");

        let mut runner = DockerRunner::new();

        // Test with exit code 1 allowed via success_exit_codes
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()],
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        // Should succeed because 1 is in success_exit_codes
        let result_bytes =
            result.expect("DockerRunner should succeed when exit code is in success_exit_codes");
        let docker_result: DockerResult = ProstMessageCodec::deserialize_message(&result_bytes)
            .expect("Should decode DockerResult");

        eprintln!("DockerResult: {:?}", docker_result);
        assert_eq!(docker_result.exit_code, Some(1), "exit_code should be 1");

        // Now test with exit code 2 which is NOT in success_exit_codes
        let mut runner2 = DockerRunner::new();
        let arg2 = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 2".to_string()],
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            ..Default::default()
        })
        .unwrap();

        let (result2, _metadata2) = runner2.run(&arg2, HashMap::new(), None).await;

        // Should fail because 2 is NOT in success_exit_codes
        assert!(
            result2.is_err(),
            "DockerRunner should return error when exit code is not in success_exit_codes"
        );

        eprintln!("=== DockerRunner custom success_exit_codes test completed ===");
    }

    /// Test DockerExecRunner with treat_nonzero_as_error enabled
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_exec_runner_treat_nonzero_as_error() {
        eprintln!("=== Testing DockerExecRunner with treat_nonzero_as_error ===");

        let mut runner = DockerExecRunner::new();
        runner
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await
            .expect("Failed to create Docker container");

        // Test with non-zero exit code and treat_nonzero_as_error=true
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()],
            treat_nonzero_as_error: true,
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        // Should return an error
        assert!(
            result.is_err(),
            "DockerExecRunner should return error when treat_nonzero_as_error=true and exit code is non-zero"
        );

        let err = result.unwrap_err();
        let err_str = err.to_string();
        eprintln!("Error: {}", err_str);
        assert!(
            err_str.contains("exited with code"),
            "Error message should mention exit code: {}",
            err_str
        );

        eprintln!("=== DockerExecRunner treat_nonzero_as_error test completed ===");
    }

    /// Test DockerExecRunner with custom success_exit_codes
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_exec_runner_custom_success_exit_codes() {
        eprintln!("=== Testing DockerExecRunner with custom success_exit_codes ===");

        let mut runner = DockerExecRunner::new();
        runner
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await
            .expect("Failed to create Docker container");

        // Test with exit code 1 allowed via success_exit_codes
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 1".to_string()],
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            ..Default::default()
        })
        .unwrap();

        let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;

        // Should succeed because 1 is in success_exit_codes
        let result_bytes = result
            .expect("DockerExecRunner should succeed when exit code is in success_exit_codes");
        let docker_result: DockerResult = ProstMessageCodec::deserialize_message(&result_bytes)
            .expect("Should decode DockerResult");

        eprintln!("DockerResult: {:?}", docker_result);
        assert_eq!(docker_result.exit_code, Some(1), "exit_code should be 1");

        // Test with exit code 2 which is NOT in success_exit_codes
        let arg2 = ProstMessageCodec::serialize_message(&DockerArgs {
            cmd: vec!["sh".to_string(), "-c".to_string(), "exit 2".to_string()],
            treat_nonzero_as_error: true,
            success_exit_codes: vec![0, 1],
            ..Default::default()
        })
        .unwrap();

        let (result2, _metadata2) = runner.run(&arg2, HashMap::new(), None).await;

        // Should fail because 2 is NOT in success_exit_codes
        assert!(
            result2.is_err(),
            "DockerExecRunner should return error when exit code is not in success_exit_codes"
        );

        eprintln!("=== DockerExecRunner custom success_exit_codes test completed ===");
    }

    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_exec_pre_execution_cancellation() {
        eprintln!("=== Testing Docker Exec Runner pre-execution cancellation ===");

        // Create runner with pre-cancelled cancellation manager
        let cancel_helper =
            CancelMonitoringHelper::new(Box::new(TestCancellationManager::new_cancelled()));
        let mut runner = DockerExecRunner::new_with_cancel_monitoring(cancel_helper);

        // Initialize Docker instance first (required for cancellation check to be reached)
        runner
            .create(
                &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                DEFAULT_DOCKER_TIMEOUT_SEC,
            )
            .await
            .expect("Failed to create Docker container");

        use crate::jobworkerp::runner::DockerArgs;
        let arg = DockerArgs {
            cmd: vec!["sleep".to_string(), "10".to_string()],
            ..Default::default()
        };

        let start_time = std::time::Instant::now();
        let (result, _metadata) = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;
        let elapsed = start_time.elapsed();

        eprintln!("Execution completed in {elapsed:?}");

        // The command should be cancelled
        match result {
            Ok(_) => {
                panic!("Docker exec command should have been cancelled but completed normally");
            }
            Err(e) => {
                eprintln!("Docker exec command was cancelled as expected: {e}");
                let err_str = e.to_string().to_lowercase();
                assert!(
                    err_str.contains("cancel"),
                    "Error should indicate cancellation: {e}"
                );
            }
        }

        // Should complete much faster than 10 seconds due to cancellation
        assert!(
            elapsed.as_millis() < 3000,
            "Cancellation should prevent long execution, took {elapsed:?}"
        );

        // Container cleanup is handled automatically by Drop implementation

        eprintln!("=== Docker Exec pre-execution cancellation test completed ===");
    }

    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_pre_execution_cancellation() {
        eprintln!("=== Testing Docker Runner pre-execution cancellation ===");

        // Create runner with pre-cancelled cancellation manager
        let cancel_helper =
            CancelMonitoringHelper::new(Box::new(TestCancellationManager::new_cancelled()));
        let mut runner = DockerRunner::new_with_cancel_monitoring(cancel_helper);

        use crate::jobworkerp::runner::DockerArgs;
        let arg = DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["sleep".to_string(), "10".to_string()],
            ..Default::default()
        };

        let start_time = std::time::Instant::now();
        let (result, _metadata) = runner
            .run(
                &ProstMessageCodec::serialize_message(&arg).unwrap(),
                HashMap::new(),
                None,
            )
            .await;
        let elapsed = start_time.elapsed();

        eprintln!("Execution completed in {elapsed:?}");

        // The command should be cancelled
        match result {
            Ok(_) => {
                panic!("Docker runner command should have been cancelled but completed normally");
            }
            Err(e) => {
                eprintln!("Docker runner command was cancelled as expected: {e}");
                let err_str = e.to_string().to_lowercase();
                assert!(
                    err_str.contains("cancel"),
                    "Error should indicate cancellation: {e}"
                );
            }
        }

        // Should complete much faster than 10 seconds due to cancellation
        assert!(
            elapsed.as_millis() < 3000,
            "Cancellation should prevent long execution, took {elapsed:?}"
        );

        eprintln!("=== Docker Runner pre-execution cancellation test completed ===");
    }

    /// Counts cleanups so tests can see that pooled runners reset their monitoring.
    #[derive(Debug, Default)]
    struct CleanupCountingManager {
        cleanups: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl RunnerCancellationManager for CleanupCountingManager {
        async fn setup_monitoring(
            &mut self,
            _job_id: &JobId,
            _job_data: &JobData,
        ) -> Result<CancellationSetupResult> {
            Ok(CancellationSetupResult::MonitoringStarted)
        }
        async fn cleanup_monitoring(&mut self) -> Result<()> {
            self.cleanups.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn get_token(&self) -> CancellationToken {
            CancellationToken::new()
        }
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn pooled_runners_clear_cancellation_state_on_reset() {
        // The pool cancels the previous job's token when reusing a runner; the
        // reset must clear it, or the next job starts already cancelled.
        let cleanups = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let helper = || {
            CancelMonitoringHelper::new(Box::new(CleanupCountingManager {
                cleanups: cleanups.clone(),
            }))
        };
        DockerExecRunner::new_with_cancel_monitoring(helper())
            .reset_for_pooling()
            .await
            .unwrap();
        DockerRunner::new_with_cancel_monitoring(helper())
            .reset_for_pooling()
            .await
            .unwrap();
        assert_eq!(cleanups.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn run_stream_without_a_loaded_container_fails_without_panicking() {
        let mut runner = DockerExecRunner::new();
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            cmd: vec!["echo".to_string(), "test".to_string()],
            ..Default::default()
        })
        .unwrap();
        let error = runner
            .run_stream(&arg, HashMap::new(), Some(METHOD_RUN_STREAM))
            .await
            .err()
            .expect("no container is loaded");
        assert!(
            error.to_string().contains("docker instance is not found"),
            "{error:#}"
        );
    }

    /// Docker API stand-in that creates execs but never answers their start;
    /// it fires `on_start` once the start is requested, so the job is
    /// cancelled exactly while `start_exec` is in flight.
    async fn docker_hanging_on_exec_start(on_start: CancellationToken) -> Docker {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let on_start = on_start.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let request_line = String::from_utf8_lossy(&head)
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string();
                    if request_line.contains("/exec/") && request_line.contains("/start") {
                        on_start.cancel();
                        futures::future::pending::<()>().await;
                    }
                    let body = r#"{"Id":"exec-1"}"#;
                    let response = format!(
                        "HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Docker::connect_with_http(&format!("http://{addr}"), 5, API_DEFAULT_VERSION).unwrap()
    }

    #[tokio::test]
    async fn cancelling_while_an_exec_starts_restarts_the_container_before_the_next_job() {
        let token = CancellationToken::new();
        let mut runner = DockerExecRunner::new();
        runner.docker = Some(docker_hanging_on_exec_start(token.clone()).await);
        runner.instant_id = "resident".to_string();
        let args = DockerArgs {
            cmd: vec!["sleep".to_string(), "300".to_string()],
            ..Default::default()
        };
        let error = runner
            .start(&args, &token, None)
            .await
            .err()
            .expect("cancelled while starting");
        assert!(
            matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::CancelledError(m)) if m.contains("start")
            ),
            "{error:#}"
        );

        // The daemon may already run the exec, so the container is reset.
        assert!(runner.exec_slot.restarts_before_next_exec().await);
    }

    #[tokio::test]
    async fn methods_reject_wrong_streaming_mode_and_invalid_arguments() {
        let invalid = |result: Result<()>| {
            let error = result.expect_err("must be rejected");
            assert!(
                matches!(
                    error.downcast_ref::<JobWorkerError>(),
                    Some(JobWorkerError::InvalidParameter(_))
                ),
                "{error:#}"
            );
        };
        let arg = |stream_timeout_ms| {
            ProstMessageCodec::serialize_message(&DockerArgs {
                image: Some("busybox:latest".to_string()),
                cmd: vec!["echo".to_string()],
                stream_timeout_ms,
                ..Default::default()
            })
            .unwrap()
        };
        let mut runner = DockerRunner::new();
        // Validation happens before any Docker call, so no daemon is needed.
        for (using, stream_timeout_ms) in [
            (None, None),
            (Some(DEFAULT_METHOD_NAME), None),
            (Some("unknown"), None),
            (Some(METHOD_RUN_STREAM), Some(0)),
        ] {
            invalid(
                runner
                    .run_stream(&arg(stream_timeout_ms), HashMap::new(), using)
                    .await
                    .map(|_| ()),
            );
        }
        for (using, stream_timeout_ms) in [
            (Some(METHOD_RUN_STREAM), None),
            (Some(METHOD_RUN_WITH_CLIENT), None),
            (None, Some(1000)),
        ] {
            invalid(
                runner
                    .run(&arg(stream_timeout_ms), HashMap::new(), using)
                    .await
                    .0
                    .map(|_| ()),
            );
        }
    }

    #[test]
    fn runner_name_matches_the_runner_type() {
        assert_eq!(RUNNER_NAME, RunnerType::Docker.as_str_name());
        assert_eq!(DockerRunner::new().name(), RUNNER_NAME);
    }

    fn runner_types() -> [Box<dyn crate::runner::cancellation::CancellableRunner + Send + Sync>; 2]
    {
        [
            Box::new(DockerRunner::new()),
            Box::new(DockerExecRunner::new()),
        ]
    }

    #[test]
    fn both_runner_types_declare_the_three_methods() {
        for runner in runner_types() {
            let schemas = runner.method_proto_map();
            let mut names: Vec<_> = schemas.keys().map(String::as_str).collect();
            names.sort();
            assert_eq!(
                names,
                [
                    DEFAULT_METHOD_NAME,
                    METHOD_RUN_STREAM,
                    METHOD_RUN_WITH_CLIENT
                ]
            );
        }
    }

    #[tokio::test]
    async fn only_run_with_client_takes_client_input_until_the_runner_returns_to_the_pool() {
        for mut runner in runner_types() {
            for using in [None, Some(METHOD_RUN_STREAM)] {
                assert!(!runner.supports_client_stream(using));
                assert!(!runner.skip_stream_idle_timeout(using));
                assert!(runner.setup_client_stream_channel(using).is_none());
            }
            assert!(runner.supports_client_stream(Some(METHOD_RUN_WITH_CLIENT)));
            assert!(runner.skip_stream_idle_timeout(Some(METHOD_RUN_WITH_CLIENT)));
            let feed = runner
                .setup_client_stream_channel(Some(METHOD_RUN_WITH_CLIENT))
                .unwrap();
            assert!(!feed.is_closed(), "the runner keeps the client input");
            runner.cleanup_cancellation_monitoring().await.unwrap();
            assert!(feed.is_closed(), "a pooled runner drops stale client input");
        }
    }

    #[tokio::test]
    async fn run_with_client_without_registered_client_input_is_rejected() {
        let arg = ProstMessageCodec::serialize_message(&DockerArgs {
            image: Some("busybox:latest".to_string()),
            cmd: vec!["cat".to_string()],
            ..Default::default()
        })
        .unwrap();
        // Rejected before any Docker call, so no daemon is needed.
        for mut runner in runner_types() {
            let error = runner
                .run_stream(&arg, HashMap::new(), Some(METHOD_RUN_WITH_CLIENT))
                .await
                .err()
                .expect("no client input was registered");
            assert!(
                matches!(
                    error.downcast_ref::<JobWorkerError>(),
                    Some(JobWorkerError::InvalidParameter(m)) if m.contains("EnqueueWithClientStream")
                ),
                "{error:#}"
            );
        }
    }

    /// Test request_cancellation for DockerExecRunner
    #[tokio::test]
    async fn test_docker_exec_request_cancellation() {
        eprintln!("=== Testing DockerExecRunner request_cancellation ===");

        let cancel_helper = CancelMonitoringHelper::new(Box::new(TestCancellationManager::new()));
        let mut runner = DockerExecRunner::new_with_cancel_monitoring(cancel_helper);

        // Request cancellation
        let result = runner.request_cancellation().await;
        assert!(result.is_ok(), "request_cancellation should succeed");

        // Verify cancellation token is now cancelled
        if let Some(helper) = runner.cancel_monitoring_helper() {
            let token = helper.get_cancellation_token().await;
            assert!(
                token.is_cancelled(),
                "Token should be cancelled after request_cancellation"
            );
        }

        eprintln!("✓ DockerExecRunner request_cancellation test completed");
    }

    /// Test request_cancellation for DockerRunner
    #[tokio::test]
    async fn test_docker_runner_request_cancellation() {
        eprintln!("=== Testing DockerRunner request_cancellation ===");

        let cancel_helper = CancelMonitoringHelper::new(Box::new(TestCancellationManager::new()));
        let mut runner = DockerRunner::new_with_cancel_monitoring(cancel_helper);

        // Request cancellation
        let result = runner.request_cancellation().await;
        assert!(result.is_ok(), "request_cancellation should succeed");

        // Verify cancellation token is now cancelled
        if let Some(helper) = runner.cancel_monitoring_helper() {
            let token = helper.get_cancellation_token().await;
            assert!(
                token.is_cancelled(),
                "Token should be cancelled after request_cancellation"
            );
        }

        eprintln!("✓ DockerRunner request_cancellation test completed");
    }

    /// Test that DockerExecRunner Drop stops and removes the container
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_exec_runner_drop_stops_container() {
        eprintln!("=== Testing DockerExecRunner Drop stops container ===");

        let container_id: String;

        // Create runner and container in a scope so Drop is called when scope ends
        {
            let mut runner = DockerExecRunner::new();
            runner
                .create(
                    &CreateRunnerOptions::new(Some("busybox:latest".to_string())),
                    DEFAULT_DOCKER_TIMEOUT_SEC,
                )
                .await
                .expect("Failed to create Docker container");

            // Store container ID for verification
            container_id = runner.instant_id.clone();
            assert!(!container_id.is_empty(), "Container ID should be set");

            // Verify container is running
            let docker = connect_docker_with_timeout(DEFAULT_DOCKER_TIMEOUT_SEC)
                .expect("Failed to connect to Docker");
            let inspect = docker.inspect_container(&container_id, None).await;
            assert!(inspect.is_ok(), "Container should exist before Drop");

            eprintln!("Container {} created and running", container_id);

            // Runner will be dropped here, triggering cleanup
        }

        // Wait for the background cleanup task to complete
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;

        // Verify container no longer exists
        let docker = connect_docker_with_timeout(DEFAULT_DOCKER_TIMEOUT_SEC)
            .expect("Failed to connect to Docker");
        let inspect = docker.inspect_container(&container_id, None).await;
        assert!(
            inspect.is_err(),
            "Container should be removed after Drop, but it still exists"
        );

        eprintln!(
            "✓ Container {} was stopped and removed by Drop",
            container_id
        );
        eprintln!("=== DockerExecRunner Drop test completed ===");
    }

    /// Test that an unfinished run-mode execution removes its container when dropped
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn test_docker_runner_drop_stops_container() {
        eprintln!("=== Testing DockerRunner Drop stops container ===");

        let container_id: String;

        // Create container directly and set it to DockerRunner to test Drop behavior
        {
            let docker = connect_docker_with_timeout(DEFAULT_DOCKER_TIMEOUT_SEC)
                .expect("Failed to connect to Docker");

            // Create a container that sleeps
            let config = ContainerCreateBody {
                image: Some("busybox:latest".to_string()),
                cmd: Some(vec!["sleep".to_string(), "300".to_string()]),
                ..Default::default()
            };

            let created = docker
                .create_container(None::<CreateContainerOptions>, config)
                .await
                .expect("Failed to create container");
            container_id = created.id.clone();

            // Start the container
            docker
                .start_container(&container_id, None::<StartContainerOptions>)
                .await
                .expect("Failed to start container");

            eprintln!("Container {} created and running", container_id);

            // An execution that is not finished owns its container through
            // the guard; dropping it must remove the container.
            drop(execution::ContainerGuard::new(docker, container_id.clone()));
        }

        // Wait for the background cleanup task to complete
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;

        // Verify container no longer exists
        let docker = connect_docker_with_timeout(DEFAULT_DOCKER_TIMEOUT_SEC)
            .expect("Failed to connect to Docker");
        let inspect = docker.inspect_container(&container_id, None).await;
        assert!(
            inspect.is_err(),
            "Container should be removed after Drop, but it still exists"
        );

        eprintln!(
            "✓ Container {} was stopped and removed by Drop",
            container_id
        );
        eprintln!("=== DockerRunner Drop test completed ===");
    }

    fn host_config_for(args: DockerArgs) -> Option<HostConfig> {
        DockerRunner::new()
            .trans_docker_arg_to_config(&args)
            .host_config
    }

    #[test]
    fn network_mode_is_passed_to_host_config_without_volumes() {
        let host_config = host_config_for(DockerArgs {
            network_mode: Some("myproject_default".to_string()),
            ..Default::default()
        })
        .expect("network_mode alone must create a host config");
        assert_eq!(
            host_config.network_mode.as_deref(),
            Some("myproject_default")
        );
        assert_eq!(host_config.binds, None);
    }

    #[test]
    fn network_mode_is_combined_with_bind_mounts() {
        let host_config = host_config_for(DockerArgs {
            volumes: vec!["/host:/container".to_string()],
            network_mode: Some("bridge".to_string()),
            ..Default::default()
        })
        .expect("host config");
        assert_eq!(host_config.network_mode.as_deref(), Some("bridge"));
        assert_eq!(
            host_config.binds,
            Some(vec!["/host:/container".to_string()])
        );
    }

    #[test]
    fn missing_or_empty_network_mode_leaves_the_default_network() {
        for network_mode in [None, Some(String::new())] {
            let args = DockerArgs {
                network_mode: network_mode.clone(),
                ..Default::default()
            };
            assert!(
                host_config_for(args).is_none(),
                "network_mode {network_mode:?} must not create a host config"
            );
        }
    }

    /// A user-defined network with a one-shot TCP service on it.
    /// Removed on drop so a failing test does not leak Docker resources.
    struct TestNetwork {
        network: String,
        service: String,
    }

    impl TestNetwork {
        const PORT: u16 = 7777;

        fn docker_cli(args: &[&str]) -> std::process::ExitStatus {
            std::process::Command::new("docker")
                .args(args)
                .output()
                .expect("docker CLI must be available")
                .status
        }

        fn start(name: &str) -> Self {
            let suffix = format!("{name}-{}", std::process::id());
            let this = TestNetwork {
                network: format!("jobworkerp-test-net-{suffix}"),
                service: format!("jobworkerp-test-svc-{suffix}"),
            };
            assert!(Self::docker_cli(&["network", "create", &this.network]).success());
            let listen = format!("echo pong | nc -l -p {}", Self::PORT);
            assert!(
                Self::docker_cli(&[
                    "run",
                    "-d",
                    "--rm",
                    "--name",
                    &this.service,
                    "--network",
                    &this.network,
                    "busybox:latest",
                    "sh",
                    "-c",
                    &listen,
                ])
                .success()
            );
            this
        }

        /// Runs a container that retries connecting to the service by name.
        async fn connect_from_job(&self, network_disabled: Option<bool>) -> DockerResult {
            let mut runner = DockerRunner::new();
            let arg = ProstMessageCodec::serialize_message(&DockerArgs {
                image: Some("busybox:latest".to_string()),
                cmd: vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    format!(
                        "for i in 1 2 3 4 5; do nc {} {} && exit 0; sleep 1; done; exit 1",
                        self.service,
                        Self::PORT
                    ),
                ],
                network_mode: Some(self.network.clone()),
                network_disabled,
                ..Default::default()
            })
            .unwrap();
            let (result, _metadata) = runner.run(&arg, HashMap::new(), None).await;
            ProstMessageCodec::deserialize_message(&result.expect("container must run"))
                .expect("Should decode DockerResult")
        }
    }

    impl Drop for TestNetwork {
        fn drop(&mut self) {
            Self::docker_cli(&["rm", "-f", &self.service]);
            Self::docker_cli(&["network", "rm", &self.network]);
        }
    }

    /// A container joined to a user-defined network reaches another container by name.
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn network_mode_joins_a_user_defined_network() {
        let net = TestNetwork::start("join");
        let docker_result = net.connect_from_job(None).await;
        assert_eq!(docker_result.exit_code, Some(0));
        assert!(
            docker_result
                .stdout
                .as_deref()
                .is_some_and(|stdout| stdout.contains("pong")),
            "stdout should contain the service reply, got: {:?}",
            docker_result.stdout
        );
    }

    /// network_disabled takes precedence: the container gets no networking even
    /// though network_mode names a reachable network.
    #[tokio::test]
    #[ignore = "Requires Docker daemon"]
    async fn network_disabled_overrides_network_mode() {
        let net = TestNetwork::start("disabled");
        let docker_result = net.connect_from_job(Some(true)).await;
        // The client script exits 1 only after every connection attempt failed.
        assert_eq!(
            docker_result.exit_code,
            Some(1),
            "service must be unreachable, got stdout: {:?}",
            docker_result.stdout
        );
    }
}
