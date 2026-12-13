use super::{
    RunnerSpec,
    command::CommandRunnerImpl,
    docker::{DockerExecRunner, DockerRunner},
    function_set_selector::FunctionSetSelectorSpecImpl,
    grpc::GrpcRunnerSpecImpl,
    llm_unified::LLMUnifiedRunnerSpecImpl,
    mcp::{
        McpServerRunnerImpl,
        config::McpServerConfig,
        proxy::{McpServerFactory, McpServerProxy},
    },
    plugins::{PluginFileFilter, PluginLoader, PluginMetadata, PluginRegistration, Plugins},
    python::PythonCommandRunner,
    request::RequestRunner,
    sandbox::SandboxRunner,
    workflow_unified::WorkflowUnifiedRunnerSpecImpl,
};
use anyhow::Result;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::RunnerType;
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct RunnerSpecFactory {
    // TODO to map?
    pub plugins: Arc<Plugins>,
    pub mcp_clients: Arc<McpServerFactory>,
}

impl RunnerSpecFactory {
    pub fn new(plugins: Arc<Plugins>, mcp_clients: Arc<McpServerFactory>) -> Self {
        Self {
            plugins,
            mcp_clients,
        }
    }
    pub async fn load_plugins_from(&self, dir: &str) -> Vec<PluginMetadata> {
        self.plugins.load_plugin_files(dir).await
    }
    /// [`Self::load_plugins_from`] of the files `keep` accepts.
    pub async fn load_plugins_from_where(
        &self,
        dir: &str,
        keep: &PluginFileFilter<'_>,
    ) -> Vec<PluginMetadata> {
        self.plugins.load_plugin_files_where(dir, keep).await
    }
    pub async fn load_plugin(
        &self,
        name: Option<&str>,
        filepath: &str,
        overwrite: bool,
    ) -> Result<PluginMetadata> {
        self.plugins
            .load_plugin_file(name, filepath, overwrite)
            .await
    }
    pub async fn unload_plugins(&self, name: &str) -> Result<bool> {
        self.plugins.runner_plugins().write().await.unload(name)
    }
    pub async fn plugin_registration(&self, name: &str) -> Option<PluginRegistration> {
        self.plugins.plugin_registration(name).await
    }
    /// Undoes a load of `installed` under `name` by putting back `snapshot`
    /// (`None`: no registration); a no-op returning false if the name no
    /// longer points at `installed`. See
    /// [`RunnerPluginLoader::restore_registration`](super::plugins::loader::RunnerPluginLoader::restore_registration).
    pub async fn restore_plugin_registration(
        &self,
        name: &str,
        installed: &Path,
        snapshot: Option<PluginRegistration>,
    ) -> bool {
        self.plugins
            .restore_plugin_registration(name, installed, snapshot)
            .await
    }

    pub async fn load_mcp_server(
        &self,
        name: &str,
        description: &str,
        definition: &str, // transport
    ) -> Result<McpServerProxy> {
        if self.mcp_clients.find_server_config(name).await.is_some() {
            tracing::debug!("MCP server {} already exists", name);
            Err(JobWorkerError::AlreadyExists(format!("MCP server {name} already exists.")).into())
        } else {
            let config = McpServerConfig {
                name: name.to_string(),
                description: Some(description.to_string()),
                transport: toml::from_str(definition)
                    .or_else(|e| {
                        tracing::debug!(
                            "Failed to parse as toml definition as mcp transport: {}",
                            e
                        );
                        serde_json::from_str(definition)
                    })
                    .or_else(|e| {
                        tracing::debug!(
                            "Failed to parse as json definition as mcp transport: {}",
                            e
                        );
                        serde_yaml::from_str(definition)
                    })
                    .map_err(|e| {
                        tracing::debug!(
                            "Failed to parse as yaml definition as mcp transport: {}",
                            e
                        );
                        JobWorkerError::InvalidParameter(
                            "Failed to parse definition as mcp transport.".to_string(),
                        )
                    })?,
            };
            // load mcp server for test (setup connection)
            match self.mcp_clients.add_server(config).await {
                Ok(p) => {
                    tracing::info!("MCP server {} can be connected", name);
                    Ok(p)
                }
                Err(e) => {
                    tracing::error!("Failed to connect to {}: {:#?}", &name, e);
                    Err(e)
                }
            }
        }
    }
    pub async fn unload_mcp_server(&self, name: &str) -> Result<bool> {
        self.mcp_clients.remove_server(name).await
    }

    // use_static: need to specify correctly to create for running (now unused here)
    pub async fn create_runner_spec_by_name(
        &self,
        name: &str,
        use_static: bool,
    ) -> Option<Box<dyn RunnerSpec + Send + Sync>> {
        match RunnerType::from_str_name(name) {
            Some(RunnerType::Command) => {
                #[derive(Debug)]
                #[allow(dead_code)]
                struct DummyCancellationManager;

                #[async_trait::async_trait]
                impl crate::runner::cancellation::RunnerCancellationManager for DummyCancellationManager {
                    async fn setup_monitoring(
                        &mut self,
                        _job_id: &proto::jobworkerp::data::JobId,
                        _job_data: &proto::jobworkerp::data::JobData,
                    ) -> anyhow::Result<crate::runner::cancellation::CancellationSetupResult>
                    {
                        Ok(crate::runner::cancellation::CancellationSetupResult::MonitoringStarted)
                    }

                    async fn cleanup_monitoring(&mut self) -> anyhow::Result<()> {
                        Ok(())
                    }

                    async fn get_token(&self) -> tokio_util::sync::CancellationToken {
                        tokio_util::sync::CancellationToken::new()
                    }

                    fn is_cancelled(&self) -> bool {
                        false
                    }
                }

                Some(Box::new(CommandRunnerImpl::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::PythonCommand) => {
                Some(Box::new(PythonCommandRunner::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::Docker) if use_static => {
                Some(Box::new(DockerExecRunner::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::Docker) => {
                Some(Box::new(DockerRunner::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::HttpRequest) => {
                Some(Box::new(RequestRunner::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::FunctionSetSelector) => {
                Some(Box::new(FunctionSetSelectorSpecImpl::new())
                    as Box<dyn RunnerSpec + Send + Sync>)
            }
            // Unified multi-method runners
            Some(RunnerType::Grpc) => {
                Some(Box::new(GrpcRunnerSpecImpl::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::Llm) => {
                Some(Box::new(LLMUnifiedRunnerSpecImpl::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::Workflow) => {
                Some(Box::new(WorkflowUnifiedRunnerSpecImpl::new())
                    as Box<dyn RunnerSpec + Send + Sync>)
            }
            Some(RunnerType::Sandbox) => {
                Some(Box::new(SandboxRunner::new()) as Box<dyn RunnerSpec + Send + Sync>)
            }
            _ => match self.mcp_clients.as_ref().connect_server(name).await {
                Ok(server) => {
                    tracing::debug!("MCP server found: {}", &name);
                    match McpServerRunnerImpl::new(server, None).await {
                        Ok(mcp_runner) => {
                            Some(Box::new(mcp_runner) as Box<dyn RunnerSpec + Send + Sync>)
                        }
                        Err(e) => {
                            tracing::error!("Failed to initialize MCP runner '{}': {}", name, e);
                            None
                        }
                    }
                }
                _ => self
                    .plugins
                    .runner_plugins()
                    .write()
                    .await
                    .find_plugin_runner_by_name(name)
                    .await
                    .map(|r| Box::new(r) as Box<dyn RunnerSpec + Send + Sync>),
            },
        }
    }
}

/// The `collect_stream` implementation of a runner, resolved by name.
pub enum StreamCollector {
    /// MCP server results, collected without a server connection.
    McpServer,
    Runner(Box<dyn RunnerSpec + Send + Sync>),
}

impl StreamCollector {
    pub fn collect_stream(
        &self,
        stream: futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>,
        using: Option<&str>,
    ) -> super::CollectStreamFuture {
        match self {
            Self::McpServer => super::mcp::collect_mcp_result_stream(stream),
            Self::Runner(spec) => spec.collect_stream(stream, using),
        }
    }
}

impl RunnerSpecFactory {
    /// Resolves the collector of the named runner, or `None` when no runner
    /// has that name.
    ///
    /// MCP servers resolve without creating a runner: their collection only
    /// merges result contents, while creating the runner would spawn or
    /// connect to the server.
    pub async fn stream_collector_by_name(&self, name: &str) -> Option<StreamCollector> {
        if RunnerType::from_str_name(name).is_none()
            && self.mcp_clients.find_server_config(name).await.is_some()
        {
            return Some(StreamCollector::McpServer);
        }
        self.create_runner_spec_by_name(name, false)
            .await
            .map(StreamCollector::Runner)
    }
}

pub trait UseRunnerSpecFactory {
    fn runner_spec_factory(&self) -> &RunnerSpecFactory;
}

#[cfg(test)]
mod test {
    use super::*;
    #[cfg(debug_assertions)]
    pub const TEST_PLUGIN_DIR: &str = "./target/debug,../target/debug";
    #[cfg(not(debug_assertions))]
    pub const TEST_PLUGIN_DIR: &str = "./target/release,../target/release";

    #[test]
    fn test_plugin_directory_matches_build_profile() {
        let expected_profile = if cfg!(debug_assertions) {
            "target/debug"
        } else {
            "target/release"
        };

        assert!(
            TEST_PLUGIN_DIR
                .split(',')
                .all(|path| path.ends_with(expected_profile)),
            "test plugins must use only the current build profile: {TEST_PLUGIN_DIR}"
        );
    }

    #[tokio::test]
    async fn test_new() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
        assert_eq!(
            runner_factory
                .plugins
                .runner_plugins()
                .read()
                .await
                .active_plugin_info()
                .len(),
            // Test, Hello, LegacyCompat, CancelTest and the three install
            // test plugins (PanicCtor fails to load; MistralLocalLLM moved to
            // a separate repository)
            7
        );
        // from plugins
        assert_eq!(
            runner_factory
                .create_runner_spec_by_name("Test", false)
                .await
                .unwrap()
                .name(),
            "Test"
        );
    }

    #[tokio::test]
    async fn test_create_by_name() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        runner_factory.load_plugins_from(TEST_PLUGIN_DIR).await;
        let runner = runner_factory
            .create_runner_spec_by_name(RunnerType::Command.as_str_name(), false)
            .await
            .unwrap();
        assert_eq!(runner.name(), "COMMAND");
    }

    #[tokio::test]
    async fn removed_slack_name_is_not_available_from_the_runner_spec_factory() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );

        assert!(
            runner_factory
                .create_runner_spec_by_name("SLACK_POST_MESSAGE", false)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn sandbox_spec_factory_exposes_both_streaming_methods() {
        use command_utils::protobuf::ProtobufDescriptor;

        let factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        let runner = factory
            .create_runner_spec_by_name(RunnerType::Sandbox.as_str_name(), false)
            .await
            .expect("the built-in SANDBOX runner must be discoverable");
        assert_eq!(runner.name(), RunnerType::Sandbox.as_str_name());
        let settings_proto = runner.runner_settings_proto();
        assert_eq!(
            ProtobufDescriptor::new(&settings_proto)
                .unwrap()
                .get_messages()[0]
                .name(),
            "SandboxRunnerSettings"
        );
        let methods = runner.method_proto_map();
        assert_eq!(methods.len(), 2);
        for (method, expects_client_input) in [("run", false), ("run_with_client", true)] {
            let schema = &methods[method];
            assert_eq!(schema.require_client_stream, expects_client_input);
            assert_eq!(
                ProtobufDescriptor::new(&schema.args_proto)
                    .unwrap()
                    .get_messages()[0]
                    .name(),
                "SandboxExecArgs"
            );
            assert_eq!(
                ProtobufDescriptor::new(&schema.result_proto)
                    .unwrap()
                    .get_messages()[0]
                    .name(),
                "SandboxExecResult"
            );
        }
    }

    #[tokio::test]
    async fn test_create_grpc_runner() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        let runner = runner_factory
            .create_runner_spec_by_name(RunnerType::Grpc.as_str_name(), false)
            .await
            .unwrap();
        assert_eq!(runner.name(), "GRPC");

        let methods = runner.method_proto_map();
        assert!(methods.contains_key("unary"));
        assert!(methods.contains_key("streaming"));
        assert_eq!(methods.len(), 2);
    }

    #[tokio::test]
    async fn test_create_unified_llm_runner() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        let runner = runner_factory
            .create_runner_spec_by_name(RunnerType::Llm.as_str_name(), false)
            .await
            .unwrap();
        assert_eq!(runner.name(), "LLM");

        // Verify method_proto_map has all unified LLM methods.
        let methods = runner.method_proto_map();
        assert!(methods.contains_key("completion"));
        assert!(methods.contains_key("chat"));
        assert!(methods.contains_key("embedding"));
        assert!(methods.contains_key("token_count"));
        assert_eq!(methods.len(), 4);
    }

    #[tokio::test]
    async fn test_create_unified_workflow_runner() {
        let runner_factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        let runner = runner_factory
            .create_runner_spec_by_name(RunnerType::Workflow.as_str_name(), false)
            .await
            .unwrap();
        assert_eq!(runner.name(), "WORKFLOW");

        // Verify method_proto_map has both methods
        let methods = runner.method_proto_map();
        assert!(methods.contains_key("run"));
        assert!(methods.contains_key("create"));
        assert_eq!(methods.len(), 2);
    }

    fn stream_of(
        items: Vec<proto::jobworkerp::data::ResultOutputItem>,
    ) -> futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem> {
        use futures::StreamExt;
        futures::stream::iter(items).boxed()
    }

    fn data_item(bytes: Vec<u8>) -> proto::jobworkerp::data::ResultOutputItem {
        proto::jobworkerp::data::ResultOutputItem {
            item: Some(proto::jobworkerp::data::result_output_item::Item::Data(
                bytes,
            )),
        }
    }

    #[tokio::test]
    async fn stream_collector_by_name_uses_the_builtin_collector() -> Result<()> {
        use crate::jobworkerp::runner::CommandResult;
        use prost::Message;
        let factory = RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        );
        let chunk = |s: &str| {
            data_item(
                CommandResult {
                    stdout: Some(s.to_string()),
                    ..Default::default()
                }
                .encode_to_vec(),
            )
        };
        let stream = stream_of(vec![
            chunk("a"),
            chunk("b"),
            proto::stream_error::normal_end_item(Default::default()),
        ]);
        let (bytes, _) = factory
            .stream_collector_by_name("COMMAND")
            .await
            .expect("COMMAND is a built-in runner")
            .collect_stream(stream, None)
            .await?;
        assert_eq!(
            CommandResult::decode(bytes.as_slice())?.stdout.as_deref(),
            Some("ab")
        );

        assert!(
            factory
                .stream_collector_by_name("NO_SUCH_RUNNER")
                .await
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn stream_collector_by_name_collects_mcp_results_without_connecting() -> Result<()> {
        use crate::jobworkerp::runner::{McpServerResult, mcp_server_result};
        use prost::Message;
        // The command does not exist, so any connection attempt would fail.
        let mcp_clients = McpServerFactory::new(super::super::mcp::config::McpConfig {
            server: vec![McpServerConfig {
                name: "unreachable".to_string(),
                description: None,
                transport: super::super::mcp::config::McpServerTransportConfig::Stdio {
                    command: "/nonexistent/mcp-server".to_string(),
                    args: vec![],
                    envs: Default::default(),
                },
            }],
        });
        let factory = RunnerSpecFactory::new(Arc::new(Plugins::new()), Arc::new(mcp_clients));
        let text = |t: &str| {
            data_item(
                McpServerResult {
                    content: vec![mcp_server_result::Content {
                        raw_content: Some(mcp_server_result::content::RawContent::Text(
                            mcp_server_result::TextContent {
                                text: t.to_string(),
                            },
                        )),
                    }],
                    is_error: false,
                }
                .encode_to_vec(),
            )
        };
        let stream = stream_of(vec![
            text("hello "),
            text("world"),
            proto::stream_error::normal_end_item(Default::default()),
        ]);
        let collector = factory
            .stream_collector_by_name("unreachable")
            .await
            .expect("registered MCP server");
        assert!(matches!(collector, StreamCollector::McpServer));
        let (bytes, _) = collector.collect_stream(stream, None).await?;
        let result = McpServerResult::decode(bytes.as_slice())?;
        assert_eq!(result.content.len(), 1, "{result:?}");
        Ok(())
    }
}
