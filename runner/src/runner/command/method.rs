//! Contract of the COMMAND methods: their names and schemas, and which entry
//! point accepts each.

use std::collections::HashMap;

use anyhow::Result;
use proto::DEFAULT_METHOD_NAME;
use proto::jobworkerp::data::{MethodSchema, StreamingOutputType};

use crate::runner::terminal_session::{METHOD_RUN_WITH_CLIENT, run_with_client_schema};
use crate::runner::{invalid, method_name};

/// The COMMAND methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Method {
    /// Runs the command with pipes; returns the whole result or streams lines.
    Run,
    /// Runs the command on a terminal fed by client input.
    RunWithClient,
}

impl Method {
    pub(super) fn parse(using: Option<&str>) -> Result<Self> {
        match method_name(using) {
            DEFAULT_METHOD_NAME => Ok(Self::Run),
            METHOD_RUN_WITH_CLIENT => Ok(Self::RunWithClient),
            other => Err(invalid(format!("unknown COMMAND method: {other}"))),
        }
    }

    pub(super) fn is_client_stream(using: Option<&str>) -> bool {
        matches!(Self::parse(using), Ok(Self::RunWithClient))
    }
}

pub(super) fn method_schemas() -> HashMap<String, MethodSchema> {
    HashMap::from([
        (
            DEFAULT_METHOD_NAME.to_string(),
            MethodSchema {
                args_proto: include_str!("../../../protobuf/jobworkerp/runner/command_args.proto")
                    .to_string(),
                result_proto: include_str!(
                    "../../../protobuf/jobworkerp/runner/command_result.proto"
                )
                .to_string(),
                description: Some("Execute shell command".to_string()),
                output_type: StreamingOutputType::Both as i32,
                ..Default::default()
            },
        ),
        (
            METHOD_RUN_WITH_CLIENT.to_string(),
            run_with_client_schema(
                include_str!("../../../protobuf/jobworkerp/runner/command_session_args.proto")
                    .to_string(),
                include_str!("../../../protobuf/jobworkerp/runner/command_stream_result.proto")
                    .to_string(),
                "Run command on a terminal, writing client stream input to its stdin and streaming its output",
            ),
        ),
    ])
}

/// Accepts only the `run` method through `run()`.
pub(super) fn ensure_run_method(using: Option<&str>) -> Result<()> {
    match Method::parse(using)? {
        Method::Run => Ok(()),
        Method::RunWithClient => Err(invalid(
            "the COMMAND run_with_client method only streams; request it with EnqueueWithClientStream",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::terminal_session::assert_invalid;

    #[test]
    fn unset_and_empty_using_run_the_default_method_and_unknown_names_fail() {
        assert_eq!(Method::parse(None).unwrap(), Method::Run);
        assert_eq!(Method::parse(Some("")).unwrap(), Method::Run);
        assert_eq!(Method::parse(Some("run")).unwrap(), Method::Run);
        assert_eq!(
            Method::parse(Some(METHOD_RUN_WITH_CLIENT)).unwrap(),
            Method::RunWithClient
        );
        assert_invalid(Method::parse(Some("run_stream")));
        assert_invalid(Method::parse(Some("unknown")));
    }

    #[test]
    fn run_rejects_the_client_stream_method() {
        assert!(ensure_run_method(None).is_ok());
        assert!(ensure_run_method(Some("")).is_ok());
        assert_invalid(ensure_run_method(Some(METHOD_RUN_WITH_CLIENT)));
        assert_invalid(ensure_run_method(Some("unknown")));
    }

    #[test]
    fn only_run_with_client_is_a_client_stream() {
        assert!(Method::is_client_stream(Some(METHOD_RUN_WITH_CLIENT)));
        assert!(!Method::is_client_stream(None));
        assert!(!Method::is_client_stream(Some("unknown")));
    }

    #[test]
    fn schemas_keep_run_and_add_run_with_client() {
        let schemas = method_schemas();
        assert_eq!(schemas.len(), 2);
        let run = &schemas[DEFAULT_METHOD_NAME];
        assert_eq!(run.output_type, StreamingOutputType::Both as i32);
        assert!(!run.require_client_stream);
        // The run tool schema must not change: it is offered to LLMs and MCP clients.
        assert_eq!(
            run.args_proto,
            include_str!("../../../protobuf/jobworkerp/runner/command_args.proto")
        );
        assert!(run.result_proto.contains("message CommandResult"));

        let session = &schemas[METHOD_RUN_WITH_CLIENT];
        assert_eq!(session.output_type, StreamingOutputType::Streaming as i32);
        assert!(session.require_client_stream);
        assert_eq!(session.client_stream_data_proto.as_deref(), Some(""));
        assert!(session.args_proto.contains("message CommandSessionArgs"));
        assert!(session.result_proto.contains("message CommandStreamResult"));
    }
}
