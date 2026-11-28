//! Contract of the DOCKER methods: their schemas, the arguments each accepts
//! and how their streams are collected.

use std::collections::HashMap;

use anyhow::Result;
use futures::stream::BoxStream;
use proto::DEFAULT_METHOD_NAME;
use proto::jobworkerp::data::{MethodSchema, ResultOutputItem, StreamingOutputType};

use super::{METHOD_RUN_STREAM, METHOD_RUN_WITH_CLIENT, RUNNER_NAME, result};
use crate::jobworkerp::runner::DockerArgs;
use crate::runner::CollectStreamFuture;
use crate::runner::stream_collect::collect_exec_stream;
use crate::runner::terminal_session::{TerminalSize, run_with_client_schema, terminal_size};
use crate::runner::{invalid, method_name};

/// The DOCKER methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    /// Returns the whole output at once.
    Run,
    /// Streams the output as it is written.
    RunStream,
    /// Streams the output of a process on a terminal fed by client input.
    RunWithClient,
}

impl Method {
    fn parse(using: Option<&str>) -> Result<Self> {
        match method_name(using) {
            DEFAULT_METHOD_NAME => Ok(Self::Run),
            METHOD_RUN_STREAM => Ok(Self::RunStream),
            METHOD_RUN_WITH_CLIENT => Ok(Self::RunWithClient),
            other => Err(invalid(format!("unknown DOCKER method: {other}"))),
        }
    }

    pub(super) fn is_client_stream(using: Option<&str>) -> bool {
        matches!(Self::parse(using), Ok(Self::RunWithClient))
    }
}

/// Method schemas shared by both DOCKER runner types.
pub(super) fn method_schemas(mode: &str) -> HashMap<String, MethodSchema> {
    let args_proto = include_str!("../../../protobuf/jobworkerp/runner/docker_args.proto");
    let stream_result_proto =
        include_str!("../../../protobuf/jobworkerp/runner/docker_stream_result.proto");
    HashMap::from([
        (
            DEFAULT_METHOD_NAME.to_string(),
            MethodSchema {
                args_proto: args_proto.to_string(),
                result_proto: include_str!(
                    "../../../protobuf/jobworkerp/runner/docker_result.proto"
                )
                .to_string(),
                description: Some(format!("Execute command in Docker container ({mode} mode)")),
                output_type: StreamingOutputType::NonStreaming as i32,
                ..Default::default()
            },
        ),
        (
            METHOD_RUN_STREAM.to_string(),
            MethodSchema {
                args_proto: args_proto.to_string(),
                result_proto: stream_result_proto.to_string(),
                description: Some(format!(
                    "Execute command in Docker container ({mode} mode), streaming stdout/stderr as they are written"
                )),
                output_type: StreamingOutputType::Streaming as i32,
                ..Default::default()
            },
        ),
        (
            METHOD_RUN_WITH_CLIENT.to_string(),
            run_with_client_schema(
                args_proto.to_string(),
                stream_result_proto.to_string(),
                &format!(
                    "Run command on a terminal in Docker container ({mode} mode), writing client stream input to its stdin and streaming its output"
                ),
            ),
        ),
    ])
}

/// Accepts only the `run` method, e.g. rejects `run_stream` through `run()`.
pub(super) fn ensure_run_method(using: Option<&str>) -> Result<()> {
    match Method::parse(using)? {
        Method::Run => Ok(()),
        Method::RunStream => Err(invalid(
            "the DOCKER run_stream method only streams; request it with streaming",
        )),
        Method::RunWithClient => Err(invalid(
            "the DOCKER run_with_client method only streams; request it with EnqueueWithClientStream",
        )),
    }
}

/// Accepts only the streaming methods.
pub(super) fn streaming_method(using: Option<&str>) -> Result<Method> {
    match Method::parse(using)? {
        Method::Run => Err(invalid(
            "the DOCKER run method does not stream; request it without streaming",
        )),
        method => Ok(method),
    }
}

/// Rejects fields that `method` does not support, so a misconfigured job
/// fails instead of silently ignoring them, and returns the terminal size of
/// a `run_with_client` execution.
pub(super) fn validate_args(args: &DockerArgs, method: Method) -> Result<Option<TerminalSize>> {
    if method == Method::Run && args.stream_timeout_ms.is_some() {
        return Err(invalid(
            "stream_timeout_ms is only supported by the run_stream and run_with_client methods",
        ));
    }
    match (args.tty_rows, args.tty_cols) {
        (None, None) => Ok(None),
        _ if method != Method::RunWithClient => Err(invalid(
            "tty_rows and tty_cols are only supported by the run_with_client method",
        )),
        (rows, cols) => terminal_size(rows, cols),
    }
}

pub(super) fn collect_stream(
    stream: BoxStream<'static, ResultOutputItem>,
    using: Option<&str>,
) -> CollectStreamFuture {
    match Method::parse(using) {
        Ok(Method::RunStream | Method::RunWithClient) => collect_exec_stream(
            RUNNER_NAME,
            stream,
            result::decode_stream_event,
            result::encode_collected_result,
        ),
        _ => crate::runner::collect_keep_last(stream),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::terminal_session::assert_invalid;

    fn terminal(rows: Option<u32>, cols: Option<u32>) -> DockerArgs {
        DockerArgs {
            tty_rows: rows,
            tty_cols: cols,
            ..Default::default()
        }
    }

    #[test]
    fn run_rejects_stream_only_fields() {
        assert_eq!(
            validate_args(&DockerArgs::default(), Method::Run).unwrap(),
            None
        );
        let stream_timeout = DockerArgs {
            stream_timeout_ms: Some(1000),
            ..Default::default()
        };
        let error = validate_args(&stream_timeout, Method::Run).unwrap_err();
        assert!(error.to_string().contains("stream_timeout_ms"), "{error:#}");
        assert!(validate_args(&stream_timeout, Method::RunStream).is_ok());
        assert!(validate_args(&stream_timeout, Method::RunWithClient).is_ok());
    }

    #[test]
    fn only_run_with_client_takes_a_terminal_size() {
        assert_eq!(
            validate_args(&terminal(Some(40), Some(120)), Method::RunWithClient).unwrap(),
            Some(TerminalSize {
                rows: 40,
                cols: 120
            })
        );
        assert_eq!(
            validate_args(&terminal(None, None), Method::RunWithClient).unwrap(),
            None
        );
        assert_eq!(
            validate_args(&terminal(Some(65535), Some(1)), Method::RunWithClient).unwrap(),
            Some(TerminalSize {
                rows: 65535,
                cols: 1
            })
        );
        for method in [Method::Run, Method::RunStream] {
            assert_invalid(validate_args(&terminal(Some(40), Some(120)), method));
            assert_invalid(validate_args(&terminal(Some(40), None), method));
        }
    }

    #[test]
    fn a_terminal_size_needs_both_dimensions_in_range() {
        for (rows, cols) in [
            (Some(40), None),
            (None, Some(120)),
            (Some(0), Some(120)),
            (Some(40), Some(0)),
            (Some(65536), Some(120)),
        ] {
            assert_invalid(validate_args(&terminal(rows, cols), Method::RunWithClient));
        }
    }

    #[test]
    fn each_entry_point_accepts_only_its_methods() {
        assert!(ensure_run_method(None).is_ok());
        assert!(ensure_run_method(Some(DEFAULT_METHOD_NAME)).is_ok());
        assert!(ensure_run_method(Some("")).is_ok());
        assert_invalid(ensure_run_method(Some(METHOD_RUN_STREAM)));
        assert_invalid(ensure_run_method(Some(METHOD_RUN_WITH_CLIENT)));
        assert_invalid(ensure_run_method(Some("unknown")));

        assert_eq!(
            streaming_method(Some(METHOD_RUN_STREAM)).unwrap(),
            Method::RunStream
        );
        assert_eq!(
            streaming_method(Some(METHOD_RUN_WITH_CLIENT)).unwrap(),
            Method::RunWithClient
        );
        assert_invalid(streaming_method(None));
        assert_invalid(streaming_method(Some("unknown")));
    }

    #[test]
    fn only_run_with_client_is_a_client_stream() {
        assert!(Method::is_client_stream(Some(METHOD_RUN_WITH_CLIENT)));
        assert!(!Method::is_client_stream(Some(METHOD_RUN_STREAM)));
        assert!(!Method::is_client_stream(None));
        assert!(!Method::is_client_stream(Some("unknown")));
    }

    #[test]
    fn schemas_declare_the_three_methods() {
        let schemas = method_schemas("run");
        assert_eq!(schemas.len(), 3);
        let run = &schemas[DEFAULT_METHOD_NAME];
        assert_eq!(run.output_type, StreamingOutputType::NonStreaming as i32);
        assert!(run.result_proto.contains("message DockerResult"));
        assert!(!run.require_client_stream);
        for name in [METHOD_RUN_STREAM, METHOD_RUN_WITH_CLIENT] {
            let schema = &schemas[name];
            assert_eq!(schema.output_type, StreamingOutputType::Streaming as i32);
            assert!(schema.result_proto.contains("message DockerStreamResult"));
        }
        assert!(!schemas[METHOD_RUN_STREAM].require_client_stream);
        let run_with_client = &schemas[METHOD_RUN_WITH_CLIENT];
        assert!(run_with_client.require_client_stream);
        assert_eq!(
            run_with_client.client_stream_data_proto.as_deref(),
            Some("")
        );
    }
}
