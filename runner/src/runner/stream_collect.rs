//! Collection of exec-style result streams: output chunks tagged with a stream
//! name (`stdout` / `stderr`) followed by a single exit item.
//!
//! Callers that need one result (workflow await, function calls) must receive
//! the whole output, not only the last item, so the chunks are concatenated
//! per stream and folded into the exit item by the runner-specific encoder.

use std::collections::HashMap;

use anyhow::{Result, anyhow, bail};
use futures::StreamExt;
use futures::stream::BoxStream;
use proto::jobworkerp::data::{ResultOutputItem, StreamErrorCode, result_output_item::Item};

use super::CollectStreamFuture;

pub const STDOUT: &str = "stdout";
pub const STDERR: &str = "stderr";

/// One decoded item of an exec-style stream.
#[derive(Debug)]
pub enum ExecStreamEvent<X> {
    Output { stream: String, data: Vec<u8> },
    Exit(X),
}

/// Events of a started exec-style process. `X` carries the runner-specific
/// values reported with the exit (`()` when there are none).
#[derive(Debug)]
pub enum ExecEvent<X> {
    Output {
        stream: &'static str,
        data: Vec<u8>,
    },
    /// The process exited; `exit_code` is `None` when it was killed by a signal.
    Exited {
        exit_code: Option<i32>,
        extra: X,
    },
    /// The cancellation token fired; the process is being stopped.
    Cancelled,
    /// The overall time limit passed; the process is being stopped.
    TimedOut,
    /// Reading the output or cleaning up failed.
    Failed(anyhow::Error),
}

/// Converts exec events into streamed result items ending with an End.
///
/// The End message and code of each outcome are defined here only, so that
/// every exec-style runner reports them alike. `is_failure` judges an exit
/// code; a failing exit still reports its exit item before the error End.
pub fn exec_events_to_items<X, F, O, E>(
    runner_name: &'static str,
    subject: String,
    mut events: BoxStream<'static, ExecEvent<X>>,
    metadata: HashMap<String, String>,
    is_failure: F,
    encode_output: O,
    encode_exit: E,
) -> BoxStream<'static, ResultOutputItem>
where
    X: Send + 'static,
    F: Fn(Option<i32>) -> bool + Send + 'static,
    O: Fn(&'static str, Vec<u8>) -> Vec<u8> + Send + 'static,
    E: Fn(Option<i32>, X) -> Vec<u8> + Send + 'static,
{
    let error_end = move |metadata, code, message: &str| {
        proto::stream_error::error_end_item(metadata, code, message, runner_name)
    };
    async_stream::stream! {
        while let Some(event) = events.next().await {
            match event {
                ExecEvent::Output { stream, data } => {
                    yield ResultOutputItem { item: Some(Item::Data(encode_output(stream, data))) };
                }
                ExecEvent::Exited { exit_code, extra } => {
                    yield ResultOutputItem { item: Some(Item::Data(encode_exit(exit_code, extra))) };
                    yield if is_failure(exit_code) {
                        let message = format!("{subject} exited with code {exit_code:?}");
                        error_end(metadata, StreamErrorCode::ExecutionFailed, &message)
                    } else {
                        proto::stream_error::normal_end_item(metadata)
                    };
                    return;
                }
                ExecEvent::Cancelled => {
                    let message = format!("{subject} execution was cancelled");
                    yield error_end(metadata, StreamErrorCode::Cancelled, &message);
                    return;
                }
                ExecEvent::TimedOut => {
                    let message = format!("{subject} exceeded its stream time limit");
                    yield error_end(metadata, StreamErrorCode::Timeout, &message);
                    return;
                }
                ExecEvent::Failed(e) => {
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

/// Generates `decode_stream_event` and `encode_collected_result` for the
/// prost result type of an exec-style runner (a oneof of `Output` and `Exit`,
/// the exit having optional `stdout` / `stderr`).
#[macro_export]
#[doc(hidden)]
macro_rules! exec_stream_codec {
    ($vis:vis, $result:ident, $oneof:ident, $exit:ty, $runner:literal) => {
        $vis fn decode_stream_event(
            bytes: &[u8],
        ) -> anyhow::Result<$crate::runner::stream_collect::ExecStreamEvent<$exit>> {
            use $crate::runner::stream_collect::ExecStreamEvent;
            match anyhow::Context::context(
                <$result as prost::Message>::decode(bytes),
                concat!("failed to decode a ", $runner, " stream item"),
            )?
            .result
            {
                Some($oneof::Result::Output(output)) => Ok(ExecStreamEvent::Output {
                    stream: output.stream,
                    data: output.data,
                }),
                Some($oneof::Result::Exit(exit)) => Ok(ExecStreamEvent::Exit(exit)),
                None => Err(anyhow::anyhow!(concat!($runner, " stream item has no result"))),
            }
        }

        $vis fn encode_collected_result(
            mut exit: $exit,
            output: $crate::runner::stream_collect::CollectedOutput,
        ) -> Vec<u8> {
            exit.stdout = Some(output.stdout);
            exit.stderr = Some(output.stderr);
            prost::Message::encode_to_vec(&$result {
                result: Some($oneof::Result::Exit(exit)),
            })
        }
    };
}
pub use exec_stream_codec;

/// Whole output of a stream, decoded once after concatenation so that a
/// multi-byte character split across chunks is not corrupted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CollectedOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Collects an exec-style stream into one encoded result.
///
/// - `FinalCollected` is returned as is, because the runner already aggregated it.
/// - A failed End is returned as an error; a missing End, a missing exit, an
///   unknown stream name and an undecodable chunk mean the stream is not a
///   complete result and are errors as well.
pub fn collect_exec_stream<X, D, E>(
    runner_name: &'static str,
    mut stream: BoxStream<'static, ResultOutputItem>,
    decode: D,
    encode: E,
) -> CollectStreamFuture
where
    X: Send + 'static,
    D: Fn(&[u8]) -> Result<ExecStreamEvent<X>> + Send + 'static,
    E: FnOnce(X, CollectedOutput) -> Vec<u8> + Send + 'static,
{
    Box::pin(async move {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit = None;
        let mut metadata: Option<HashMap<String, String>> = None;
        while let Some(item) = stream.next().await {
            match item.item {
                Some(Item::Data(bytes)) => match decode(&bytes)? {
                    ExecStreamEvent::Output { stream, data } => match stream.as_str() {
                        STDOUT => append(&mut stdout, data),
                        STDERR => append(&mut stderr, data),
                        other => {
                            bail!("{runner_name} stream has an unknown output stream: {other}")
                        }
                    },
                    ExecStreamEvent::Exit(x) => exit = Some(x),
                },
                // End breaks the loop, so no trailer metadata exists yet here.
                Some(Item::FinalCollected(bytes)) => return Ok((bytes, HashMap::new())),
                Some(Item::End(trailer)) => {
                    metadata = Some(proto::stream_error::success_metadata(trailer)?);
                    break;
                }
                None => {}
            }
        }
        let metadata =
            metadata.ok_or_else(|| anyhow!("{runner_name} stream ended without an End item"))?;
        let exit =
            exit.ok_or_else(|| anyhow!("{runner_name} stream ended without an exit result"))?;
        let output = CollectedOutput {
            stdout: into_utf8_lossy(stdout),
            stderr: into_utf8_lossy(stderr),
        };
        Ok((encode(exit, output), metadata))
    })
}

// Output can be large; take over the first chunk instead of copying it.
fn append(buffer: &mut Vec<u8>, data: Vec<u8>) {
    if buffer.is_empty() {
        *buffer = data;
    } else {
        buffer.extend_from_slice(&data);
    }
}

// Valid UTF-8 (the common case) is reused without copying.
pub(crate) fn into_utf8_lossy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobworkerp::runner::{SandboxExecExit, SandboxExecResult, sandbox_exec_result};
    use crate::runner::sandbox::{
        decode_stream_event as decode, encode_collected_result as encode, encode_exit_result,
        encode_output_result,
    };
    use prost::Message;
    use proto::jobworkerp::data::StreamErrorCode;
    use std::time::Duration;

    fn output(stream: &str, data: &[u8]) -> ResultOutputItem {
        ResultOutputItem {
            item: Some(Item::Data(
                encode_output_result(stream, data.to_vec()).encode_to_vec(),
            )),
        }
    }

    fn exit(code: i32) -> ResultOutputItem {
        ResultOutputItem {
            item: Some(Item::Data(
                encode_exit_result(code, Duration::from_millis(12), "vm-1").encode_to_vec(),
            )),
        }
    }

    fn end() -> ResultOutputItem {
        proto::stream_error::normal_end_item(HashMap::from([("k".to_string(), "v".to_string())]))
    }

    async fn collect(
        items: Vec<ResultOutputItem>,
    ) -> Result<(SandboxExecExit, HashMap<String, String>)> {
        let (bytes, metadata) =
            collect_exec_stream("TEST", futures::stream::iter(items).boxed(), decode, encode)
                .await?;
        match SandboxExecResult::decode(bytes.as_slice())?.result {
            Some(sandbox_exec_result::Result::Exit(x)) => Ok((x, metadata)),
            other => Err(anyhow!("unexpected collected result: {other:?}")),
        }
    }

    #[tokio::test]
    async fn concatenates_each_stream_in_order_and_keeps_exit_values() -> Result<()> {
        let (exit, metadata) = collect(vec![
            output(STDOUT, b"a1 "),
            output(STDERR, b"e1 "),
            output(STDOUT, b"a2"),
            output(STDERR, b"e2"),
            exit(3),
            end(),
        ])
        .await?;
        assert_eq!(exit.stdout.as_deref(), Some("a1 a2"));
        assert_eq!(exit.stderr.as_deref(), Some("e1 e2"));
        assert_eq!(exit.exit_code, 3);
        assert_eq!(exit.execution_time_ms, 12);
        assert_eq!(exit.sandbox_id, "vm-1");
        assert_eq!(metadata.get("k").map(String::as_str), Some("v"));
        Ok(())
    }

    #[tokio::test]
    async fn multibyte_character_split_across_chunks_is_preserved() -> Result<()> {
        let bytes = "あい".as_bytes();
        let (exit, _) = collect(vec![
            output(STDOUT, &bytes[..2]),
            output(STDOUT, &bytes[2..]),
            exit(0),
            end(),
        ])
        .await?;
        assert_eq!(exit.stdout.as_deref(), Some("あい"));
        Ok(())
    }

    #[tokio::test]
    async fn invalid_utf8_becomes_replacement_character() -> Result<()> {
        let (exit, _) = collect(vec![output(STDOUT, b"a\xffb"), exit(0), end()]).await?;
        assert_eq!(exit.stdout.as_deref(), Some("a\u{FFFD}b"));
        Ok(())
    }

    #[tokio::test]
    async fn no_output_yields_empty_strings_with_exit_values() -> Result<()> {
        let (exit, _) = collect(vec![exit(0), end()]).await?;
        assert_eq!(exit.stdout.as_deref(), Some(""));
        assert_eq!(exit.stderr.as_deref(), Some(""));
        assert_eq!(exit.sandbox_id, "vm-1");
        Ok(())
    }

    #[tokio::test]
    async fn final_collected_is_returned_as_is() -> Result<()> {
        let (bytes, _) = collect_exec_stream(
            "TEST",
            futures::stream::iter(vec![
                output(STDOUT, b"ignored"),
                ResultOutputItem {
                    item: Some(Item::FinalCollected(b"collected".to_vec())),
                },
            ])
            .boxed(),
            decode,
            encode,
        )
        .await?;
        assert_eq!(bytes, b"collected");
        Ok(())
    }

    #[tokio::test]
    async fn missing_end_is_an_error() {
        let err = collect(vec![output(STDOUT, b"x"), exit(0)])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("End"), "{err}");
    }

    #[tokio::test]
    async fn failed_end_is_an_error() {
        let failed = proto::stream_error::error_end_item(
            HashMap::new(),
            StreamErrorCode::ExecutionFailed,
            "exited with code 1",
            "TEST",
        );
        let err = collect(vec![output(STDOUT, b"x"), exit(1), failed])
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<proto::stream_error::StreamFailedError>()
                .is_some(),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn normal_end_without_exit_is_an_error() {
        let err = collect(vec![output(STDOUT, b"x"), end()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exit"), "{err}");
    }

    #[tokio::test]
    async fn unknown_stream_name_is_an_error() {
        let err = collect(vec![output("console", b"x"), exit(0), end()])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("console"), "{err}");
    }

    #[tokio::test]
    async fn undecodable_chunk_is_an_error() {
        let garbage = ResultOutputItem {
            item: Some(Item::Data(vec![0xff, 0xff, 0xff])),
        };
        assert!(collect(vec![garbage, exit(0), end()]).await.is_err());
    }

    type Event = ExecEvent<u8>;

    async fn convert(events: Vec<Event>, failing: bool) -> Vec<ResultOutputItem> {
        exec_events_to_items(
            "TEST",
            "TEST job".to_string(),
            futures::stream::iter(events).boxed(),
            HashMap::new(),
            move |_| failing,
            |stream, data| [stream.as_bytes(), b":", &data].concat(),
            |code, extra| format!("exit:{code:?}:{extra}").into_bytes(),
        )
        .collect()
        .await
    }

    fn data_of(item: &ResultOutputItem) -> String {
        match &item.item {
            Some(Item::Data(bytes)) => String::from_utf8(bytes.clone()).unwrap(),
            other => panic!("expected data, got {other:?}"),
        }
    }

    fn end_of(item: &ResultOutputItem) -> Option<(i32, String)> {
        match &item.item {
            Some(Item::End(trailer)) => trailer.error.as_ref().map(|e| (e.code, e.message.clone())),
            other => panic!("expected End, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn output_and_exit_become_data_items_then_a_normal_end() {
        let items = convert(
            vec![
                Event::Output {
                    stream: STDOUT,
                    data: b"a".to_vec(),
                },
                Event::Exited {
                    exit_code: Some(0),
                    extra: 9,
                },
            ],
            false,
        )
        .await;
        assert_eq!(items.len(), 3);
        assert_eq!(data_of(&items[0]), "stdout:a");
        assert_eq!(data_of(&items[1]), "exit:Some(0):9");
        assert_eq!(end_of(&items[2]), None);
    }

    #[tokio::test]
    async fn failing_exit_reports_the_exit_before_an_error_end() {
        let items = convert(
            vec![Event::Exited {
                exit_code: Some(2),
                extra: 1,
            }],
            true,
        )
        .await;
        assert_eq!(items.len(), 2);
        assert_eq!(data_of(&items[0]), "exit:Some(2):1");
        let (code, message) = end_of(&items[1]).unwrap();
        assert_eq!(code, StreamErrorCode::ExecutionFailed as i32);
        assert_eq!(message, "TEST job exited with code Some(2)");
    }

    #[tokio::test]
    async fn abnormal_endings_map_to_their_error_code_and_message() {
        let cases = [
            (
                vec![Event::Cancelled],
                StreamErrorCode::Cancelled,
                "TEST job execution was cancelled",
            ),
            (
                vec![Event::TimedOut],
                StreamErrorCode::Timeout,
                "TEST job exceeded its stream time limit",
            ),
            (
                vec![Event::Failed(anyhow!("broken"))],
                StreamErrorCode::ExecutionFailed,
                "broken",
            ),
            (
                vec![],
                StreamErrorCode::ExecutionFailed,
                "TEST job output ended without an exit",
            ),
        ];
        for (events, expected_code, expected_message) in cases {
            let items = convert(events, false).await;
            let (code, message) = end_of(items.last().unwrap()).unwrap();
            assert_eq!(code, expected_code as i32);
            assert_eq!(message, expected_message);
        }
    }

    #[tokio::test]
    async fn collected_codec_round_trips_output_into_the_exit() -> Result<()> {
        let (bytes, _) = collect(vec![
            output(STDOUT, b"o1"),
            output(STDERR, b"e1"),
            output(STDOUT, b"o2"),
            exit(0),
            end(),
        ])
        .await?;
        assert_eq!(bytes.stdout.as_deref(), Some("o1o2"));
        assert_eq!(bytes.stderr.as_deref(), Some("e1"));
        Ok(())
    }

    #[test]
    fn decoding_an_item_without_a_result_names_the_runner() {
        let empty = SandboxExecResult { result: None }.encode_to_vec();
        let err = decode(&empty).unwrap_err();
        assert_eq!(err.to_string(), "SANDBOX stream item has no result");
    }
}
