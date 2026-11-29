//! Conversion of `run_with_client` session events into the streamed
//! `CommandStreamResult` items, and their collection into one result.

use std::collections::HashMap;

use futures::stream::BoxStream;
use prost::Message;
use proto::jobworkerp::data::ResultOutputItem;

use super::RUNNER_NAME;
use super::session::SessionEvent;
use crate::jobworkerp::runner::{
    CommandStreamExit, CommandStreamOutput, CommandStreamResult, command_stream_result,
};
use crate::runner::exit_is_failure;
use crate::runner::stream_collect::{collect_exec_stream, exec_events_to_items, exec_stream_codec};

/// How a session is reported: its start and the rules to judge its exit.
pub(super) struct SessionReport {
    pub(super) subject: String,
    pub(super) started_at: u64,
    pub(super) start: std::time::Instant,
    pub(super) treat_nonzero_as_error: bool,
    pub(super) success_exit_codes: Vec<i32>,
}

/// Converts session events into streamed result items ending with an End.
pub(super) fn into_result_items(
    events: BoxStream<'static, SessionEvent>,
    report: SessionReport,
    metadata: HashMap<String, String>,
) -> BoxStream<'static, ResultOutputItem> {
    let SessionReport {
        subject,
        started_at,
        start,
        treat_nonzero_as_error,
        success_exit_codes,
    } = report;
    exec_events_to_items(
        RUNNER_NAME,
        subject,
        events,
        metadata,
        move |exit_code| exit_is_failure(treat_nonzero_as_error, &success_exit_codes, exit_code),
        |stream, data| {
            CommandStreamResult {
                result: Some(command_stream_result::Result::Output(CommandStreamOutput {
                    stream: stream.to_string(),
                    data,
                })),
            }
            .encode_to_vec()
        },
        move |exit_code, max_memory_usage_kb| {
            CommandStreamResult {
                result: Some(command_stream_result::Result::Exit(CommandStreamExit {
                    exit_code,
                    execution_time_ms: start.elapsed().as_millis() as u64,
                    started_at,
                    max_memory_usage_kb,
                    stdout: None,
                    stderr: None,
                })),
            }
            .encode_to_vec()
        },
    )
}

exec_stream_codec!(
    pub(super),
    CommandStreamResult,
    command_stream_result,
    CommandStreamExit,
    "COMMAND"
);

/// Collects a `run_with_client` stream into one `CommandStreamResult`.
pub(super) fn collect_session_stream(
    stream: BoxStream<'static, ResultOutputItem>,
) -> crate::runner::CollectStreamFuture {
    collect_exec_stream(
        RUNNER_NAME,
        stream,
        decode_stream_event,
        encode_collected_result,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::stream_collect::STDOUT;
    use anyhow::anyhow;
    use futures::StreamExt;
    use proto::jobworkerp::data::{StreamErrorCode, result_output_item::Item};

    fn report() -> SessionReport {
        SessionReport {
            subject: "COMMAND 'sh'".to_string(),
            started_at: 100,
            start: std::time::Instant::now(),
            treat_nonzero_as_error: true,
            success_exit_codes: vec![],
        }
    }

    async fn convert(events: Vec<SessionEvent>) -> Vec<ResultOutputItem> {
        into_result_items(
            futures::stream::iter(events).boxed(),
            report(),
            HashMap::new(),
        )
        .collect()
        .await
    }

    fn end_code(item: &ResultOutputItem) -> Option<i32> {
        match &item.item {
            Some(Item::End(trailer)) => trailer.error.as_ref().map(|e| e.code),
            other => panic!("expected End, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn output_and_exit_become_data_then_end() {
        let items = convert(vec![
            SessionEvent::Output {
                stream: STDOUT,
                data: b"a\r\n".to_vec(),
            },
            SessionEvent::Exited {
                exit_code: Some(0),
                extra: Some(7),
            },
        ])
        .await;
        assert_eq!(items.len(), 3);
        assert_eq!(end_code(&items[2]), None);

        let collected = collect_session_stream(futures::stream::iter(items).boxed())
            .await
            .unwrap();
        let exit = match CommandStreamResult::decode(collected.0.as_slice())
            .unwrap()
            .result
        {
            Some(command_stream_result::Result::Exit(exit)) => exit,
            other => panic!("expected exit, got {other:?}"),
        };
        assert_eq!(exit.stdout.as_deref(), Some("a\r\n"));
        assert_eq!(exit.stderr.as_deref(), Some(""));
        assert_eq!(exit.exit_code, Some(0));
        assert_eq!(exit.started_at, 100);
    }

    #[tokio::test]
    async fn failures_end_with_their_error_code() {
        for (event, code) in [
            (
                SessionEvent::Exited {
                    exit_code: Some(2),
                    extra: None,
                },
                StreamErrorCode::ExecutionFailed,
            ),
            (SessionEvent::Cancelled, StreamErrorCode::Cancelled),
            (SessionEvent::TimedOut, StreamErrorCode::Timeout),
            (
                SessionEvent::Failed(anyhow!("broken")),
                StreamErrorCode::ExecutionFailed,
            ),
        ] {
            let items = convert(vec![event]).await;
            assert_eq!(end_code(items.last().unwrap()), Some(code as i32));
        }
        let items = convert(vec![]).await;
        assert_eq!(
            end_code(&items[0]),
            Some(StreamErrorCode::ExecutionFailed as i32)
        );
    }
}
