//! Accumulation of a job result stream for callers that can return only one
//! result (LLM tool calls, MCP tools).

use anyhow::{Result, ensure};
use futures::StreamExt;
use jobworkerp_runner::runner::factory::RunnerSpecFactory;
use proto::jobworkerp::data::{ResultOutputItem, result_output_item::Item};

/// What a function result stream yields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultStreamMode {
    /// Every chunk is yielded as it arrives; the terminal item has no output.
    Chunks,
    /// Only the terminal item is yielded, carrying the whole stream collected
    /// into one result.
    Collected,
}

/// Items of a result stream, gathered until the stream terminates.
#[derive(Debug, Default)]
pub struct ResultStreamAccumulator {
    /// Data items followed by the End, in the order `collect_stream` expects.
    items: Vec<ResultOutputItem>,
    final_collected: Option<Vec<u8>>,
    ended: bool,
}

impl ResultStreamAccumulator {
    /// Records one item. Returns `Ok(true)` once the stream is complete and
    /// fails as soon as the stream reports a failed End.
    pub fn push(&mut self, item: ResultOutputItem) -> Result<bool> {
        match item.item {
            Some(Item::FinalCollected(data)) => {
                self.final_collected = Some(data);
                Ok(true)
            }
            Some(Item::End(ref trailer)) => {
                proto::stream_error::ensure_end_success(trailer)?;
                self.items.push(item);
                self.ended = true;
                Ok(true)
            }
            Some(Item::Data(_)) => {
                self.items.push(item);
                Ok(false)
            }
            None => Ok(false),
        }
    }

    /// Collects the stream into one result encoded with the method's
    /// `result_proto`, as the runner's `collect_stream` defines it.
    ///
    /// Returns `None` when nothing was streamed, so the caller can fall back to
    /// the job result output. A runner-aggregated `FinalCollected` is used as is.
    pub async fn collect(
        self,
        factory: &RunnerSpecFactory,
        runner_name: &str,
        using: Option<&str>,
    ) -> Result<Option<Vec<u8>>> {
        if let Some(data) = self.final_collected {
            return Ok(Some(data));
        }
        if !self.items.iter().any(is_data) {
            return Ok(None);
        }
        // Every runner terminates its stream with an End, so data without one
        // means the stream was cut off rather than completed.
        ensure!(
            self.ended,
            "{runner_name} result stream ended without an End item"
        );
        let Some(collector) = factory.stream_collector_by_name(runner_name).await else {
            tracing::warn!(
                "No runner to collect the stream of {}; using its last chunk as the result",
                runner_name
            );
            return Ok(self
                .items
                .into_iter()
                .rev()
                .find_map(|item| match item.item {
                    Some(Item::Data(data)) => Some(data),
                    _ => None,
                }));
        };
        let (bytes, _metadata) = collector
            .collect_stream(futures::stream::iter(self.items).boxed(), using)
            .await?;
        Ok(Some(bytes))
    }
}

fn is_data(item: &ResultOutputItem) -> bool {
    matches!(item.item, Some(Item::Data(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jobworkerp_runner::jobworkerp::runner::CommandResult;
    use jobworkerp_runner::runner::{mcp::proxy::McpServerFactory, plugins::Plugins};
    use prost::Message;
    use std::{collections::HashMap, sync::Arc};

    fn factory() -> RunnerSpecFactory {
        RunnerSpecFactory::new(
            Arc::new(Plugins::new()),
            Arc::new(McpServerFactory::default()),
        )
    }

    fn command_chunk(stdout: &str) -> ResultOutputItem {
        ResultOutputItem {
            item: Some(Item::Data(
                CommandResult {
                    stdout: Some(stdout.to_string()),
                    ..Default::default()
                }
                .encode_to_vec(),
            )),
        }
    }

    fn normal_end() -> ResultOutputItem {
        proto::stream_error::normal_end_item(HashMap::new())
    }

    fn accumulate(items: Vec<ResultOutputItem>) -> Result<ResultStreamAccumulator> {
        let mut accumulator = ResultStreamAccumulator::default();
        for item in items {
            accumulator.push(item)?;
        }
        Ok(accumulator)
    }

    fn stdout_of(bytes: Option<Vec<u8>>) -> Option<String> {
        CommandResult::decode(bytes.expect("a result").as_slice())
            .unwrap()
            .stdout
    }

    #[test]
    fn push_reports_completion_and_failed_end() -> Result<()> {
        let mut accumulator = ResultStreamAccumulator::default();
        assert!(!accumulator.push(command_chunk("a"))?);
        assert!(accumulator.push(normal_end())?);

        let mut accumulator = ResultStreamAccumulator::default();
        assert!(accumulator.push(ResultOutputItem {
            item: Some(Item::FinalCollected(b"x".to_vec())),
        })?);

        let error = ResultStreamAccumulator::default()
            .push(proto::stream_error::error_end_item(
                HashMap::new(),
                proto::jobworkerp::data::StreamErrorCode::ExecutionFailed,
                "failed",
                "COMMAND",
            ))
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<proto::stream_error::StreamFailedError>()
                .is_some()
        );
        Ok(())
    }

    #[tokio::test]
    async fn collect_merges_chunks_with_the_runner_collector() -> Result<()> {
        let accumulator = accumulate(vec![
            command_chunk("first "),
            command_chunk("second"),
            normal_end(),
        ])?;
        let bytes = accumulator.collect(&factory(), "COMMAND", None).await?;
        assert_eq!(stdout_of(bytes).as_deref(), Some("first second"));
        Ok(())
    }

    #[tokio::test]
    async fn collect_prefers_final_collected() -> Result<()> {
        let accumulator = accumulate(vec![
            command_chunk("ignored"),
            ResultOutputItem {
                item: Some(Item::FinalCollected(b"aggregated".to_vec())),
            },
        ])?;
        let bytes = accumulator.collect(&factory(), "COMMAND", None).await?;
        assert_eq!(bytes.as_deref(), Some(b"aggregated".as_slice()));
        Ok(())
    }

    #[tokio::test]
    async fn collect_without_data_leaves_the_job_output_to_the_caller() -> Result<()> {
        let accumulator = accumulate(vec![normal_end()])?;
        assert!(
            accumulator
                .collect(&factory(), "COMMAND", None)
                .await?
                .is_none()
        );
        Ok(())
    }

    #[tokio::test]
    async fn collect_rejects_data_without_an_end() -> Result<()> {
        let accumulator = accumulate(vec![command_chunk("partial")])?;
        let error = accumulator
            .collect(&factory(), "COMMAND", None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("End"), "{error:#}");
        Ok(())
    }

    #[tokio::test]
    async fn collect_keeps_the_last_chunk_when_no_runner_can_collect() -> Result<()> {
        let accumulator = accumulate(vec![
            command_chunk("first"),
            command_chunk("last"),
            normal_end(),
        ])?;
        let bytes = accumulator
            .collect(&factory(), "no-such-runner", None)
            .await?;
        assert_eq!(stdout_of(bytes).as_deref(), Some("last"));
        Ok(())
    }
}
