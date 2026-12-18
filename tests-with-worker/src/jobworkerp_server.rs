//! A jobworkerp gRPC server and worker running inside the test process, for clients (such as the
//! Agent Server) that need to reach jobworkerp over gRPC as they do in production.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use app::app::plugin_install::PluginInstallContext;
use app::module::AppModule;
use app::module::test::create_plugin_install_test_app;
use grpc_front::front::server::start_server_with_shutdown;
use grpc_utils::GrpcWebCorsOrigins;
use jobworkerp_base::plugin_install_config::PluginInstallConfig;
use jobworkerp_base::test_process::free_port;
use jobworkerp_runner::jobworkerp::runner::llm::LlmRunnerSettings;
use jobworkerp_runner::jobworkerp::runner::llm::llm_runner_settings::{
    GenaiRunnerSettings, Settings,
};
use prost::Message;
use proto::jobworkerp::data::{
    JobId, JobResult, ResponseType, RunnerId, RunnerType, StorageType, WorkerData, WorkerId,
};

use crate::{TestWorkerHandle, runner_id_by_name, start_test_worker};

/// Plugin install stays disabled, as in a server started without its settings.
const NO_PLUGINS_RUNNER_DIR: &str = "/no/such/plugins";

/// Standalone jobworkerp (SQLite and in-memory channels) with a worker dispatching its jobs.
pub struct InProcessJobworkerp {
    pub app: Arc<AppModule>,
    addr: SocketAddr,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    worker: Option<TestWorkerHandle>,
}

impl InProcessJobworkerp {
    pub async fn start() -> Result<Self> {
        // Built as in production: runners registered through the app (MCP
        // servers) run on the worker too.
        let app = Arc::new(create_plugin_install_test_app(None).await?);
        let plugin_install = PluginInstallContext::prepare(
            PluginInstallConfig::default(),
            NO_PLUGINS_RUNNER_DIR,
            StorageType::Standalone,
            true,
        )?
        .start(&app)
        .await?;
        let worker = start_test_worker(app.clone()).await?;

        let addr = SocketAddr::from(([127, 0, 0, 1], free_port()));
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let server_app = app.clone();
        tokio::spawn(async move {
            if let Err(error) = start_server_with_shutdown(
                server_app,
                plugin_install,
                addr,
                false,
                GrpcWebCorsOrigins::Disabled,
                None,
                shutdown_rx,
            )
            .await
            {
                tracing::error!("in-process jobworkerp gRPC server failed: {error:?}");
            }
        });
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(addr).await.is_ok() {
                return Ok(Self {
                    app,
                    addr,
                    shutdown: Some(shutdown),
                    worker: Some(worker),
                });
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        bail!("in-process jobworkerp did not start on {addr}")
    }

    /// The gRPC endpoint, in the form a client's `Endpoint` accepts.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// A Direct-response LLM worker whose GenAI client talks to `base_url`.
    pub async fn create_genai_llm_worker(
        &self,
        name: &str,
        model: &str,
        base_url: &str,
    ) -> Result<WorkerId> {
        let settings = LlmRunnerSettings {
            settings: Some(Settings::Genai(GenaiRunnerSettings {
                model: model.to_owned(),
                base_url: Some(base_url.to_owned()),
                system_prompt: None,
            })),
            ..Default::default()
        };
        let runner_id = runner_id_by_name(&self.app, "LLM").await?;
        self.create_direct_worker(name, runner_id, settings.encode_to_vec())
            .await
    }

    /// A Direct-response COMMAND worker.
    pub async fn create_command_worker(&self, name: &str) -> Result<WorkerId> {
        let runner_id = runner_id_by_name(&self.app, "COMMAND").await?;
        self.create_direct_worker(name, runner_id, Vec::new()).await
    }

    /// A Direct-response COMMAND worker that stores its successful results, so that they can be
    /// read later by job ID.
    pub async fn create_command_worker_storing_results(&self, name: &str) -> Result<WorkerId> {
        let runner_id = runner_id_by_name(&self.app, "COMMAND").await?;
        self.app
            .worker_app
            .create(&WorkerData {
                store_success: true,
                ..direct_worker(name, runner_id, Vec::new())
            })
            .await
    }

    /// An MCP_SERVER runner for the Streamable HTTP server at `url`, and a Direct worker of it.
    pub async fn create_mcp_server_worker(&self, name: &str, url: &str) -> Result<WorkerId> {
        // The runner's `sse` transport connects with the Streamable HTTP client.
        let definition = serde_json::json!({"transport": "sse", "url": url}).to_string();
        let runner_id = self
            .app
            .runner_app
            .create_runner(
                name,
                "test MCP server",
                RunnerType::McpServer as i32,
                &definition,
            )
            .await?;
        self.create_direct_worker(name, runner_id, Vec::new()).await
    }

    async fn create_direct_worker(
        &self,
        name: &str,
        runner_id: RunnerId,
        runner_settings: Vec<u8>,
    ) -> Result<WorkerId> {
        self.app
            .worker_app
            .create(&direct_worker(name, runner_id, runner_settings))
            .await
    }

    /// The stored result of a job, once its worker has stored it (`store_success` /
    /// `store_failure`), within `timeout`.
    pub async fn wait_for_stored_result(
        &self,
        job_id: i64,
        timeout: Duration,
    ) -> Result<JobResult> {
        tokio::time::timeout(timeout, async {
            loop {
                if let Some(result) = self.stored_results(job_id).await?.into_iter().next() {
                    return Ok(result);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("the job result was not stored")?
    }

    /// The results stored so far for a job.
    pub async fn stored_results(&self, job_id: i64) -> Result<Vec<JobResult>> {
        self.app
            .job_result_app
            .find_job_result_list_by_job_id(&JobId { value: job_id })
            .await
    }

    pub async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(worker) = self.worker.take() {
            worker.shutdown().await;
        }
    }
}

fn direct_worker(name: &str, runner_id: RunnerId, runner_settings: Vec<u8>) -> WorkerData {
    WorkerData {
        name: name.to_owned(),
        runner_id: Some(runner_id),
        runner_settings,
        response_type: ResponseType::Direct as i32,
        ..Default::default()
    }
}

impl Drop for InProcessJobworkerp {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infra_utils::infra::test::TEST_RUNTIME;
    use jobworkerp_runner::jobworkerp::runner::CommandArgs;
    use proto::jobworkerp::data::StreamingType;
    use std::collections::HashMap;

    #[test]
    fn in_process_jobworkerp_assigns_distinct_job_ids() -> Result<()> {
        TEST_RUNTIME.block_on(async {
            let jobworkerp = InProcessJobworkerp::start().await?;
            let worker_id = jobworkerp
                .create_command_worker("distinct_job_id_cmd")
                .await?;
            let args = CommandArgs {
                command: "echo".to_owned(),
                args: vec!["ok".to_owned()],
                ..Default::default()
            }
            .encode_to_vec();

            let (first_job_id, _, _) = jobworkerp
                .app
                .job_app
                .enqueue_job(
                    Arc::new(HashMap::new()),
                    Some(&worker_id),
                    None,
                    args.clone(),
                    None,
                    0,
                    0,
                    10_000,
                    None,
                    StreamingType::None,
                    None,
                    None,
                )
                .await?;
            let (second_job_id, _, _) = jobworkerp
                .app
                .job_app
                .enqueue_job(
                    Arc::new(HashMap::new()),
                    Some(&worker_id),
                    None,
                    args,
                    None,
                    0,
                    0,
                    10_000,
                    None,
                    StreamingType::None,
                    None,
                    None,
                )
                .await?;

            assert_ne!(
                first_job_id.value, second_job_id.value,
                "enqueued jobs must receive distinct IDs rather than colliding on mock ID 1"
            );
            jobworkerp.shutdown().await;
            Ok(())
        })
    }
}
