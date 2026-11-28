//! State of the exec running in the resident container of `DockerExecRunner`.
//!
//! The Docker API cannot kill an exec process, so a command that must stop
//! (cancellation, time limit, dropped stream) is stopped by killing the whole
//! resident container, which is restarted before the next job. The runner and
//! the output stream of a job share this slot.

use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use tokio::task::JoinHandle;

use super::execution::spawn_on_current_runtime;

/// Upper limit for waiting on the pending kills before the job fails.
const RECOVERY_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
struct SlotState {
    /// Identifies the exec started last, so that a late stop request from an
    /// older job cannot stop a newer exec.
    generation: u64,
    /// An exec has started and its exit has not been observed.
    active: bool,
    /// The container was killed and must be restarted before the next exec.
    needs_restart: bool,
    /// Kill tasks spawned by `abort`, all awaited before the restart: a kill
    /// landing after it would stop the restarted container.
    pending_kills: Vec<JoinHandle<()>>,
}

#[derive(Debug, Default)]
pub(super) struct ExecSlot {
    state: Mutex<SlotState>,
}

impl ExecSlot {
    /// Marks an exec as started and returns its generation.
    pub(super) fn begin(&self) -> u64 {
        let mut state = self.lock();
        state.generation += 1;
        state.active = true;
        state.generation
    }

    /// Records that the exec of `generation` exited on its own.
    pub(super) fn finish(&self, generation: u64) {
        let mut state = self.lock();
        if state.generation == generation {
            state.active = false;
        }
    }

    /// Stops the exec of `generation` (or the active exec when `None`) by
    /// spawning `kill`, if that exec is still running. Returns whether the
    /// exec was aborted; the container is restarted before the next exec.
    pub(super) fn abort<F>(&self, generation: Option<u64>, kill: F) -> bool
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut state = self.lock();
        let matches = generation.is_none_or(|generation| generation == state.generation);
        if !(matches && state.active) {
            return false;
        }
        state.active = false;
        state.needs_restart = true;
        // Without a runtime (a drop outside one), the restart before the next
        // exec still resets the container.
        state.pending_kills.extend(spawn_on_current_runtime(
            kill,
            "kill the Docker exec container",
        ));
        true
    }

    /// Prepares the container for the next exec: stops an exec that is still
    /// running (its stream may outlive the job, e.g. after an idle timeout),
    /// waits for every kill, and restarts the container if it was killed.
    /// Fails without restarting when a kill does not finish in time.
    pub(super) async fn recover<K, R, RF>(&self, kill: K, restart: R) -> Result<()>
    where
        K: Future<Output = ()> + Send + 'static,
        R: FnOnce() -> RF,
        RF: Future<Output = Result<()>>,
    {
        self.recover_within(RECOVERY_WAIT, kill, restart).await
    }

    async fn recover_within<K, R, RF>(&self, wait: Duration, kill: K, restart: R) -> Result<()>
    where
        K: Future<Output = ()> + Send + 'static,
        R: FnOnce() -> RF,
        RF: Future<Output = Result<()>>,
    {
        self.abort(None, kill);
        self.wait_for_kills(wait).await?;
        if !self.lock().needs_restart {
            return Ok(());
        }
        restart().await?;
        self.lock().needs_restart = false;
        Ok(())
    }

    /// Waits for the pending kills until `wait` passes. Kills still running
    /// are kept so that the next job waits for them instead of restarting a
    /// container they may stop.
    async fn wait_for_kills(&self, wait: Duration) -> Result<()> {
        let mut kills = std::mem::take(&mut self.lock().pending_kills);
        let all_finished = futures::future::join_all(kills.iter_mut());
        if tokio::time::timeout(wait, all_finished).await.is_err() {
            kills.retain(|kill| !kill.is_finished());
            self.lock().pending_kills.append(&mut kills);
            anyhow::bail!(
                "Docker exec container kill did not finish in {wait:?}; the next job waits for it before restarting the container"
            );
        }
        Ok(())
    }

    /// Whether the container would be restarted before the next exec.
    #[cfg(test)]
    pub(super) async fn restarts_before_next_exec(&self) -> bool {
        let restarted = std::sync::atomic::AtomicBool::new(false);
        self.recover(async {}, || async {
            restarted.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
        .await
        .unwrap();
        restarted.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SlotState> {
        // The state stays consistent even if a holder panicked.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counter() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }

    fn kill(count: &Arc<AtomicUsize>) -> impl Future<Output = ()> + Send + 'static {
        let count = count.clone();
        async move {
            count.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn restart(restarts: &Arc<AtomicUsize>) -> impl FnOnce() -> std::future::Ready<Result<()>> {
        let restarts = restarts.clone();
        move || {
            restarts.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        }
    }

    async fn recover(slot: &ExecSlot, kills: &Arc<AtomicUsize>, restarts: &Arc<AtomicUsize>) {
        slot.recover(kill(kills), restart(restarts)).await.unwrap();
    }

    #[tokio::test]
    async fn finished_execs_never_restart_the_container() {
        let (slot, kills, restarts) = (ExecSlot::default(), counter(), counter());
        for _ in 0..3 {
            recover(&slot, &kills, &restarts).await;
            let generation = slot.begin();
            slot.finish(generation);
            // The pool calls request_cancellation on every reuse.
            assert!(!slot.abort(None, kill(&kills)));
        }
        recover(&slot, &kills, &restarts).await;
        assert_eq!(kills.load(Ordering::SeqCst), 0);
        assert_eq!(restarts.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn an_aborted_exec_is_killed_once_and_restarted_before_the_next_job() {
        let (slot, kills, restarts) = (ExecSlot::default(), counter(), counter());
        let generation = slot.begin();
        assert!(slot.abort(Some(generation), kill(&kills)));
        // A second stop request (e.g. drop after cancel) does nothing.
        assert!(!slot.abort(Some(generation), kill(&kills)));
        assert!(!slot.abort(None, kill(&kills)));

        recover(&slot, &kills, &restarts).await;
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 1);

        recover(&slot, &kills, &restarts).await;
        assert_eq!(restarts.load(Ordering::SeqCst), 1, "restart happens once");
    }

    #[tokio::test]
    async fn an_unfinished_exec_is_stopped_when_the_next_job_starts() {
        let (slot, kills, restarts) = (ExecSlot::default(), counter(), counter());
        // The stream of this exec was left undropped (idle timeout).
        let stale = slot.begin();

        recover(&slot, &kills, &restarts).await;
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 1);

        let current = slot.begin();
        // The stale stream is dropped or exits later; the new exec keeps running.
        assert!(!slot.abort(Some(stale), kill(&kills)));
        slot.finish(stale);
        assert_eq!(kills.load(Ordering::SeqCst), 1);
        assert!(
            slot.abort(Some(current), kill(&kills)),
            "current exec is still active"
        );
    }

    /// A kill that runs until `release` fires, then records that it finished.
    fn slow_kill(
        release: tokio::sync::oneshot::Receiver<()>,
        finished: &Arc<AtomicUsize>,
    ) -> impl Future<Output = ()> + Send + 'static {
        let kill = kill(finished);
        async move {
            let _ = release.await;
            kill.await;
        }
    }

    #[tokio::test]
    async fn the_restart_waits_for_every_kill_spawned_before_it() {
        let (slot, finished) = (ExecSlot::default(), counter());
        let (release, released) = tokio::sync::oneshot::channel();
        let first = slot.begin();
        assert!(slot.abort(Some(first), slow_kill(released, &finished)));
        // A second exec stopped before any recovery: the first kill must not
        // be forgotten, or it could hit the restarted container later.
        let second = slot.begin();
        assert!(slot.abort(Some(second), kill(&finished)));

        let restarts = counter();
        let recovery = slot.recover(async {}, restart(&restarts));
        tokio::pin!(recovery);
        // Let the second kill finish while the first one is still blocked.
        while finished.load(Ordering::SeqCst) < 1 {
            assert!(futures::poll!(&mut recovery).is_pending());
            tokio::task::yield_now().await;
        }
        assert!(futures::poll!(&mut recovery).is_pending());
        assert_eq!(restarts.load(Ordering::SeqCst), 0);

        release.send(()).unwrap();
        recovery.await.unwrap();
        assert_eq!(finished.load(Ordering::SeqCst), 2);
        assert_eq!(restarts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_unfinished_kill_fails_the_job_instead_of_restarting() {
        let (slot, finished, restarts) = (ExecSlot::default(), counter(), counter());
        let (release, released) = tokio::sync::oneshot::channel();
        let generation = slot.begin();
        slot.abort(Some(generation), slow_kill(released, &finished));

        let error = slot
            .recover_within(Duration::ZERO, async {}, restart(&restarts))
            .await
            .expect_err("the kill has not finished");
        assert!(error.to_string().contains("kill"), "{error:#}");
        assert_eq!(restarts.load(Ordering::SeqCst), 0);

        // The next job waits for the same kill and then restarts.
        release.send(()).unwrap();
        slot.recover_within(Duration::from_secs(5), async {}, restart(&restarts))
            .await
            .unwrap();
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        assert_eq!(restarts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failed_restart_is_retried_by_the_next_job() {
        let (slot, kills) = (ExecSlot::default(), counter());
        let generation = slot.begin();
        slot.abort(Some(generation), kill(&kills));

        let failed = slot
            .recover(kill(&kills), || async {
                Err(anyhow::anyhow!("restart failed"))
            })
            .await;
        assert!(failed.is_err());

        let restarts = counter();
        recover(&slot, &kills, &restarts).await;
        assert_eq!(restarts.load(Ordering::SeqCst), 1);
    }
}
