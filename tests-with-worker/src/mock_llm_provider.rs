//! An OpenAI-compatible chat completions endpoint that answers from a script, so LLM runner
//! workers can be exercised end to end without a real provider.
//!
//! Point a GenAI worker at [`MockLlmProvider::base_url`] with a model in a namespace that needs no
//! API key, such as `omlx::test-model`. Each request takes the next scripted reply; it is answered
//! as JSON, or as SSE when the request sets `"stream": true`. Once the script is used up, requests
//! get HTTP 500 so an unexpected extra model call fails the test.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// A model name the GenAI client sends to an OpenAI-compatible endpoint without an API key.
pub const MOCK_GENAI_MODEL: &str = "omlx::test-model";

#[derive(Clone, Debug)]
pub struct ScriptedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Clone, Debug)]
pub enum ScriptedReply {
    /// An answer, optionally with reasoning the provider returns beside it.
    Text {
        content: String,
        reasoning: Option<String>,
    },
    /// Tool calls, optionally preceded by commentary text.
    ToolCalls {
        preface: Option<String>,
        calls: Vec<ScriptedToolCall>,
    },
    /// A failed provider response.
    HttpError { status: u16, body: String },
}

impl ScriptedReply {
    pub fn text(content: &str) -> Self {
        Self::Text {
            content: content.to_owned(),
            reasoning: None,
        }
    }

    pub fn tool_call(id: &str, name: &str, arguments: Value) -> Self {
        Self::ToolCalls {
            preface: None,
            calls: vec![ScriptedToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            }],
        }
    }
}

pub struct MockLlmProvider {
    base_url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl MockLlmProvider {
    pub async fn start(replies: Vec<ScriptedReply>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}/v1/", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::from(replies)));
        let task = {
            let requests = requests.clone();
            tokio::spawn(async move {
                while let Ok((socket, _)) = listener.accept().await {
                    let requests = requests.clone();
                    let script = script.clone();
                    tokio::spawn(async move {
                        if let Err(error) = serve(socket, &requests, &script).await {
                            tracing::warn!("mock LLM provider failed a request: {error:?}");
                        }
                    });
                }
            })
        };
        Ok(Self {
            base_url,
            requests,
            task,
        })
    }

    /// The `base_url` for GenAI settings; it includes the provider path, as GenAI requires.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// The JSON bodies received so far, in order.
    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockLlmProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut socket: TcpStream,
    requests: &Mutex<Vec<Value>>,
    script: &Mutex<VecDeque<ScriptedReply>>,
) -> Result<()> {
    let request = read_json_body(&mut socket).await?;
    let stream = request.get("stream").and_then(Value::as_bool) == Some(true);
    requests.lock().unwrap().push(request);
    let reply = script.lock().unwrap().pop_front();
    let (status, content_type, body) = match reply {
        None => (
            500,
            "text/plain",
            "the mock provider script is exhausted".to_owned(),
        ),
        Some(ScriptedReply::HttpError { status, body }) => (status, "text/plain", body),
        Some(reply) if stream => (200, "text/event-stream", sse_body(&reply)),
        Some(reply) => (200, "application/json", json_body(&reply).to_string()),
    };
    let response = format!(
        "HTTP/1.1 {status} MOCK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(response.as_bytes()).await?;
    Ok(())
}

fn tool_calls_json(calls: &[ScriptedToolCall]) -> Vec<Value> {
    calls
        .iter()
        .enumerate()
        .map(|(index, call)| {
            json!({
                "index": index,
                "id": call.id,
                "type": "function",
                "function": {"name": call.name, "arguments": call.arguments.to_string()}
            })
        })
        .collect()
}

fn json_body(reply: &ScriptedReply) -> Value {
    let (message, finish_reason) = match reply {
        ScriptedReply::Text { content, reasoning } => (
            json!({"role": "assistant", "content": content, "reasoning_content": reasoning}),
            "stop",
        ),
        ScriptedReply::ToolCalls { preface, calls } => (
            json!({"role": "assistant", "content": preface, "tool_calls": tool_calls_json(calls)}),
            "tool_calls",
        ),
        ScriptedReply::HttpError { .. } => unreachable!("errors are not answered as JSON"),
    };
    json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion",
        "created": 1,
        "model": "test-model",
        "choices": [{"index": 0, "message": message, "finish_reason": finish_reason}],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    })
}

fn sse_chunk(delta: Value, finish_reason: Option<&str>) -> String {
    let chunk = json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "created": 1,
        "model": "test-model",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish_reason}]
    });
    format!("data: {chunk}\n\n")
}

/// Splits text into two deltas so a client sees more than one chunk.
fn text_deltas(text: &str) -> Vec<String> {
    let middle = text
        .char_indices()
        .map(|(index, _)| index)
        .nth(text.chars().count() / 2)
        .unwrap_or(text.len());
    [&text[..middle], &text[middle..]]
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn sse_body(reply: &ScriptedReply) -> String {
    let mut body = String::new();
    let finish_reason = match reply {
        ScriptedReply::Text { content, reasoning } => {
            if let Some(reasoning) = reasoning {
                body.push_str(&sse_chunk(
                    json!({"role": "assistant", "reasoning_content": reasoning}),
                    None,
                ));
            }
            for delta in text_deltas(content) {
                body.push_str(&sse_chunk(json!({"content": delta}), None));
            }
            "stop"
        }
        ScriptedReply::ToolCalls { preface, calls } => {
            if let Some(preface) = preface {
                body.push_str(&sse_chunk(json!({"content": preface}), None));
            }
            body.push_str(&sse_chunk(
                json!({"role": "assistant", "tool_calls": tool_calls_json(calls)}),
                None,
            ));
            "tool_calls"
        }
        ScriptedReply::HttpError { .. } => unreachable!("errors are not answered as SSE"),
    };
    body.push_str(&sse_chunk(json!({}), Some(finish_reason)));
    body.push_str("data: [DONE]\n\n");
    body
}

async fn read_json_body(socket: &mut TcpStream) -> Result<Value> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    loop {
        if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            let body_start = header_end + 4;
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
            if let Some(length) = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                && bytes.len() >= body_start + length
            {
                return Ok(serde_json::from_slice(
                    &bytes[body_start..body_start + length],
                )?);
            }
        }
        let read = socket.read(&mut chunk).await?;
        ensure!(read > 0, "the client closed the request before its body");
        bytes.extend_from_slice(&chunk[..read]);
        ensure!(bytes.len() <= 4 * 1024 * 1024, "the request is too large");
    }
}
