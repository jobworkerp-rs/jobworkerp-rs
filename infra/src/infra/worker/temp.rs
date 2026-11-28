use proto::jobworkerp::data::{JobId, QueueType, StreamingType, Worker, WorkerData, WorkerId};

/// The job a temporary worker is created for. A temporary worker runs exactly
/// one job, so what the job allows decides when the worker may be reaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TempWorkerJob {
    pub job_id: JobId,
    /// The job timeout in milliseconds (0: unlimited).
    pub timeout: u64,
    /// For a streaming job the timeout only bounds the gap between chunks,
    /// not the whole run.
    pub streaming: bool,
}

impl TempWorkerJob {
    pub fn new(job_id: JobId, timeout: u64, streaming_type: StreamingType) -> Self {
        Self {
            job_id,
            timeout,
            streaming: streaming_type != StreamingType::None,
        }
    }
}

/// A temporary worker as stored: the worker and the job it was created for.
#[derive(Clone, PartialEq, prost::Message)]
pub struct TempWorkerRecord {
    #[prost(message, optional, tag = "1")]
    pub worker: Option<Worker>,
    #[prost(message, optional, tag = "2")]
    pub job_id: Option<JobId>,
    /// Milliseconds since the epoch.
    #[prost(int64, tag = "3")]
    pub created_at: i64,
    /// The job timeout in milliseconds (0: unlimited).
    #[prost(uint64, tag = "4")]
    pub timeout: u64,
    #[prost(bool, tag = "5")]
    pub streaming: bool,
}

impl TempWorkerRecord {
    pub fn new(worker: Worker, job: TempWorkerJob, created_at: i64) -> Self {
        Self {
            worker: Some(worker),
            job_id: Some(job.job_id),
            created_at,
            timeout: job.timeout,
            streaming: job.streaming,
        }
    }

    pub fn worker_id(&self) -> Option<WorkerId> {
        self.worker.as_ref().and_then(|w| w.id)
    }

    pub fn worker_data(&self) -> Option<&WorkerData> {
        self.worker.as_ref().and_then(|w| w.data.as_ref())
    }

    /// Whether its job is queued in the RDB only (`QueueType::DbOnly`).
    pub fn is_db_only(&self) -> bool {
        self.worker_data()
            .is_some_and(|d| d.queue_type == QueueType::DbOnly as i32)
    }
}

/// A stored temporary worker with the time its job last started running
/// (milliseconds since the epoch; None until the job starts).
#[derive(Clone, Debug, PartialEq)]
pub struct TempWorkerEntry {
    pub record: TempWorkerRecord,
    pub started_at: Option<i64>,
}
