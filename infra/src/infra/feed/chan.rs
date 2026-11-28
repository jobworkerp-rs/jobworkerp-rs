use anyhow::Result;
use async_trait::async_trait;
use dashmap::DashMap;
use jobworkerp_runner::runner::FeedData;
use proto::jobworkerp::data::JobId;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use super::FeedPublisher;

/// Maximum number of feed items buffered per-job before the runner registers
/// its sender. When exceeded, the oldest entry is dropped and a warning is
/// logged — chosen to bound memory while still tolerating a few seconds of
/// pre-registration feeds (e.g. audio chunks for streaming ASR).
const PENDING_BUFFER_MAX: usize = 1024;

/// Upper limit of the sweep interval, so a long retention still frees
/// expired entries close to their deadline.
const MAX_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Per-job state combining the registered sender and the pre-registration
/// buffer under a single map entry, so that `publish_feed` and `register`
/// observe a consistent snapshot without a TOCTOU window across two DashMaps.
#[derive(Debug)]
struct JobFeedState {
    /// The runner's sender, once registered.
    sender: Option<mpsc::Sender<FeedData>>,
    /// Feeds published before registration OR feeds that arrived while a
    /// background drain task is still flushing earlier pre-registration
    /// feeds. Either way, feeds always go through this buffer before they
    /// reach the runner, which preserves arrival order end-to-end.
    buffer: VecDeque<FeedData>,
    /// True while a drain task is actively forwarding `buffer` to `sender`.
    /// New publishes go to `buffer` (not directly to `sender`) so the drain
    /// task remains the sole writer and order is preserved.
    draining: bool,
    /// Set once the feed ended (final forwarded, removed, or its receiver
    /// gone). The entry is kept as a mark until the retention period passes,
    /// so late publishes are rejected instead of buffering input nobody reads.
    closed: bool,
    /// Last publish, registration or close; the retention period counts from here.
    touched_at: Instant,
}

impl Default for JobFeedState {
    fn default() -> Self {
        Self {
            sender: None,
            buffer: VecDeque::new(),
            draining: false,
            closed: false,
            touched_at: Instant::now(),
        }
    }
}

impl JobFeedState {
    /// Ends the feed, returning the sender so the caller decides when the
    /// runner observes end-of-input.
    fn close(&mut self) -> Option<mpsc::Sender<FeedData>> {
        self.closed = true;
        self.draining = false;
        // Release the capacity too: the closed mark is kept for the retention.
        self.buffer = VecDeque::new();
        self.touched_at = Instant::now();
        self.sender.take()
    }

    /// Unconsumed input or a closed mark older than `retention`. A registered
    /// open feed belongs to its running job and is never expired.
    fn expired(&self, now: Instant, retention: Duration) -> bool {
        (self.closed || self.sender.is_none())
            && now.saturating_duration_since(self.touched_at) >= retention
    }
}

/// In-process feed sender store for Standalone mode.
/// Workers register a channel sender when starting a feed-enabled streaming job;
/// the gRPC handler looks it up to deliver feed data directly.
///
/// Registration invariant: `run_job()` inserts one sender per job ID only when the
/// selected Runner method supports client streaming. Static/non-static mode and
/// worker concurrency do not change this per-job session boundary.
///
/// When the publisher (gRPC frontend) runs ahead of the runner's registration
/// (e.g. the previous job is still holding the static runner pool slot), feeds
/// are queued inside the per-job `JobFeedState.buffer` and drained on
/// `register()`. All feeds — both buffered and live — flow through the same
/// drain path so the runner observes them in publish order.
#[derive(Clone, Debug)]
pub struct ChanFeedSenderStore {
    states: Arc<DashMap<i64, JobFeedState>>,
    /// How long unconsumed input and closed marks are kept.
    retention: Duration,
    sweeper_started: Arc<AtomicBool>,
}

impl ChanFeedSenderStore {
    pub fn new(retention: Duration) -> Self {
        Self {
            states: Arc::new(DashMap::new()),
            retention,
            sweeper_started: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Register a feed sender for a job.
    ///
    /// If any feeds were published before registration (because the runner pool
    /// was still busy with a prior streaming job), a background drain task
    /// flushes them to the sender in publish order. While the drain runs,
    /// subsequent publishes also go to the buffer (not directly to the sender)
    /// so the drain task remains the single writer and arrival order is
    /// preserved end-to-end.
    pub fn register(&self, job_id: i64, sender: mpsc::Sender<FeedData>) {
        self.ensure_sweeper();
        // Atomically install the sender into the per-job state. Holding the
        // entry guard across set-up prevents `publish_feed` from observing a
        // partially-initialized state.
        let needs_drain = {
            let mut entry = self.states.entry(job_id).or_default();
            let state = entry.value_mut();
            if state.closed {
                // A final feed already passed through; do not resurrect.
                tracing::warn!(
                    "register called for closed feed state of job {}; ignoring",
                    job_id
                );
                false
            } else {
                state.sender = Some(sender);
                state.touched_at = Instant::now();
                let has_buffer = !state.buffer.is_empty();
                if has_buffer {
                    state.draining = true;
                }
                has_buffer
            }
        };

        if needs_drain {
            let states = self.states.clone();
            tokio::spawn(async move {
                Self::drain_loop(states, job_id).await;
            });
        }
    }

    /// Background drain: repeatedly pop one feed from the buffer (under the
    /// entry guard) and send it on the registered sender. The drain task is
    /// the sole writer to the channel, so even concurrent `publish_feed`
    /// calls — which append to the buffer — preserve arrival order.
    async fn drain_loop(states: Arc<DashMap<i64, JobFeedState>>, job_id: i64) {
        loop {
            // Atomically pop the next feed (and snapshot the sender) under
            // the entry guard, so we never read a stale sender or skip a
            // concurrent append.
            let (next, sender) = {
                let mut entry = match states.get_mut(&job_id) {
                    Some(e) => e,
                    None => return, // swept; nothing to do.
                };
                let state = entry.value_mut();
                let next = state.buffer.pop_front();
                if next.is_none() {
                    // Buffer drained: clear draining flag and exit. Any later
                    // `publish_feed` will see `draining=false` and append to
                    // the (now empty) buffer, which will be re-drained by the
                    // next call below — but to avoid leaving feeds stranded
                    // when we exit, we re-check inside the guard.
                    state.draining = false;
                    return;
                }
                (next, state.sender.clone())
            };

            let feed = next.unwrap();
            let is_final = feed.is_final;
            let Some(sender) = sender else {
                // Sender was removed (e.g. via `remove()`); drop the rest.
                tracing::debug!(
                    "drain_loop: sender removed for job {}; aborting drain",
                    job_id
                );
                if let Some(mut entry) = states.get_mut(&job_id) {
                    entry.value_mut().draining = false;
                }
                return;
            };

            if let Err(e) = sender.send(feed).await {
                tracing::warn!("Drained feed send failed for job {}: {:?}", job_id, e);
                // Receiver gone: discard the remaining feeds and reject later ones.
                if let Some(mut entry) = states.get_mut(&job_id) {
                    entry.value_mut().close();
                }
                return;
            }

            if is_final {
                // End-of-stream: any residual buffer would be a protocol violation.
                if let Some(mut entry) = states.get_mut(&job_id) {
                    entry.value_mut().close();
                }
                return;
            }
        }
    }

    /// Ends the feed of a job (completion, or the job ended before its runner
    /// registered). Returns the sender if one was registered. Discards any
    /// pending buffer and keeps the entry closed until the retention period
    /// passes, so a stray drain task or late publish does not resurrect it.
    /// A job without an entry gets none.
    pub fn remove(&self, job_id: i64) -> Option<mpsc::Sender<FeedData>> {
        self.states
            .get_mut(&job_id)
            .and_then(|mut entry| entry.value_mut().close())
    }

    /// Get a clone of the sender (for tests / inspection).
    /// Returns None if no sender is registered or the state is closed.
    pub fn get(&self, job_id: i64) -> Option<mpsc::Sender<FeedData>> {
        self.states
            .get(&job_id)
            .and_then(|r| r.value().sender.clone())
    }

    /// Drops unconsumed input and closed marks older than the retention period.
    #[cfg(test)]
    fn sweep_expired(&self) {
        sweep_expired_states(&self.states, self.retention);
    }

    /// Starts the periodic sweep on first use. The task only holds a weak
    /// reference, so it ends with the store.
    fn ensure_sweeper(&self) {
        if self.sweeper_started.load(Ordering::Acquire)
            || self.sweeper_started.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            // Retry on the next use from within a runtime.
            self.sweeper_started.store(false, Ordering::Release);
            return;
        };
        let states = Arc::downgrade(&self.states);
        let retention = self.retention;
        runtime.spawn(async move {
            let mut interval = tokio::time::interval(retention.min(MAX_SWEEP_INTERVAL));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            interval.tick().await;
            loop {
                interval.tick().await;
                let Some(states) = states.upgrade() else {
                    return;
                };
                sweep_expired_states(&states, retention);
            }
        });
    }
}

fn sweep_expired_states(states: &DashMap<i64, JobFeedState>, retention: Duration) {
    let now = Instant::now();
    states.retain(|_, state| !state.expired(now, retention));
}

impl Default for ChanFeedSenderStore {
    fn default() -> Self {
        Self::new(Duration::from_secs(
            crate::infra::DEFAULT_FEED_RETENTION_SECONDS,
        ))
    }
}

#[async_trait]
impl FeedPublisher for ChanFeedSenderStore {
    async fn publish_feed(&self, job_id: &JobId, data: Vec<u8>, is_final: bool) -> Result<()> {
        // Trace per-feed timing so an observer can tell whether a streaming
        // job's stall is upstream (client stopped sending) or downstream
        // (plugin failed to consume). Cheap (DEBUG, gated by RUST_LOG) and
        // only on the Standalone path — Scalable mode logs at the redis
        // bridge instead.
        tracing::debug!(
            "ChanFeedSenderStore::publish_feed: job={}, bytes={}, is_final={}",
            job_id.value,
            data.len(),
            is_final,
        );
        let feed = FeedData { data, is_final };
        self.ensure_sweeper();

        // Decide under the entry guard whether to append to the buffer or to
        // send directly. Doing both lookups inside one DashMap entry closes
        // the TOCTOU window where `register` could land between a `sender`
        // check and a buffer push, leaving a feed orphaned in the buffer.
        let direct_sender: Option<mpsc::Sender<FeedData>> = {
            let mut entry = self.states.entry(job_id.value).or_default();
            let state = entry.value_mut();
            if state.closed {
                return Err(anyhow::anyhow!(
                    "Feed stream for job {} is already closed",
                    job_id.value
                ));
            }
            state.touched_at = Instant::now();
            // Use the buffer when:
            //   - no sender yet (pre-registration), OR
            //   - a drain task is in flight (so the drain remains the sole
            //     writer and arrival order is preserved end-to-end).
            if state.sender.is_none() || state.draining {
                if state.buffer.len() >= PENDING_BUFFER_MAX {
                    // Drop oldest non-final element to bound memory; if a
                    // final marker is at the front, retain it (the runner
                    // must observe end-of-stream).
                    if state.buffer.front().is_some_and(|f| !f.is_final) {
                        state.buffer.pop_front();
                    }
                    tracing::warn!(
                        "Pending feed buffer for job {} reached max ({}); dropping oldest non-final entry",
                        job_id.value,
                        PENDING_BUFFER_MAX,
                    );
                }
                state.buffer.push_back(feed);
                // If a sender is registered but no drain is in flight, kick
                // one off so the appended feed is forwarded promptly. Flip
                // `draining` before releasing the entry guard so a
                // concurrent publisher cannot also start a drain task.
                if state.sender.is_some() && !state.draining {
                    state.draining = true;
                    let states = self.states.clone();
                    let jid = job_id.value;
                    drop(entry);
                    tokio::spawn(async move {
                        Self::drain_loop(states, jid).await;
                    });
                }
                return Ok(());
            }
            state.sender.clone()
        };

        let Some(sender) = direct_sender else {
            // Unreachable: handled above.
            return Ok(());
        };

        // Fast path: sender already registered and no drain in flight.
        {
            if let Err(e) = sender.send(feed).await {
                // Receiver dropped: close the feed before returning the error
                self.remove(job_id.value);
                return Err(anyhow::anyhow!(
                    "Failed to send feed data to job {}: {:?}",
                    job_id.value,
                    e
                ));
            }

            if is_final {
                self.remove(job_id.value);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl ChanFeedSenderStore {
        /// Test helper: true when a per-job state entry exists (buffered or registered).
        fn has_state(&self, job_id: i64) -> bool {
            self.states.contains_key(&job_id)
        }

        /// Test helper: current buffer length for a job (0 if no state).
        fn buffer_len(&self, job_id: i64) -> usize {
            self.states
                .get(&job_id)
                .map(|r| r.value().buffer.len())
                .unwrap_or(0)
        }
    }

    /// Polls `cond` until it holds or a deadline passes. The deadline is
    /// generous because CI runners can delay tokio scheduling by hundreds of
    /// milliseconds under load.
    async fn wait_until(cond: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cond() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cond()
    }

    #[tokio::test]
    async fn test_register_get_remove() {
        let store = ChanFeedSenderStore::default();
        let (tx, mut rx) = mpsc::channel::<FeedData>(16);

        store.register(42, tx);

        // get should return a sender
        assert!(store.get(42).is_some());
        assert!(store.get(999).is_none());

        // publish via FeedPublisher
        let job_id = JobId { value: 42 };
        store
            .publish_feed(&job_id, b"hello".to_vec(), false)
            .await
            .unwrap();

        let feed = rx.recv().await.unwrap();
        assert_eq!(feed.data, b"hello");
        assert!(!feed.is_final);

        // publish final should auto-remove
        store
            .publish_feed(&job_id, b"done".to_vec(), true)
            .await
            .unwrap();

        let feed = rx.recv().await.unwrap();
        assert_eq!(feed.data, b"done");
        assert!(feed.is_final);

        // sender should be removed after final
        assert!(store.get(42).is_none());
    }

    #[tokio::test]
    async fn test_publish_to_unregistered_job_buffers_instead_of_failing() {
        // Behavior change: publishing before runner registration now succeeds
        // and buffers the feed (drained on register). Previously this returned
        // an error, which caused EnqueueWithClientStream to time out the
        // second consecutive call against a busy static runner pool.
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 999 };
        let result = store.publish_feed(&job_id, b"data".to_vec(), false).await;
        assert!(result.is_ok());
        assert_eq!(store.buffer_len(999), 1);
    }

    #[tokio::test]
    async fn test_remove() {
        let store = ChanFeedSenderStore::default();
        let (tx, _rx) = mpsc::channel::<FeedData>(16);

        store.register(1, tx);
        assert!(store.remove(1).is_some());
        assert!(store.remove(1).is_none());
    }

    #[tokio::test]
    async fn test_publish_to_dropped_receiver_closes_the_feed() {
        let store = ChanFeedSenderStore::default();
        let (tx, rx) = mpsc::channel::<FeedData>(16);

        store.register(77, tx);
        assert!(store.get(77).is_some());

        // Drop receiver to simulate disconnected consumer
        drop(rx);

        let job_id = JobId { value: 77 };
        let result = store.publish_feed(&job_id, b"data".to_vec(), false).await;
        assert!(result.is_err());

        // The feed is closed
        assert!(store.get(77).is_none());
    }

    /// Feeds published before the runner registers must be buffered and
    /// delivered (in order) when the sender is later registered. This is the
    /// core regression fix for `EnqueueWithClientStream` invoked while the
    /// static runner pool is still occupied by the previous job.
    #[tokio::test]
    async fn test_publish_before_register_buffers_data() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 401 };

        store
            .publish_feed(&job_id, b"chunk-1".to_vec(), false)
            .await
            .unwrap();
        store
            .publish_feed(&job_id, b"chunk-2".to_vec(), false)
            .await
            .unwrap();
        store
            .publish_feed(&job_id, b"chunk-3".to_vec(), false)
            .await
            .unwrap();

        // Sender registers after the publishes — drain should hand them over.
        let (tx, mut rx) = mpsc::channel::<FeedData>(16);
        store.register(401, tx);

        let f1 = rx.recv().await.unwrap();
        let f2 = rx.recv().await.unwrap();
        let f3 = rx.recv().await.unwrap();
        assert_eq!(f1.data, b"chunk-1");
        assert_eq!(f2.data, b"chunk-2");
        assert_eq!(f3.data, b"chunk-3");
        assert!(!f1.is_final && !f2.is_final && !f3.is_final);
        assert_eq!(
            store.buffer_len(401),
            0,
            "pending buffer should be drained after register"
        );
    }

    /// A buffered `is_final` must end the stream and remove the sender, so
    /// the runner observes EOF and shuts down its receive loop cleanly.
    #[tokio::test]
    async fn test_publish_before_register_preserves_final_and_removes_sender() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 402 };

        store
            .publish_feed(&job_id, b"chunk-1".to_vec(), false)
            .await
            .unwrap();
        store
            .publish_feed(&job_id, b"final".to_vec(), true)
            .await
            .unwrap();

        let (tx, mut rx) = mpsc::channel::<FeedData>(16);
        store.register(402, tx);

        let f1 = rx.recv().await.unwrap();
        let f2 = rx.recv().await.unwrap();
        assert_eq!(f1.data, b"chunk-1");
        assert!(!f1.is_final);
        assert_eq!(f2.data, b"final");
        assert!(f2.is_final);

        assert!(
            wait_until(|| store.get(402).is_none()).await,
            "final feed should remove sender after drain"
        );
    }

    /// Publishing more than `PENDING_BUFFER_MAX` items before registration
    /// must bound memory by dropping the oldest entry rather than failing.
    #[tokio::test]
    async fn test_pending_buffer_overflow_drops_oldest() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 405 };

        for i in 0..(PENDING_BUFFER_MAX + 5) {
            store
                .publish_feed(&job_id, vec![(i & 0xff) as u8], false)
                .await
                .unwrap();
        }

        assert_eq!(
            store.buffer_len(405),
            PENDING_BUFFER_MAX,
            "buffer size must be capped at PENDING_BUFFER_MAX"
        );
    }

    /// Regression scenario for `EnqueueWithClientStream` invoked twice in
    /// succession against a busy `use_static=true, concurrency=1` worker:
    /// the second job's publisher races ahead while the first job's runner
    /// is still draining its stream and holding the pool slot. Once the
    /// runner finally registers its sender, all buffered feeds — including
    /// the final marker — must reach the runner in order.
    #[tokio::test]
    async fn test_concurrent_jobs_second_publishes_before_register() {
        let store = ChanFeedSenderStore::default();

        // Job A is already registered (simulating the first streaming job).
        let (tx_a, _rx_a) = mpsc::channel::<FeedData>(16);
        store.register(501, tx_a);

        // Frontend for Job B begins forwarding feeds before its runner is
        // free to register. With the buffer in place these must not fail.
        let job_b = JobId { value: 502 };
        let store_publisher = store.clone();
        let publish_task = tokio::spawn(async move {
            for i in 0..10u8 {
                store_publisher
                    .publish_feed(&job_b, vec![i], false)
                    .await
                    .unwrap();
            }
            store_publisher
                .publish_feed(&job_b, vec![0xff], true)
                .await
                .unwrap();
        });

        // Wait for publisher to enqueue all items into the buffer.
        publish_task.await.unwrap();
        assert!(store.has_state(502));

        // Runner for Job B finally registers (the first job's pool guard was
        // released). Buffered feeds should now be drained in order.
        let (tx_b, mut rx_b) = mpsc::channel::<FeedData>(32);
        store.register(502, tx_b);

        let mut received = Vec::new();
        // 10 non-final + 1 final
        for _ in 0..11 {
            received.push(rx_b.recv().await.expect("drain must deliver buffered feed"));
        }
        let payloads: Vec<Vec<u8>> = received.iter().map(|f| f.data.clone()).collect();
        let expected: Vec<Vec<u8>> = (0..10u8).map(|i| vec![i]).chain([vec![0xff]]).collect();
        assert_eq!(
            payloads, expected,
            "buffered feeds must reach the runner in publish order"
        );
        assert!(received.last().unwrap().is_final);
    }

    /// Order preservation under concurrent live publish during drain:
    /// while the background drain task is still flushing pre-registration
    /// feeds, additional publishes that arrive on the live path must be
    /// appended to the buffer so they trail the buffered feeds rather than
    /// racing the drain task on the channel.
    #[tokio::test]
    async fn test_drain_preserves_order_when_live_publish_races() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 700 };

        // Pre-register: queue 5 feeds in the buffer.
        for i in 0..5u8 {
            store.publish_feed(&job_id, vec![i], false).await.unwrap();
        }

        // Register a small channel so the drain task yields between sends.
        let (tx, mut rx) = mpsc::channel::<FeedData>(2);
        store.register(700, tx);

        // Immediately publish live feeds that would otherwise race the drain.
        for i in 5..10u8 {
            store.publish_feed(&job_id, vec![i], false).await.unwrap();
        }
        store.publish_feed(&job_id, vec![0xff], true).await.unwrap();

        let mut received: Vec<u8> = Vec::new();
        for _ in 0..11 {
            let f = rx.recv().await.unwrap();
            received.push(f.data[0]);
            if f.is_final {
                break;
            }
        }
        let expected: Vec<u8> = (0..10u8).chain(std::iter::once(0xff)).collect();
        assert_eq!(
            received, expected,
            "live publishes during drain must trail buffered feeds in arrival order"
        );
    }

    /// Input sent after the feed ended (final delivered or `remove`d) is
    /// rejected instead of piling up in a new entry that nobody consumes.
    #[tokio::test]
    async fn publishes_after_the_feed_ended_are_rejected_without_buffering() {
        let store = ChanFeedSenderStore::default();
        let ended_by_final = JobId { value: 801 };
        let (tx, mut rx) = mpsc::channel::<FeedData>(4);
        store.register(801, tx);
        store
            .publish_feed(&ended_by_final, b"last".to_vec(), true)
            .await
            .unwrap();
        assert!(rx.recv().await.unwrap().is_final);
        assert!(
            store
                .publish_feed(&ended_by_final, b"late".to_vec(), false)
                .await
                .is_err()
        );
        assert_eq!(store.buffer_len(801), 0);

        let removed = JobId { value: 802 };
        store
            .publish_feed(&removed, b"early".to_vec(), false)
            .await
            .unwrap();
        store.remove(802);
        assert!(
            store
                .publish_feed(&removed, b"late".to_vec(), false)
                .await
                .is_err()
        );
        assert_eq!(store.buffer_len(802), 0);
    }

    /// The worker discards the feed of every job that ends early, most of
    /// which never had one; that must not leave entries behind.
    #[tokio::test]
    async fn removing_a_job_without_a_feed_creates_no_entry() {
        let store = ChanFeedSenderStore::default();
        assert!(store.remove(803).is_none());
        assert!(!store.has_state(803));
    }

    /// Input sent after a job ended before any input arrived has no closed
    /// mark to reject it; it is accepted, never consumed, and swept after
    /// the retention.
    #[tokio::test]
    async fn input_after_ending_a_job_without_a_feed_is_swept_after_the_retention() {
        let store = ChanFeedSenderStore::new(Duration::from_millis(100));
        store.remove(804);
        store
            .publish_feed(&JobId { value: 804 }, b"late".to_vec(), false)
            .await
            .unwrap();
        assert_eq!(store.buffer_len(804), 1);

        tokio::time::sleep(Duration::from_millis(150)).await;
        store.sweep_expired();
        assert!(!store.has_state(804));
    }

    /// A runner registering for a feed that already ended (e.g. the same job
    /// run again) sees the end of input at once instead of waiting forever.
    #[tokio::test]
    async fn registering_for_an_ended_feed_ends_the_input_at_once() {
        let store = ChanFeedSenderStore::default();
        let (tx, mut rx) = mpsc::channel::<FeedData>(4);
        store.register(805, tx);
        store
            .publish_feed(&JobId { value: 805 }, b"last".to_vec(), true)
            .await
            .unwrap();
        assert!(rx.recv().await.unwrap().is_final);

        let (tx_again, mut rx_again) = mpsc::channel::<FeedData>(4);
        store.register(805, tx_again);
        let received = tokio::time::timeout(Duration::from_secs(1), rx_again.recv())
            .await
            .expect("the input must end without waiting");
        assert!(received.is_none());
    }

    /// When the runner stops receiving while buffered input is being handed
    /// over, the feed ends so later input is rejected instead of buffered.
    #[tokio::test]
    async fn a_failed_hand_over_ends_the_feed() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 806 };
        store
            .publish_feed(&job_id, b"buffered".to_vec(), false)
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel::<FeedData>(4);
        drop(rx);
        store.register(job_id.value, tx);

        assert!(wait_until(|| store.get(job_id.value).is_none()).await);
        assert!(
            store
                .publish_feed(&job_id, b"late".to_vec(), false)
                .await
                .is_err()
        );
        assert_eq!(store.buffer_len(job_id.value), 0);
    }

    #[tokio::test]
    async fn expired_unregistered_entries_and_closed_marks_are_swept() {
        let store = ChanFeedSenderStore::new(Duration::from_millis(100));
        let unregistered = JobId { value: 811 };
        store
            .publish_feed(&unregistered, b"waiting".to_vec(), false)
            .await
            .unwrap();
        store
            .publish_feed(&JobId { value: 812 }, b"x".to_vec(), false)
            .await
            .unwrap();
        store.remove(812);
        let (tx, _rx) = mpsc::channel::<FeedData>(4);
        store.register(813, tx);

        tokio::time::sleep(Duration::from_millis(150)).await;
        // Touched just now, so still within the retention period.
        let recent = JobId { value: 814 };
        store
            .publish_feed(&recent, b"new".to_vec(), false)
            .await
            .unwrap();
        store.sweep_expired();

        assert!(!store.has_state(811), "unregistered input past retention");
        assert!(!store.has_state(812), "closed mark past retention");
        assert!(
            store.has_state(813),
            "a registered feed is owned by its runner"
        );
        assert!(store.has_state(814), "input within retention");
    }

    #[tokio::test]
    async fn the_background_sweeper_removes_expired_entries() {
        let store = ChanFeedSenderStore::new(Duration::from_millis(50));
        store
            .publish_feed(&JobId { value: 821 }, b"abandoned".to_vec(), false)
            .await
            .unwrap();
        assert!(wait_until(|| !store.has_state(821)).await);
    }

    /// `remove` (used on stream completion) must discard the sender and any
    /// buffered feeds that the drain task has not yet forwarded.
    #[tokio::test]
    async fn test_remove_also_clears_pending() {
        let store = ChanFeedSenderStore::default();
        let job_id = JobId { value: 406 };

        // Buffer a feed, then register a sender whose receiver we keep alive
        // but never read from. The drain task will block on send() forever
        // (channel size 1, full after first item). Calling `remove()` must
        // drop both the buffer and the sender.
        store
            .publish_feed(&job_id, b"x".to_vec(), false)
            .await
            .unwrap();
        let (tx, _rx) = mpsc::channel::<FeedData>(1);
        store.register(406, tx);

        let _ = store.remove(406);
        assert_eq!(store.buffer_len(406), 0, "buffer must be wiped on remove");
        assert!(store.get(406).is_none());
    }
}
