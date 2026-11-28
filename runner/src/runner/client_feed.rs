//! Forwards client-streaming input (`EnqueueWithClientStream` feeds) to the
//! stdin of a process running on a terminal.

use std::pin::Pin;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::FeedData;

/// Feeds buffered between the gRPC front and the process; a slow process
/// pushes back on the client instead of growing memory.
const CLIENT_FEED_CAPACITY: usize = 16;

/// Opens the channel through which the worker feeds client input, keeping
/// its receiver for the execution.
pub(crate) fn open_client_feed(
    receiver: &mut Option<mpsc::Receiver<FeedData>>,
) -> mpsc::Sender<FeedData> {
    let (sender, opened) = mpsc::channel(CLIENT_FEED_CAPACITY);
    *receiver = Some(opened);
    sender
}

/// Starts forwarding client input; dropping the handle (with the output
/// stream) stops the forwarding.
pub(crate) fn spawn_client_feed<S: ClientInputSink + 'static>(
    receiver: mpsc::Receiver<FeedData>,
    sink: S,
    cancel: CancellationToken,
) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(forward_client_feed(receiver, sink, cancel)))
}

#[async_trait]
pub(crate) trait ClientInputSink: Send {
    async fn write(&mut self, bytes: &[u8]) -> Result<()>;
    async fn close(&mut self) -> Result<()>;
}

pub(crate) async fn forward_client_feed<S: ClientInputSink>(
    mut receiver: mpsc::Receiver<FeedData>,
    mut sink: S,
    cancel: CancellationToken,
) {
    loop {
        let feed = tokio::select! {
            _ = cancel.cancelled() => break,
            feed = receiver.recv() => feed,
        };
        let Some(feed) = feed else {
            if let Err(error) = sink.close().await {
                tracing::debug!(%error, "closing stdin after client feed ended failed");
            }
            break;
        };
        if let Err(error) = sink.write(&feed.data).await {
            tracing::warn!(%error, "stdin write failed; continuing to consume client feed");
        }
        if feed.is_final {
            // Closing the stream alone does not end a read on a terminal. EOT
            // flushes an unterminated canonical line, then ends the next read.
            if let Err(error) = sink.write(b"\x04\x04").await {
                tracing::debug!(%error, "sending terminal EOF failed");
            }
            if let Err(error) = sink.close().await {
                tracing::debug!(%error, "closing stdin after final client feed failed");
            }
            break;
        }
    }
}

/// Stdin of a process on a terminal. Closing only flushes: closing the
/// terminal input ends the session before the process has written all of its
/// output (Docker cuts the attached output, and a closed pty master hangs the
/// terminal up). The process sees the end of input through the EOT sent with
/// the final feed instead, and the input closes with the execution.
pub(crate) struct TerminalInput(pub(crate) Pin<Box<dyn AsyncWrite + Send>>);

#[async_trait]
impl ClientInputSink for TerminalInput {
    async fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.0
            .write_all(bytes)
            .await
            .context("failed to write terminal input")?;
        self.0
            .flush()
            .await
            .context("failed to flush terminal input")
    }

    async fn close(&mut self) -> Result<()> {
        self.0
            .flush()
            .await
            .context("failed to flush terminal input")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::Mutex;

    #[derive(Clone, Default)]
    struct RecordedInput {
        chunks: Arc<Mutex<Vec<Vec<u8>>>>,
        closed: Arc<AtomicBool>,
        writes: Arc<AtomicUsize>,
        fail_on_write: Option<usize>,
    }

    #[async_trait]
    impl ClientInputSink for RecordedInput {
        async fn write(&mut self, bytes: &[u8]) -> Result<()> {
            let write_number = self.writes.fetch_add(1, Ordering::AcqRel) + 1;
            if self.fail_on_write == Some(write_number) {
                bail!("simulated stdin error");
            }
            self.chunks.lock().await.push(bytes.to_vec());
            Ok(())
        }

        async fn close(&mut self) -> Result<()> {
            self.closed.store(true, Ordering::Release);
            Ok(())
        }
    }

    fn feed(data: &[u8], is_final: bool) -> FeedData {
        FeedData {
            data: data.to_vec(),
            is_final,
        }
    }

    #[tokio::test]
    async fn client_feed_forwards_ordered_bytes_and_closes_on_final_chunk() {
        let (sender, receiver) = mpsc::channel(4);
        let input = RecordedInput::default();
        let observed = input.clone();
        let task = tokio::spawn(forward_client_feed(
            receiver,
            input,
            CancellationToken::new(),
        ));
        sender.send(feed(&[0, 255], false)).await.unwrap();
        sender.send(feed(b"last", true)).await.unwrap();
        task.await.unwrap();

        assert_eq!(
            *observed.chunks.lock().await,
            vec![vec![0, 255], b"last".to_vec(), vec![0x04, 0x04]]
        );
        assert!(observed.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn empty_final_feed_still_sends_canonical_terminal_eof() {
        let (sender, receiver) = mpsc::channel(1);
        let input = RecordedInput::default();
        let observed = input.clone();
        let task = tokio::spawn(forward_client_feed(
            receiver,
            input,
            CancellationToken::new(),
        ));
        sender.send(feed(b"", true)).await.unwrap();
        task.await.unwrap();

        assert_eq!(
            *observed.chunks.lock().await,
            vec![Vec::new(), vec![0x04, 0x04]]
        );
        assert!(observed.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn failed_terminal_eof_write_still_closes_stdin() {
        let (sender, receiver) = mpsc::channel(1);
        let input = RecordedInput {
            fail_on_write: Some(2),
            ..Default::default()
        };
        let observed = input.clone();
        let task = tokio::spawn(forward_client_feed(
            receiver,
            input,
            CancellationToken::new(),
        ));
        sender.send(feed(b"payload", true)).await.unwrap();
        task.await.unwrap();

        assert_eq!(*observed.chunks.lock().await, vec![b"payload".to_vec()]);
        assert!(observed.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn client_feed_write_failure_does_not_stop_later_feed() {
        let (sender, receiver) = mpsc::channel(4);
        let input = RecordedInput {
            fail_on_write: Some(1),
            ..Default::default()
        };
        let observed = input.clone();
        let task = tokio::spawn(forward_client_feed(
            receiver,
            input,
            CancellationToken::new(),
        ));
        sender.send(feed(b"unwritable", false)).await.unwrap();
        sender.send(feed(b"still delivered", true)).await.unwrap();
        task.await.unwrap();

        assert_eq!(
            *observed.chunks.lock().await,
            vec![b"still delivered".to_vec(), vec![0x04, 0x04]]
        );
        assert!(observed.closed.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn client_feed_cancellation_stops_forwarding_without_waiting_for_final_feed() {
        let (sender, receiver) = mpsc::channel(4);
        let input = RecordedInput::default();
        let observed = input.clone();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(forward_client_feed(receiver, input, cancel.clone()));
        sender.send(feed(b"partial", false)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while observed.chunks.lock().await.len() != 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        task.await.unwrap();

        assert_eq!(*observed.chunks.lock().await, vec![b"partial".to_vec()]);
        assert!(!observed.closed.load(Ordering::Acquire));
    }

    /// Writer that records what it receives and whether it was shut down.
    #[derive(Clone, Default)]
    struct RecordingStdin {
        written: Arc<std::sync::Mutex<Vec<u8>>>,
        shut_down: Arc<std::sync::atomic::AtomicBool>,
    }

    impl tokio::io::AsyncWrite for RecordingStdin {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            self.written.lock().unwrap().extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            self.shut_down
                .store(true, std::sync::atomic::Ordering::Release);
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn terminal_input_writes_through_and_never_shuts_stdin_down() {
        let stdin = RecordingStdin::default();
        let mut input = TerminalInput(Box::pin(stdin.clone()));
        input.write(b"ls\n").await.unwrap();
        input.close().await.unwrap();

        assert_eq!(*stdin.written.lock().unwrap(), b"ls\n");
        assert!(
            !stdin.shut_down.load(std::sync::atomic::Ordering::Acquire),
            "shutting stdin down makes Docker end the output early"
        );
    }
}
