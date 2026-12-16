//! An MCP server over Streamable HTTP for tests. Each tool records the arguments it received,
//! which the test can read back, so it can check what an MCP_SERVER runner sent.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler};
use serde_json::Value;
use tokio::sync::Notify;

/// A call the server received: the tool name and its arguments.
pub type ReceivedCall = (String, Value);

/// What a tool does with a call.
#[derive(Clone)]
pub enum ToolBehavior {
    /// Returns the arguments it received as text.
    Echo,
    /// Returns a tool error (`isError`) with this text.
    Error(String),
    /// Waits until the test notifies, then echoes. Lets a test keep a call running.
    Gated(Arc<Notify>),
}

pub struct MockTool {
    pub name: String,
    pub input_schema: Value,
    pub behavior: ToolBehavior,
}

impl MockTool {
    pub fn new(name: &str, input_schema: Value, behavior: ToolBehavior) -> Self {
        Self {
            name: name.to_owned(),
            input_schema,
            behavior,
        }
    }
}

#[derive(Clone)]
struct MockHandler {
    tools: Arc<Vec<Tool>>,
    behaviors: Arc<HashMap<String, ToolBehavior>>,
    received: Arc<Mutex<Vec<ReceivedCall>>>,
    completed: Arc<Mutex<Vec<ReceivedCall>>>,
}

impl ServerHandler for MockHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools.as_ref().clone()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let call = (name.clone(), arguments.clone());
        self.received
            .lock()
            .expect("received calls lock")
            .push(call.clone());
        let behavior = self.behaviors.get(&name);
        if let Some(ToolBehavior::Gated(release)) = behavior {
            release.notified().await;
        }
        let result = match behavior {
            Some(ToolBehavior::Error(text)) => {
                CallToolResult::error(vec![ContentBlock::text(text.clone())])
            }
            _ => CallToolResult::success(vec![ContentBlock::text(arguments.to_string())]),
        };
        self.completed
            .lock()
            .expect("completed calls lock")
            .push(call);
        Ok(result.into())
    }
}

pub struct MockMcpServer {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<ReceivedCall>>>,
    completed: Arc<Mutex<Vec<ReceivedCall>>>,
    // Dropping the server drops this sender, which stops serving.
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl MockMcpServer {
    /// Serves one echoing tool per `(name, input schema)`.
    pub async fn start(tools: Vec<(&str, Value)>) -> Result<Self> {
        Self::start_with(
            tools
                .into_iter()
                .map(|(name, schema)| MockTool::new(name, schema, ToolBehavior::Echo))
                .collect(),
        )
        .await
    }

    pub async fn start_with(tools: Vec<MockTool>) -> Result<Self> {
        let behaviors = tools
            .iter()
            .map(|tool| (tool.name.clone(), tool.behavior.clone()))
            .collect();
        let tools = tools
            .into_iter()
            .map(|tool| {
                let schema: JsonObject = serde_json::from_value(tool.input_schema)?;
                Ok(Tool::new(
                    tool.name.clone(),
                    format!("Test tool {}", tool.name),
                    Arc::new(schema),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let received = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::new(Mutex::new(Vec::new()));
        let handler = MockHandler {
            tools: Arc::new(tools),
            behaviors: Arc::new(behaviors),
            received: received.clone(),
            completed: completed.clone(),
        };
        // Stateless, as jobworkerp's own MCP server runs: the runner opens a
        // connection per call.
        let mut config = StreamableHttpServerConfig::default();
        config.legacy_session_mode = false;
        let service: StreamableHttpService<MockHandler, LocalSessionManager> =
            StreamableHttpService::new(
                move || Ok(handler.clone()),
                LocalSessionManager::default().into(),
                config,
            );
        let router = axum::Router::new().nest_service("/mcp", service);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            });
            if let Err(error) = serve.await {
                tracing::error!("mock MCP server failed: {error:?}");
            }
        });
        Ok(Self {
            addr,
            received,
            completed,
            _shutdown: shutdown,
        })
    }

    /// The Streamable HTTP endpoint, as an MCP_SERVER runner's `url`.
    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn received(&self) -> Vec<ReceivedCall> {
        self.received.lock().expect("received calls lock").clone()
    }

    /// Calls that ran to the end, in the order they finished.
    pub fn completed(&self) -> Vec<ReceivedCall> {
        self.completed.lock().expect("completed calls lock").clone()
    }
}
