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
use proto::jobworkerp::data::{ResultOutputItem, result_output_item::Item};

use super::CollectStreamFuture;

pub const STDOUT: &str = "stdout";
pub const STDERR: &str = "stderr";

/// One decoded item of an exec-style stream.
#[derive(Debug)]
pub enum ExecStreamEvent<X> {
    Output { stream: String, data: Vec<u8> },
    Exit(X),
}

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
}
