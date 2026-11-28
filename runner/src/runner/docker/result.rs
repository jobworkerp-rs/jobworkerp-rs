//! Conversion of execution events into the DOCKER method results: the whole
//! `DockerResult` of `run` and the streamed `DockerStreamResult` items of
//! `run_stream`.

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use futures::StreamExt;
use futures::stream::BoxStream;
use jobworkerp_base::error::JobWorkerError;
use prost::Message;
use proto::jobworkerp::data::{ResultOutputItem, StreamErrorCode, result_output_item::Item};

use super::RUNNER_NAME;
use super::execution::{DockerEvent, ExecutionContext};
use crate::jobworkerp::runner::{
    DockerArgs, DockerResult, DockerStreamExit, DockerStreamOutput, DockerStreamResult,
    docker_stream_result,
};
use crate::runner::exit_is_failure;
use crate::runner::stream_collect::{CollectedOutput, ExecStreamEvent, STDERR, into_utf8_lossy};

fn exit_is_error(args: &DockerArgs, exit_code: Option<i32>) -> bool {
    exit_is_failure(
        args.treat_nonzero_as_error,
        &args.success_exit_codes,
        exit_code,
    )
}

/// Aggregates the events of `run` into a `DockerResult`.
pub(super) async fn collect_run_result(
    mut events: BoxStream<'static, DockerEvent>,
    args: &DockerArgs,
    context: &ExecutionContext,
) -> Result<DockerResult> {
    let subject = context.subject;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    while let Some(event) = events.next().await {
        match event {
            DockerEvent::Output { stream, data } => {
                if stream == STDERR {
                    stderr.extend_from_slice(&data);
                } else {
                    stdout.extend_from_slice(&data);
                }
            }
            DockerEvent::Exited { exit_code } => {
                if exit_is_error(args, exit_code) {
                    return Err(JobWorkerError::RuntimeError(format!(
                        "{subject} exited with code {exit_code:?}. stderr: {}",
                        String::from_utf8_lossy(&stderr)
                    ))
                    .into());
                }
                return Ok(DockerResult {
                    exit_code,
                    stdout: Some(into_utf8_lossy(stdout)),
                    stderr: Some(into_utf8_lossy(stderr)),
                    container_id: Some(context.container_id.clone()),
                    execution_time_ms: Some(context.clock.elapsed_ms()),
                    started_at: Some(context.clock.started_at),
                });
            }
            DockerEvent::Cancelled => {
                return Err(JobWorkerError::CancelledError(format!(
                    "{subject} execution was cancelled"
                ))
                .into());
            }
            DockerEvent::TimedOut => {
                return Err(JobWorkerError::TimeoutError(format!(
                    "{subject} exceeded its execution time limit"
                ))
                .into());
            }
            DockerEvent::Failed(e) => return Err(e),
        }
    }
    Err(anyhow!("{subject} output ended without an exit"))
}

/// Converts the events of `run_stream` into streamed result items ending with an End.
pub(super) fn into_result_items(
    mut events: BoxStream<'static, DockerEvent>,
    args: DockerArgs,
    context: ExecutionContext,
    metadata: HashMap<String, String>,
) -> BoxStream<'static, ResultOutputItem> {
    async_stream::stream! {
        let subject = context.subject;
        while let Some(event) = events.next().await {
            match event {
                DockerEvent::Output { stream, data } => {
                    yield data_item(docker_stream_result::Result::Output(DockerStreamOutput {
                        stream: stream.to_string(),
                        data: data.into(),
                    }));
                }
                DockerEvent::Exited { exit_code } => {
                    yield data_item(docker_stream_result::Result::Exit(DockerStreamExit {
                        exit_code,
                        execution_time_ms: context.clock.elapsed_ms(),
                        container_id: context.container_id.clone(),
                        started_at: context.clock.started_at,
                        stdout: None,
                        stderr: None,
                    }));
                    yield if exit_is_error(&args, exit_code) {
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
                DockerEvent::Cancelled => {
                    let message = format!("{subject} execution was cancelled");
                    yield error_end(metadata, StreamErrorCode::Cancelled, &message);
                    return;
                }
                DockerEvent::TimedOut => {
                    let message = format!("{subject} exceeded its stream time limit");
                    yield error_end(metadata, StreamErrorCode::Timeout, &message);
                    return;
                }
                DockerEvent::Failed(e) => {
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

fn data_item(result: docker_stream_result::Result) -> ResultOutputItem {
    ResultOutputItem {
        item: Some(Item::Data(
            DockerStreamResult {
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

pub(super) fn decode_stream_event(bytes: &[u8]) -> Result<ExecStreamEvent<DockerStreamExit>> {
    match DockerStreamResult::decode(bytes)?.result {
        Some(docker_stream_result::Result::Output(output)) => Ok(ExecStreamEvent::Output {
            stream: output.stream,
            data: output.data,
        }),
        Some(docker_stream_result::Result::Exit(exit)) => Ok(ExecStreamEvent::Exit(exit)),
        None => Err(anyhow!("DOCKER stream item has no result")),
    }
}

pub(super) fn encode_collected_result(
    mut exit: DockerStreamExit,
    output: CollectedOutput,
) -> Vec<u8> {
    exit.stdout = Some(output.stdout);
    exit.stderr = Some(output.stderr);
    DockerStreamResult {
        result: Some(docker_stream_result::Result::Exit(exit)),
    }
    .encode_to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::docker::execution::ExecutionClock;
    use crate::runner::stream_collect::{STDOUT, collect_exec_stream};

    fn context(subject: &'static str) -> ExecutionContext {
        let mut clock = ExecutionClock::start();
        clock.started_at = 100;
        ExecutionContext {
            container_id: "c1".to_string(),
            clock,
            subject,
        }
    }

    fn events(items: Vec<DockerEvent>) -> BoxStream<'static, DockerEvent> {
        futures::stream::iter(items).boxed()
    }

    fn output(stream: &'static str, data: &str) -> DockerEvent {
        DockerEvent::Output {
            stream,
            data: data.as_bytes().to_vec().into(),
        }
    }

    fn treat_nonzero(success_exit_codes: Vec<i32>) -> DockerArgs {
        DockerArgs {
            treat_nonzero_as_error: true,
            success_exit_codes,
            ..Default::default()
        }
    }

    fn decode_item(item: &ResultOutputItem) -> docker_stream_result::Result {
        match &item.item {
            Some(Item::Data(bytes)) => DockerStreamResult::decode(bytes.as_slice())
                .unwrap()
                .result
                .unwrap(),
            other => panic!("expected data, got {other:?}"),
        }
    }

    fn end_error(item: &ResultOutputItem) -> Option<i32> {
        match &item.item {
            Some(Item::End(trailer)) => trailer.error.as_ref().map(|e| e.code),
            other => panic!("expected End, got {other:?}"),
        }
    }

    #[test]
    fn exit_is_an_error_only_when_requested_and_not_a_success_code() {
        let default = DockerArgs::default();
        assert!(!exit_is_error(&default, Some(1)));
        assert!(!exit_is_error(&default, None));
        assert!(!exit_is_error(&treat_nonzero(vec![]), Some(0)));
        assert!(exit_is_error(&treat_nonzero(vec![]), Some(2)));
        assert!(
            exit_is_error(&treat_nonzero(vec![]), None),
            "signal kill is an error"
        );
        assert!(!exit_is_error(&treat_nonzero(vec![0, 1]), Some(1)));
        assert!(exit_is_error(&treat_nonzero(vec![1]), Some(0)));
    }

    #[tokio::test]
    async fn run_result_concatenates_output_and_keeps_exit_values() -> Result<()> {
        let result = collect_run_result(
            events(vec![
                output(STDOUT, "a"),
                output(STDERR, "e"),
                output(STDOUT, "b"),
                DockerEvent::Exited { exit_code: Some(3) },
            ]),
            &DockerArgs::default(),
            &context("Docker container"),
        )
        .await?;
        assert_eq!(result.stdout.as_deref(), Some("ab"));
        assert_eq!(result.stderr.as_deref(), Some("e"));
        assert_eq!(result.exit_code, Some(3));
        assert_eq!(result.container_id.as_deref(), Some("c1"));
        assert_eq!(result.started_at, Some(100));
        Ok(())
    }

    #[tokio::test]
    async fn run_result_errors_keep_their_kind_and_message() {
        let error = collect_run_result(
            events(vec![
                output(STDERR, "boom"),
                DockerEvent::Exited { exit_code: Some(2) },
            ]),
            &treat_nonzero(vec![]),
            &context("Docker exec"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::RuntimeError(m)) if m.contains("Docker exec exited with code Some(2)") && m.contains("boom")
            ),
            "{error:#}"
        );

        let error = collect_run_result(
            events(vec![DockerEvent::Cancelled]),
            &DockerArgs::default(),
            &context("Docker container"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::CancelledError(_))
            ),
            "{error:#}"
        );

        let error = collect_run_result(
            events(vec![DockerEvent::Failed(anyhow!("remove failed"))]),
            &DockerArgs::default(),
            &context("Docker container"),
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("remove failed"));
    }

    #[tokio::test]
    async fn stream_items_carry_output_then_exit_then_end() {
        let items: Vec<_> = into_result_items(
            events(vec![
                output(STDOUT, "a"),
                output(STDERR, "e"),
                DockerEvent::Exited { exit_code: Some(0) },
            ]),
            DockerArgs::default(),
            context("Docker container"),
            HashMap::new(),
        )
        .collect()
        .await;
        assert_eq!(items.len(), 4);
        assert!(matches!(
            decode_item(&items[0]),
            docker_stream_result::Result::Output(DockerStreamOutput { ref stream, .. }) if stream == STDOUT
        ));
        let docker_stream_result::Result::Exit(exit) = decode_item(&items[2]) else {
            panic!("expected exit");
        };
        assert_eq!(exit.exit_code, Some(0));
        assert_eq!(exit.container_id, "c1");
        assert_eq!(
            exit.stdout, None,
            "live exit leaves the collected output unset"
        );
        assert_eq!(end_error(&items[3]), None);
    }

    #[tokio::test]
    async fn stream_failures_end_with_their_error_code() {
        for (event, code) in [
            (DockerEvent::Cancelled, StreamErrorCode::Cancelled),
            (DockerEvent::TimedOut, StreamErrorCode::Timeout),
            (
                DockerEvent::Failed(anyhow!("remove failed")),
                StreamErrorCode::ExecutionFailed,
            ),
        ] {
            let items: Vec<_> = into_result_items(
                events(vec![output(STDOUT, "a"), event]),
                DockerArgs::default(),
                context("Docker container"),
                HashMap::new(),
            )
            .collect()
            .await;
            assert_eq!(items.len(), 2, "{code:?}");
            assert_eq!(end_error(&items[1]), Some(code as i32));
        }

        // A non-zero exit treated as an error still reports the exit first.
        let items: Vec<_> = into_result_items(
            events(vec![DockerEvent::Exited { exit_code: Some(2) }]),
            treat_nonzero(vec![]),
            context("Docker container"),
            HashMap::new(),
        )
        .collect()
        .await;
        assert_eq!(items.len(), 2);
        assert!(matches!(
            decode_item(&items[0]),
            docker_stream_result::Result::Exit(_)
        ));
        assert_eq!(
            end_error(&items[1]),
            Some(StreamErrorCode::ExecutionFailed as i32)
        );
    }

    #[tokio::test]
    async fn collected_stream_holds_the_whole_output_and_exit_code_zero() -> Result<()> {
        let items = into_result_items(
            events(vec![
                output(STDOUT, "line1\n"),
                output(STDERR, "warn\n"),
                output(STDOUT, "line2\n"),
                DockerEvent::Exited { exit_code: Some(0) },
            ]),
            DockerArgs::default(),
            context("Docker container"),
            HashMap::new(),
        );
        let (bytes, _) = collect_exec_stream(
            RUNNER_NAME,
            items,
            decode_stream_event,
            encode_collected_result,
        )
        .await?;
        let docker_stream_result::Result::Exit(exit) =
            DockerStreamResult::decode(bytes.as_slice())?
                .result
                .unwrap()
        else {
            panic!("expected collected exit");
        };
        assert_eq!(exit.stdout.as_deref(), Some("line1\nline2\n"));
        assert_eq!(exit.stderr.as_deref(), Some("warn\n"));
        assert_eq!(exit.exit_code, Some(0));
        Ok(())
    }
}
