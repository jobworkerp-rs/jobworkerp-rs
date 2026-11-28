//! Labels identifying the owner of the containers created by the DOCKER runner.

use std::collections::HashMap;
use std::sync::LazyLock;

/// Process-wide ID, so containers left by a crashed worker process can be told
/// apart from those of a running one.
static PROCESS_ID: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().to_string());

pub(super) const LABEL_RUNNER: &str = "jobworkerp.runner";
pub(super) const LABEL_MODE: &str = "jobworkerp.mode";
pub(super) const LABEL_PROCESS: &str = "jobworkerp.process";
pub(super) const LABEL_WORKER_ID: &str = "jobworkerp.worker_id";
pub(super) const LABEL_JOB_ID: &str = "jobworkerp.job_id";

/// Job that a run-mode container belongs to, recorded when its cancellation
/// monitoring is set up (the job metadata does not carry these IDs).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct JobContext {
    pub(super) job_id: i64,
    pub(super) worker_id: Option<i64>,
}

pub(super) fn container_labels(mode: &str, job: Option<JobContext>) -> HashMap<String, String> {
    let mut labels = HashMap::from([
        (LABEL_RUNNER.to_string(), super::RUNNER_NAME.to_string()),
        (LABEL_MODE.to_string(), mode.to_string()),
        (LABEL_PROCESS.to_string(), PROCESS_ID.clone()),
    ]);
    if let Some(job) = job {
        labels.insert(LABEL_JOB_ID.to_string(), job.job_id.to_string());
        if let Some(worker_id) = job.worker_id {
            labels.insert(LABEL_WORKER_ID.to_string(), worker_id.to_string());
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_identify_the_runner_process_and_job() {
        let labels = container_labels(
            "run",
            Some(JobContext {
                job_id: 7,
                worker_id: Some(3),
            }),
        );
        assert_eq!(labels[LABEL_RUNNER], "DOCKER");
        assert_eq!(labels[LABEL_MODE], "run");
        assert_eq!(labels[LABEL_JOB_ID], "7");
        assert_eq!(labels[LABEL_WORKER_ID], "3");
        assert_eq!(
            labels[LABEL_PROCESS],
            container_labels("exec", None)[LABEL_PROCESS]
        );
        assert!(!container_labels("exec", None).contains_key(LABEL_JOB_ID));
    }
}
