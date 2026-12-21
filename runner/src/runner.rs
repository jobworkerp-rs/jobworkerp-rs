//! This module provides traits and implementations for different types of job runners.
//!
//! # Overview
//!
//! The runner module defines the core interfaces for job execution in the jobworkerp system:
//!
//! * [`RunnerSpec`] - Defines the basic specification and metadata for a runner
//! * [`RunnerTrait`] - Extends the spec with execution capabilities
//!
//! # Available Runners
//!
//! The module contains several runner implementations for different execution environments:
//!
//! * [`command`] - Runs shell commands
//! * [`docker`] - Executes jobs in Docker containers
//! * [`grpc`] - Runs jobs via gRPC calls (unary and server streaming)
//! * [`k8s_job`] - Manages Kubernetes jobs
//! * [`llm`] - Integrates with LLM (Large Language Model) APIs
//! * [`mcp`] - Manages jobs in a multi-cluster environment
//! * [`plugins`] - Support for plugin-based runners
//! * [`python`] - Python script execution
//! * [`request`] - HTTP request-based jobs
//! * [`workflow`] - Reusable and inline workflow runners
//!
//! # Trait Documentation
//!
//! ## RunnerSpec
//!
//! Provides basic metadata about a runner implementation including its name,
//! serialization formats, and streaming capabilities.
//!
//! ## RunnerTrait
//!
//! Defines the core execution interface for job runners, including methods
//! for initialization, job execution (both streaming and non-streaming), and
//! job cancellation.
use std::any::Any;
use std::collections::HashMap;
use std::pin::Pin;

use anyhow::Result;
use futures::stream::BoxStream;
use proto::jobworkerp::data::ResultOutputItem;
use tokio::sync::mpsc;
use tonic::async_trait;

/// Feed data sent from client to a running streaming job
#[derive(Debug, Clone)]
pub struct FeedData {
    pub data: Vec<u8>,
    pub is_final: bool,
}

/// Type alias for the boxed future returned by `collect_stream`.
/// This reduces type complexity and improves readability.
pub type CollectStreamFuture =
    Pin<Box<dyn std::future::Future<Output = Result<(Vec<u8>, HashMap<String, String>)>> + Send>>;

pub mod cancellation;
pub mod cancellation_helper;
pub(crate) mod client_feed;
pub mod command;
pub mod create_workflow;
pub mod docker;
pub(crate) mod env_policy;
pub mod factory;
pub mod function_set_selector;
pub mod grpc;
pub mod k8s_job;
pub mod llm;
pub mod llm_chat;
pub(crate) mod llm_chat_serde;
pub mod llm_embedding;
pub mod llm_token_count;
pub mod llm_unified;
pub mod mcp;
pub mod plugins;
pub(crate) mod process_session;
pub mod python;
pub mod request;
pub mod sandbox;
pub mod settings_validation;
pub mod stream_collect;
pub(crate) mod terminal_session;
pub mod timeout_config;
pub(crate) mod tls;
pub mod workflow_unified;

#[cfg(any(test, feature = "test-utils"))]
pub mod test_common;

/// Macro to convert a Rust type to a JSON schema string
#[macro_export]
macro_rules! schema_to_json_string {
    ($type:ty, $method_name:expr_2021) => {{
        let schema = schemars::schema_for!($type);
        match serde_json::to_string(&schema) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("error in {}: {:?}", $method_name, e);
                "".to_string()
            }
        }
    }};
}

/// Macro to convert a Rust type to an Option<String> JSON schema
#[macro_export]
macro_rules! schema_to_json_string_option {
    ($type:ty, $method_name:expr_2021) => {{
        let schema = schemars::schema_for!($type);
        match serde_json::to_string(&schema) {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::error!("error in {}: {:?}", $method_name, e);
                None
            }
        }
    }};
}

/// Method a job asks for. Unset and empty both mean the default method, as in
/// enqueue validation, so a client sending an empty `using` keeps working.
pub fn method_name(using: Option<&str>) -> &str {
    match using {
        None | Some("") => proto::DEFAULT_METHOD_NAME,
        Some(name) => name,
    }
}

pub fn invalid(message: impl Into<String>) -> anyhow::Error {
    jobworkerp_base::error::JobWorkerError::InvalidParameter(message.into()).into()
}

/// Waits until `deadline`, or forever when there is none, so an optional
/// time limit can sit in a `select!`.
pub(crate) async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => futures::future::pending::<()>().await,
    }
}

/// Whether a process exit must be reported as a failure, by the
/// `treat_nonzero_as_error` / `success_exit_codes` arguments shared by the
/// process runners. An exit without a code (killed by a signal) is a failure.
pub fn exit_is_failure(
    treat_nonzero_as_error: bool,
    success_exit_codes: &[i32],
    exit_code: Option<i32>,
) -> bool {
    if !treat_nonzero_as_error {
        return false;
    }
    match exit_code {
        Some(code) if success_exit_codes.is_empty() => code != 0,
        Some(code) => !success_exit_codes.contains(&code),
        None => true,
    }
}

/// Keeps only the last Data item (or a FinalCollected payload). Shared by
/// runners whose chunks cannot be merged (protobuf concatenation is invalid).
pub fn collect_keep_last(stream: BoxStream<'static, ResultOutputItem>) -> CollectStreamFuture {
    use futures::StreamExt;
    use proto::jobworkerp::data::result_output_item;

    Box::pin(async move {
        let mut last_data: Option<Vec<u8>> = None;
        let mut metadata = HashMap::new();
        let mut stream = stream;

        while let Some(item) = stream.next().await {
            match item.item {
                Some(result_output_item::Item::Data(data)) => last_data = Some(data),
                Some(result_output_item::Item::End(trailer)) => {
                    metadata = proto::stream_error::success_metadata(trailer)?;
                    break;
                }
                Some(result_output_item::Item::FinalCollected(data)) => {
                    return Ok((data, metadata));
                }
                None => {}
            }
        }
        Ok((last_data.unwrap_or_default(), metadata))
    })
}

pub trait RunnerSpec: Send + Sync + Any {
    fn name(&self) -> String;
    // only implement for stream runner (output_as_stream() == true)
    fn runner_settings_proto(&self) -> String;

    /// Returns the method protobuf schema map for all runners
    /// - Key: method name (e.g., DEFAULT_METHOD_NAME ("run") for single-method runners, tool names for MCP/Plugin)
    /// - Value: MethodSchema (input schema, output schema, description, output_type)
    /// - Single-method runners: use default method name DEFAULT_METHOD_NAME ("run")
    /// - MCP/Plugin runners: use tool-specific method names
    fn method_proto_map(
        &self,
    ) -> std::collections::HashMap<String, proto::jobworkerp::data::MethodSchema>;

    /// Returns a map of method names to their JSON Schemas.
    /// - Key: method name (e.g., DEFAULT_METHOD_NAME ("run") for single-method runners, tool names for MCP/Plugin)
    /// - Value: MethodJsonSchema (args_schema, result_schema)
    ///
    /// **Default implementation**: Automatically converts method_proto_map() to JSON Schema.
    /// Plugin developers only need to implement method_proto_map(), and JSON Schema will be auto-generated.
    ///
    /// **Explicit implementation required for**:
    /// - MCP Server: Use existing JSON Schema from tools
    /// - Runners with custom JSON Schema optimization
    fn method_json_schema_map(&self) -> HashMap<String, proto::jobworkerp::data::MethodJsonSchema> {
        // Default implementation: Convert method_proto_map() to JSON Schema
        proto::jobworkerp::data::MethodJsonSchema::from_proto_map(self.method_proto_map())
    }

    /// JSON schema methods for Workflow API validation
    ///
    /// **DEPRECATED**: Use method_json_schema_map() instead.
    ///
    /// **IMPORTANT**: These methods are for **normal runners only** (non-using runners).
    /// For using-based runners (MCP Server, Plugin with multiple methods):
    /// - Return empty string "{}" or minimal schema
    /// - Actual tool-specific schemas are provided via RunnerWithSchema.tools field
    ///
    /// Example:
    /// - Normal runner (COMMAND): returns actual schema
    /// - MCP Server: returns "{}" (schemas in tools field)
    /// - Plugin with using: returns "{}" (schemas in tools field)
    fn settings_schema(&self) -> String;

    /// Whether a timed-out job must discard this runner instead of returning it
    /// to the pool.
    ///
    /// Default `false`: a timed-out runner is recycled normally because dropping
    /// its run future actually stops the work. Override to `true` for runners that
    /// execute uninterruptible synchronous work on a blocking thread while holding
    /// an internal lock (plugin runners): there the work outlives the timeout and
    /// keeps the lock, so reusing the instance would stall the next job. Discarding
    /// it lets the pool create a fresh instance with its own lock.
    fn should_detach_on_timeout(&self) -> bool {
        false
    }

    /// Collect streaming output into a single result
    ///
    /// This method collects all items from a streaming output and combines them
    /// into a single result. The default implementation concatenates all data chunks.
    ///
    /// # Arguments
    /// * `stream` - BoxStream of ResultOutputItem from run_stream()
    /// * `using` - Optional method name for multi-method runners (LLM, WORKFLOW)
    ///
    /// # Returns
    /// Tuple of (collected_bytes, metadata_from_trailer)
    ///
    /// # Override
    /// Runners should override this method if they need custom collection logic:
    /// - COMMAND: Merge stdout/stderr/exit_code from CommandResult chunks
    /// - HTTP_REQUEST: Merge body chunks with final status/headers
    /// - MCP_SERVER: Merge McpServerResult contents (TextContent concatenation)
    /// - LLM: Merge text tokens with final tool_calls/usage (method-specific)
    /// - WORKFLOW: Keep last result for run, non-streaming for create
    ///
    /// Default implementation: keeps only the last Data item (memory efficient).
    /// Override this method for runners that need to merge/concatenate stream data.
    fn collect_stream(
        &self,
        stream: BoxStream<'static, ResultOutputItem>,
        _using: Option<&str>,
    ) -> CollectStreamFuture {
        collect_keep_last(stream)
    }
}

#[async_trait]
pub trait RunnerTrait: RunnerSpec + Send + Sync {
    async fn load(&mut self, settings: Vec<u8>) -> Result<()>;

    /// Execute job with optional sub-method specification
    ///
    /// # Arguments
    /// * `arg` - Protobuf binary arguments
    /// * `metadata` - Job metadata
    /// * `using` - Optional sub-method name for MCP/Plugin runners
    ///   - For normal runners: None or ignored if Some
    ///   - For MCP/Plugin: Required for multi-tool runners, auto-selected for single-tool
    ///
    /// # Returns
    /// Tuple of (Result<output_bytes>, updated_metadata). Successful output bytes
    /// must encode the method's `result_proto`. Errors are converted by the worker
    /// into UTF-8 diagnostic messages and are not encoded with `result_proto`.
    async fn run(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> (Result<Vec<u8>>, HashMap<String, String>);

    /// Execute job with streaming output
    ///
    /// # Arguments
    /// * `arg` - Protobuf binary arguments
    /// * `metadata` - Job metadata
    /// * `using` - Optional sub-method name (same semantics as run())
    async fn run_stream(
        &mut self,
        arg: &[u8],
        metadata: HashMap<String, String>,
        using: Option<&str>,
    ) -> Result<BoxStream<'static, ResultOutputItem>>;

    /// Whether this runner supports client streaming input for the given method
    fn supports_client_stream(&self, _using: Option<&str>) -> bool {
        false
    }

    /// Set up a client stream channel for receiving data during streaming execution.
    /// Returns a Sender that the infrastructure layer will use to deliver feed data.
    fn setup_client_stream_channel(
        &mut self,
        _using: Option<&str>,
    ) -> Option<mpsc::Sender<FeedData>> {
        None
    }

    /// Whether the worker should not end the stream when no output arrives
    /// within `JobData.timeout`. Methods that wait for client input go silent
    /// while the client thinks, so the worker's idle limit would cut them off.
    /// Separate from `supports_client_stream` because some client-streaming
    /// plugins rely on the idle limit to end a session whose input stopped.
    fn skip_stream_idle_timeout(&self, _using: Option<&str>) -> bool {
        false
    }
}

// NOTE: UsingRunner trait has been removed.
// using is now passed directly to RunnerTrait::run() and run_stream() as Option<&str>.
// Normal runners should ignore the using parameter (use _using).
// MCP/Plugin runners should use using to select the appropriate tool/method.
