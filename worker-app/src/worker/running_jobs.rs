use once_cell::sync::Lazy;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Jobs this process is executing now, reported with the host status.
///
/// One counter per process: a worker instance is a process, and the
/// dispatchers (chan, rdb, redis) that execute jobs are separate code paths
/// with no shared state to hang a counter on.
pub static RUNNING_JOBS: Lazy<RunningJobs> = Lazy::new(RunningJobs::default);

#[derive(Debug, Default, Clone)]
pub struct RunningJobs(Arc<AtomicUsize>);

impl RunningJobs {
    /// Counts a job until the returned guard is dropped, so an early return
    /// or a panic in the job cannot leave it counted.
    pub fn enter(&self) -> RunningJobGuard {
        self.0.fetch_add(1, Ordering::Relaxed);
        RunningJobGuard(self.0.clone())
    }

    pub fn count(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

#[must_use = "the job is counted only while the guard is alive"]
pub struct RunningJobGuard(Arc<AtomicUsize>);

impl Drop for RunningJobGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_is_counted_while_its_guard_lives() {
        let jobs = RunningJobs::default();
        let first = jobs.enter();
        let second = jobs.enter();
        assert_eq!(jobs.count(), 2);
        drop(first);
        assert_eq!(jobs.count(), 1);
        drop(second);
        assert_eq!(jobs.count(), 0);
    }

    #[test]
    fn a_panicking_job_is_no_longer_counted() {
        let jobs = RunningJobs::default();
        let cloned = jobs.clone();
        let result = std::panic::catch_unwind(move || {
            let _guard = cloned.enter();
            panic!("job failed");
        });
        assert!(result.is_err());
        assert_eq!(jobs.count(), 0);
    }
}
