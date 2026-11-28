//! Conversion of `run_with_client` session events into the streamed
//! `CommandStreamResult` items, and their collection into one result.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use futures::StreamExt;
use futures::stream::BoxStream;
use prost::Message;
use proto::jobworkerp::data::{ResultOutputItem, StreamErrorCode, result_output_item::Item};

use super::RUNNER_NAME;
use super::session::SessionEvent;
use crate::jobworkerp::runner::{
    CommandStreamExit, CommandStreamOutput, CommandStreamResult, command_stream_result,
};
use crate::runner::exit_is_failure;
use crate::runner::stream_collect::{
    CollectedOutput, ExecStreamEvent, STDOUT, collect_exec_stream,
};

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
    mut events: BoxStream<'static, SessionEvent>,
    report: SessionReport,
    metadata: HashMap<String, String>,
) -> BoxStream<'static, ResultOutputItem> {
    async_stream::stream! {
        let subject = report.subject;
        while let Some(event) = events.next().await {
            match event {
                SessionEvent::Output(data) => {
                    yield data_item(command_stream_result::Result::Output(CommandStreamOutput {
                        stream: STDOUT.to_string(),
                        data,
                    }));
                }
                SessionEvent::Exited { exit_code, max_memory_usage_kb } => {
                    yield data_item(command_stream_result::Result::Exit(CommandStreamExit {
                        exit_code,
                        execution_time_ms: report.start.elapsed().as_millis() as u64,
                        started_at: report.started_at,
                        max_memory_usage_kb,
                        stdout: None,
                        stderr: None,
                    }));
                    yield if exit_is_failure(
                        report.treat_nonzero_as_error,
                        &report.success_exit_codes,
                        exit_code,
                    ) {
                        error_end(
                            metadata,
                            StreamErrorCode::ExecutionFailed,
                            &format!("{subject} exited with code {exit_code:?}"),
                        )
                    } else {
                        proto::stream_error::normal_end_item(metadata)
                    };
                    return;
                }
                SessionEvent::Cancelled => {
                    let message = format!("{subject} session was cancelled");
                    yield error_end(metadata, StreamErrorCode::Cancelled, &message);
                    return;
                }
                SessionEvent::TimedOut => {
                    let message = format!("{subject} exceeded its stream time limit");
                    yield error_end(metadata, StreamErrorCode::Timeout, &message);
                    return;
                }
                SessionEvent::Failed(e) => {
                    yield error_end(metadata, StreamErrorCode::ExecutionFailed, &format!("{e:#}"));
                    return;
                }
            }
        }
        let message = format!("{subject} output ended without an exit");
        yield error_end(metadata, StreamErrorCode::ExecutionFailed, &message);
    }
    .boxed()
}

fn data_item(result: command_stream_result::Result) -> ResultOutputItem {
    ResultOutputItem {
        item: Some(Item::Data(
            CommandStreamResult {
                result: Some(result),
            }
            .encode_to_vec(),
        )),
    }
}

fn error_end(
    metadata: HashMap<String, String>,
    code: StreamErrorCode,
    message: &str,
) -> ResultOutputItem {
    proto::stream_error::error_end_item(metadata, code, message, RUNNER_NAME)
}

fn decode_stream_event(bytes: &[u8]) -> Result<ExecStreamEvent<CommandStreamExit>> {
    match CommandStreamResult::decode(bytes)?.result {
        Some(command_stream_result::Result::Output(output)) => Ok(ExecStreamEvent::Output {
            stream: output.stream,
            data: output.data,
        }),
        Some(command_stream_result::Result::Exit(exit)) => Ok(ExecStreamEvent::Exit(exit)),
        None => Err(anyhow!("COMMAND stream item has no result")),
    }
}

fn encode_collected_result(mut exit: CommandStreamExit, output: CollectedOutput) -> Vec<u8> {
    exit.stdout = Some(output.stdout);
    exit.stderr = Some(output.stderr);
    CommandStreamResult {
        result: Some(command_stream_result::Result::Exit(exit)),
    }
    .encode_to_vec()
}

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
            SessionEvent::Output(b"a\r\n".to_vec()),
            SessionEvent::Exited {
                exit_code: Some(0),
                max_memory_usage_kb: None,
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
                    max_memory_usage_kb: None,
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
