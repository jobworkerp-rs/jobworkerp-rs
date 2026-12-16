use super::JobApp;
use anyhow::{Result, anyhow};
use infra::infra::job::status::rdb::JobProcessingStatusDetail;
use infra_utils::infra::rdb::RdbPool;
use proto::jobworkerp::data::{JobId, JobProcessingStatus};
use std::future::Future;
use std::time::Duration;

/// How long the asynchronous status indexing may take on a loaded CI runner.
const INDEXING_TIMEOUT: Duration = Duration::from_secs(5);

/// Searches the pending jobs of `channel` until the asynchronous status
/// indexing shows every job in `expected`, for 5 seconds at most. Returns the
/// last search result either way, for the caller's assertions.
pub async fn find_pending_once_indexed(
    app: &(dyn JobApp + 'static),
    channel: &str,
    expected: &[JobId],
) -> Result<Vec<JobProcessingStatusDetail>> {
    poll_until(
        INDEXING_TIMEOUT,
        || {
            app.find_by_condition(
                Some(JobProcessingStatus::Pending),
                None,
                Some(channel.to_string()),
                None,
                10,
                0,
                false,
            )
        },
        |results| {
            expected
                .iter()
                .all(|id| results.iter().any(|detail| detail.job_id == *id))
        },
    )
    .await
}

/// Waits until the asynchronous status indexing has written `expected` as the
/// status of `job_id`, for 5 seconds at most. Waiting for the row alone is not
/// enough: after a transition the row already holds the previous status.
pub async fn wait_for_indexed_status(
    pool: &RdbPool,
    job_id: &JobId,
    expected: JobProcessingStatus,
) -> Result<()> {
    let last: Option<i32> = poll_until(
        INDEXING_TIMEOUT,
        || {
            sqlx::query_scalar("SELECT status FROM job_processing_status WHERE job_id = ?")
                .bind(job_id.value)
                .fetch_optional(pool)
        },
        |status| *status == Some(expected as i32),
    )
    .await?;
    if last == Some(expected as i32) {
        return Ok(());
    }
    let seen = match last {
        Some(code) => JobProcessingStatus::try_from(code).map_or_else(
            |_| format!("status code {code}"),
            |s| s.as_str_name().to_string(),
        ),
        None => "no row".to_string(),
    };
    Err(anyhow!(
        "job {} was not indexed as {} within {INDEXING_TIMEOUT:?}; last seen: {seen}",
        job_id.value,
        expected.as_str_name(),
    ))
}

/// Runs `probe` until `done` accepts its value or `timeout` passes, and returns
/// the last value either way. A probe error ends the wait at once.
async fn poll_until<T, E, F, Fut>(
    timeout: Duration,
    mut probe: F,
    done: impl Fn(&T) -> bool,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: Into<anyhow::Error>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let value = probe().await.map_err(Into::into)?;
        if done(&value) || tokio::time::Instant::now() >= deadline {
            return Ok(value);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::poll_until;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[test]
    fn poll_until_returns_as_soon_as_the_probe_is_done() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let calls = AtomicU32::new(0);
            let started = tokio::time::Instant::now();
            let last = poll_until(
                Duration::from_secs(5),
                || async { anyhow::Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                |n| *n >= 3,
            )
            .await
            .unwrap();
            assert_eq!(last, 3);
            assert!(started.elapsed() < Duration::from_secs(1));
        })
    }

    #[test]
    fn poll_until_gives_the_last_value_back_at_the_deadline() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let calls = AtomicU32::new(0);
            let started = tokio::time::Instant::now();
            let last = poll_until(
                Duration::from_millis(100),
                || async { anyhow::Ok(calls.fetch_add(1, Ordering::SeqCst) + 1) },
                |_| false,
            )
            .await
            .unwrap();
            assert!(started.elapsed() >= Duration::from_millis(100));
            assert!(last > 1, "probed only {last} times");
            assert_eq!(last, calls.load(Ordering::SeqCst));
        })
    }

    #[test]
    fn poll_until_stops_at_the_first_probe_error() {
        infra_utils::infra::test::TEST_RUNTIME.block_on(async {
            let err = poll_until(
                Duration::from_secs(5),
                || async { Err::<u32, _>(anyhow::anyhow!("query failed")) },
                |_| false,
            )
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), "query failed");
        })
    }
}
