//! Rules shared by the `run_with_client` methods of the runners that start a
//! process on a terminal: the method declaration, the initial terminal size
//! and the overall time limit of a session.

use std::time::Duration;

use anyhow::Result;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::{MethodSchema, StreamingOutputType};

/// Name of the client-streaming method, the same on every runner so that a
/// client drives any of them the same way.
pub const METHOD_RUN_WITH_CLIENT: &str = "run_with_client";

/// Declaration of a `run_with_client` method: streaming only, and it runs only
/// with client input, which is opaque bytes.
pub(crate) fn run_with_client_schema(
    args_proto: String,
    result_proto: String,
    description: &str,
) -> MethodSchema {
    MethodSchema {
        args_proto,
        result_proto,
        description: Some(description.to_string()),
        output_type: StreamingOutputType::Streaming as i32,
        require_client_stream: true,
        client_stream_data_proto: Some(String::new()),
    }
}

/// Initial terminal size of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TerminalSize {
    pub(crate) rows: u16,
    pub(crate) cols: u16,
}

fn invalid(message: impl Into<String>) -> anyhow::Error {
    JobWorkerError::InvalidParameter(message.into()).into()
}

/// Terminal size from optional rows and columns: both or neither must be
/// given, each within the range of a terminal dimension.
pub(crate) fn terminal_size(rows: Option<u32>, cols: Option<u32>) -> Result<Option<TerminalSize>> {
    match (rows, cols) {
        (None, None) => Ok(None),
        (Some(rows), Some(cols)) => {
            let dimension = |value: u32| u16::try_from(value).ok().filter(|v| *v > 0);
            match (dimension(rows), dimension(cols)) {
                (Some(rows), Some(cols)) => Ok(Some(TerminalSize { rows, cols })),
                _ => Err(invalid("tty_rows and tty_cols must be between 1 and 65535")),
            }
        }
        _ => Err(invalid("tty_rows and tty_cols must be given together")),
    }
}

/// Overall time limit of a session: the job argument, then the worker
/// default; `None` means no limit. Zero is rejected rather than read as
/// "no limit" so that a mistaken value is noticed.
pub(crate) fn stream_timeout(
    args_ms: Option<u64>,
    default_ms: Option<u64>,
) -> Result<Option<Duration>> {
    let (timeout_ms, field) = match (args_ms, default_ms) {
        (Some(ms), _) => (ms, "stream_timeout_ms"),
        (None, Some(ms)) => (ms, "default_stream_timeout_ms"),
        (None, None) => return Ok(None),
    };
    if timeout_ms == 0 {
        return Err(invalid(format!("{field} must be positive")));
    }
    Ok(Some(Duration::from_millis(timeout_ms)))
}

/// Checks a worker's default limit on create and update. Loading keeps accepting
/// zero, which `run` ignores, so that workers saved with it keep running.
pub(crate) fn check_default_stream_timeout(default_ms: Option<u64>) -> Result<()> {
    stream_timeout(None, default_ms).map(|_| ())
}

/// Asserts that `result` failed with InvalidParameter.
#[cfg(test)]
pub(crate) fn assert_invalid(result: Result<impl std::fmt::Debug>) {
    let error = result.expect_err("must be rejected");
    assert!(
        matches!(
            error.downcast_ref::<JobWorkerError>(),
            Some(JobWorkerError::InvalidParameter(_))
        ),
        "{error:#}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_with_client_requires_client_input() {
        let schema = run_with_client_schema("args".into(), "result".into(), "desc");
        assert_eq!(schema.output_type, StreamingOutputType::Streaming as i32);
        assert!(schema.require_client_stream);
        assert_eq!(schema.client_stream_data_proto.as_deref(), Some(""));
        assert_eq!(schema.description.as_deref(), Some("desc"));
    }

    #[test]
    fn terminal_size_needs_both_dimensions_in_range() {
        assert_eq!(terminal_size(None, None).unwrap(), None);
        assert_eq!(
            terminal_size(Some(40), Some(120)).unwrap(),
            Some(TerminalSize {
                rows: 40,
                cols: 120
            })
        );
        assert_eq!(
            terminal_size(Some(65535), Some(1)).unwrap(),
            Some(TerminalSize {
                rows: 65535,
                cols: 1
            })
        );
        for (rows, cols) in [
            (Some(40), None),
            (None, Some(120)),
            (Some(0), Some(120)),
            (Some(40), Some(0)),
            (Some(65536), Some(120)),
        ] {
            assert_invalid(terminal_size(rows, cols));
        }
    }

    #[test]
    fn stream_timeout_prefers_args_then_settings_and_rejects_zero() {
        assert_eq!(stream_timeout(None, None).unwrap(), None);
        assert_eq!(
            stream_timeout(None, Some(500)).unwrap(),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            stream_timeout(Some(200), Some(500)).unwrap(),
            Some(Duration::from_millis(200))
        );
        assert_invalid(stream_timeout(Some(0), None));
        assert_invalid(stream_timeout(None, Some(0)));
    }
}
