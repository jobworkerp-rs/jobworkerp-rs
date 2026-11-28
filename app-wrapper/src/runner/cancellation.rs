//! Job cancellation monitoring module for workers
//!
//! This module provides cancellation monitoring capabilities integrated with AppModule.
//! It solves the lock contention problem by leveraging infra layer repository integration.

use anyhow::Result;
use infra::infra::job::queue::JobQueueCancellationRepository;
use jobworkerp_base::error::JobWorkerError;
use proto::jobworkerp::data::JobId;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Mixin trait for accessing RunnerCancellationManager
pub trait UseRunnerCancellationManager {
    fn runner_cancellation_manager(&self) -> &RunnerCancellationManager;
    fn runner_cancellation_manager_mut(&mut self) -> &mut RunnerCancellationManager;
}

// Import for CancellationHelper integration
use jobworkerp_runner::runner::cancellation::RunnerCancellationManager as RunnerCancellationManagerTrait;

/// Cancellation monitoring setup result
#[derive(Debug)]
pub enum CancellationSetupResult {
    /// Setup completed successfully (monitoring started)
    MonitoringStarted,
    /// Already cancelled (requires immediate cancellation processing)
    AlreadyCancelled,
}

/// Cleanup result details
#[derive(Debug)]
pub enum CleanupResult {
    Success,
    TaskError(tokio::task::JoinError),
    Timeout, // Auto-resolved by infrastructure layer timeout
}

/// Cancellation monitoring manager using pubsub (AppModule integration version)
/// Achieves complete infra layer integration through AppModule dependency injection at worker-app layer
#[derive(Debug)]
pub struct RunnerCancellationManager {
    cancellation_repository: Option<Arc<dyn JobQueueCancellationRepository>>,
    job_id: Option<JobId>,
    pubsub_task_handle: Option<tokio::task::JoinHandle<()>>,
    cleanup_sender: Option<oneshot::Sender<()>>,

    // Integrate CancellationHelper functionality
    cancellation_token: Option<CancellationToken>,
}

impl Default for RunnerCancellationManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RunnerCancellationManager {
    /// Create empty manager (repository to be set later)
    pub fn new() -> Self {
        Self {
            cancellation_repository: None,
            job_id: None,
            pubsub_task_handle: None,
            cleanup_sender: None,
            cancellation_token: None,
        }
    }

    /// Inject repository from AppModule
    pub fn new_with_repository(
        cancellation_repository: Arc<dyn JobQueueCancellationRepository>,
    ) -> Self {
        Self {
            cancellation_repository: Some(cancellation_repository),
            job_id: None,
            pubsub_task_handle: None,
            cleanup_sender: None,
            cancellation_token: None,
        }
    }

    /// Set repository
    pub fn set_repository(&mut self, repository: Arc<dyn JobQueueCancellationRepository>) {
        self.cancellation_repository = Some(repository);
    }

    /// Internal token management - integrates CancellationHelper functionality
    async fn setup_token(&mut self) -> Result<CancellationToken> {
        let token = if let Some(existing_token) = &self.cancellation_token {
            if existing_token.is_cancelled() {
                self.cancellation_token = None;
                return Err(JobWorkerError::CancelledError(
                    "Token was cancelled before start".to_string(),
                )
                .into());
            }
            existing_token.clone()
        } else {
            let new_token = CancellationToken::new();
            self.cancellation_token = Some(new_token.clone());
            new_token
        };
        Ok(token)
    }

    /// Token setting method for testing (forced cancellation)
    #[cfg(any(test, feature = "test-utils"))]
    pub fn set_cancellation_token(&mut self, token: CancellationToken) {
        self.cancellation_token = Some(token);
    }

    /// Start cancellation monitoring for specified job (complete pubsub integration version)
    pub async fn setup_monitoring(
        &mut self,
        job_id: &JobId,
        job_timeout_ms: u64,
    ) -> Result<CancellationSetupResult> {
        if self.cancellation_repository.is_none() {
            tracing::warn!("RunnerCancellationManager has no repository set, skipping monitoring");
            return Ok(CancellationSetupResult::MonitoringStarted); // Changed from AlreadyCancelled
        }

        self.job_id = Some(*job_id);

        let execution_token = match self.setup_token().await {
            Ok(token) => token,
            Err(_) => {
                tracing::info!(
                    "Token is already cancelled for job {}, skipping monitoring",
                    job_id.value
                );
                return Ok(CancellationSetupResult::AlreadyCancelled);
            }
        };

        let (cleanup_sender, cleanup_receiver) = oneshot::channel();
        self.cleanup_sender = Some(cleanup_sender);

        // Complete pubsub integration implementation
        let handle = self
            .start_pubsub_listener(job_id, job_timeout_ms, execution_token, cleanup_receiver)
            .await;
        self.pubsub_task_handle = Some(handle);

        tracing::debug!("Started cancellation monitoring for job {}", job_id.value);
        Ok(CancellationSetupResult::MonitoringStarted)
    }

    /// Cleanup cancellation monitoring
    pub async fn cleanup_monitoring(&mut self) -> Result<()> {
        // Send cleanup signal to stop subscribe loop
        if let Some(sender) = self.cleanup_sender.take()
            && sender.send(()).is_err()
        {
            tracing::warn!("Failed to send cleanup signal - receiver may have been dropped");
        }

        // Wait for task completion
        if let Some(handle) = self.pubsub_task_handle.take() {
            Self::safe_cleanup_task(handle, "Cancellation monitoring").await;
        }

        self.job_id = None;
        self.cancellation_token = None; // Also clear token state

        tracing::debug!("Cleaned up cancellation monitoring");
        Ok(())
    }

    /// Complete pubsub integration implementation
    async fn start_pubsub_listener(
        &self,
        job_id: &JobId,
        job_timeout_ms: u64,
        execution_token: CancellationToken,
        cleanup_receiver: oneshot::Receiver<()>,
    ) -> tokio::task::JoinHandle<()> {
        let repository = self.cancellation_repository.clone().unwrap();
        let target_job_id = *job_id;

        tokio::spawn(async move {
            tracing::debug!(
                "Started pubsub listener task for job {}",
                target_job_id.value
            );

            tracing::debug!(
                "About to call subscribe_job_cancellation_with_timeout for job {}",
                target_job_id.value
            );

            // Actual pubsub integration
            let result = repository
                .subscribe_job_cancellation_with_timeout(
                    Box::new(move |received_job_id| {
                        let token = execution_token.clone();
                        Box::pin(async move {
                            tracing::debug!(
                                "Received pubsub cancellation notification for job {} (target: {})",
                                received_job_id.value, target_job_id.value
                            );
                            if received_job_id == target_job_id {
                                tracing::info!(
                                    "Received cancellation request for job {} in Runner - CANCELLING TOKEN",
                                    received_job_id.value
                                );
                                token.cancel(); // Cancel CancellationHelper token
                            } else {
                                tracing::debug!(
                                    "Received cancellation for different job {} (target: {})",
                                    received_job_id.value, target_job_id.value
                                );
                            }
                            Ok(())
                        })
                    }),
                    job_timeout_ms,
                    cleanup_receiver,
                )
                .await;

            if let Err(e) = result {
                tracing::error!("Error in cancellation subscription: {:?}", e);
            }
        })
    }

    /// Safely execute cleanup processing
    async fn safe_cleanup_task(
        task_handle: tokio::task::JoinHandle<()>,
        task_name: &str,
    ) -> CleanupResult {
        match tokio::time::timeout(Duration::from_secs(5), task_handle).await {
            Ok(Ok(_)) => {
                tracing::debug!("{} task completed successfully", task_name);
                CleanupResult::Success
            }
            Ok(Err(join_error)) => {
                tracing::error!("{} task failed: {:?}", task_name, join_error);
                CleanupResult::TaskError(join_error)
            }
            Err(_timeout_error) => {
                tracing::warn!(
                    "{} task cleanup timed out - connection will auto-timeout via infrastructure timeout",
                    task_name
                );
                CleanupResult::Timeout
            }
        }
    }
}

/// Timeout passed to the cancellation subscription (0 means unbounded).
///
/// For streaming jobs `JobData.timeout` is the maximum gap between chunks, not
/// the job duration, so a long-running stream would stop being cancellable
/// once the subscription expired. Such subscriptions end through the cleanup
/// signal when the stream is dropped or the runner is reused instead.
fn subscription_timeout_ms(job_data: &proto::jobworkerp::data::JobData) -> u64 {
    if job_data.streaming_type == proto::jobworkerp::data::StreamingType::None as i32 {
        job_data.timeout
    } else {
        0
    }
}

// RunnerCancellationManagerTrait implementation for compatibility with runner layer
#[async_trait::async_trait]
impl RunnerCancellationManagerTrait for RunnerCancellationManager {
    async fn setup_monitoring(
        &mut self,
        job_id: &JobId,
        job_data: &proto::jobworkerp::data::JobData,
    ) -> Result<jobworkerp_runner::runner::cancellation::CancellationSetupResult> {
        let result = self
            .setup_monitoring(job_id, subscription_timeout_ms(job_data))
            .await?;

        match result {
            CancellationSetupResult::MonitoringStarted => Ok(
                jobworkerp_runner::runner::cancellation::CancellationSetupResult::MonitoringStarted,
            ),
            CancellationSetupResult::AlreadyCancelled => Ok(
                jobworkerp_runner::runner::cancellation::CancellationSetupResult::AlreadyCancelled,
            ),
        }
    }

    async fn cleanup_monitoring(&mut self) -> Result<()> {
        self.cleanup_monitoring().await
    }

    async fn get_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancellation_token.clone().unwrap_or_default()
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation_token
            .as_ref()
            .is_some_and(|t| t.is_cancelled())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::BoxFuture;
    use proto::jobworkerp::data::{JobData, StreamingType};
    use std::sync::Mutex;

    /// Records the subscription timeout and ends the subscription on cleanup.
    #[derive(Debug, Default)]
    struct RecordingRepository {
        timeouts: Mutex<Vec<u64>>,
        subscribed: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl JobQueueCancellationRepository for RecordingRepository {
        async fn broadcast_job_cancellation(&self, _job_id: &JobId) -> Result<()> {
            Ok(())
        }

        async fn subscribe_job_cancellation_with_timeout(
            &self,
            _callback: Box<dyn Fn(JobId) -> BoxFuture<'static, Result<()>> + Send + Sync + 'static>,
            job_timeout_ms: u64,
            cleanup_receiver: oneshot::Receiver<()>,
        ) -> Result<()> {
            self.timeouts.lock().unwrap().push(job_timeout_ms);
            self.subscribed.notify_one();
            let _ = cleanup_receiver.await;
            Ok(())
        }
    }

    async fn subscribed_timeout(streaming_type: StreamingType, timeout: u64) -> u64 {
        let repository = Arc::new(RecordingRepository::default());
        let mut manager = RunnerCancellationManager::new_with_repository(repository.clone());
        let job_data = JobData {
            timeout,
            streaming_type: streaming_type as i32,
            ..Default::default()
        };
        RunnerCancellationManagerTrait::setup_monitoring(
            &mut manager,
            &JobId { value: 1 },
            &job_data,
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), repository.subscribed.notified())
            .await
            .expect("subscription did not start");
        manager.cleanup_monitoring().await.unwrap();
        let timeouts = repository.timeouts.lock().unwrap().clone();
        assert_eq!(timeouts.len(), 1);
        timeouts[0]
    }

    #[tokio::test]
    async fn non_streaming_job_subscription_follows_job_timeout() {
        assert_eq!(subscribed_timeout(StreamingType::None, 1500).await, 1500);
    }

    #[tokio::test]
    async fn streaming_job_subscription_is_unbounded() {
        // JobData.timeout is the inter-chunk gap for streams, so it must not
        // bound how long the stream can still be cancelled.
        assert_eq!(subscribed_timeout(StreamingType::Response, 1500).await, 0);
        assert_eq!(subscribed_timeout(StreamingType::Internal, 1500).await, 0);
    }
}
