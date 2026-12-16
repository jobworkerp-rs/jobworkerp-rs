//! Child job helpers for the workflow cancellation tests. No worker runs in
//! these tests, so an enqueued child job stays Pending until it is cancelled.

// Each test binary includes this module and uses only some of the helpers.
#![allow(dead_code)]

use app::module::AppModule;
use infra::infra::job::status::JobProcessingStatusRepository;
use proto::jobworkerp::data::{JobId, JobProcessingStatus};
use std::future::Future;
use std::time::Duration;

/// Child jobs that are still Pending or Running.
pub async fn active_child_jobs(app_module: &AppModule) -> Vec<JobId> {
    app_module
        .repositories
        .rdb_module
        .as_ref()
        .unwrap()
        .memory_job_processing_status_repository
        .find_status_all()
        .await
        .unwrap()
        .into_iter()
        .filter(|(_, status)| {
            matches!(
                status,
                JobProcessingStatus::Pending | JobProcessingStatus::Running
            )
        })
        .map(|(id, _)| id)
        .collect()
}

/// Polls until no child job is active, for 2 seconds at most, and returns the
/// number still active.
pub async fn wait_until_no_active_child(app_module: &AppModule) -> usize {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let active = active_child_jobs(app_module).await.len();
        if active == 0 || tokio::time::Instant::now() >= deadline {
            return active;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Drives `workflow` (a run or the consumption of its stream) until a child
/// job is active, for 5 seconds at most, then drops it. The child shows as
/// Pending while its enqueue is still returning, so the workflow is driven a
/// little longer to get past registering the child for cancellation.
pub async fn drive_until_a_child_is_enqueued(app_module: &AppModule, workflow: impl Future) {
    let enqueued = async {
        while active_child_jobs(app_module).await.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let mut workflow = std::pin::pin!(workflow);
    let enqueued = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = workflow.as_mut() => false,
            _ = enqueued => true,
        }
    })
    .await
    .unwrap_or(false);
    // A workflow that already finished must not be polled again.
    if enqueued {
        let _ = tokio::time::timeout(Duration::from_millis(50), workflow).await;
    }
}
