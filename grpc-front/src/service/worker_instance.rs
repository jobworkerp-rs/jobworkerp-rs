use crate::proto::jobworkerp::data::{Empty, WorkerInstance, WorkerInstanceId};
use crate::proto::jobworkerp::service::worker_instance_service_server::WorkerInstanceService;
use crate::proto::jobworkerp::service::{
    CountInstanceResponse, FindInstanceChannelListResponse, FindInstanceListRequest,
    InstanceChannelInfo,
};
use app::module::AppModule;
use async_stream::stream;
use command_utils::trace::Tracing;
use debug_stub_derive::DebugStub;
use futures::stream::BoxStream;
use infra::infra::worker_instance::{UseWorkerInstanceRepository, WorkerInstanceRepository};
use jobworkerp_base::WORKER_INSTANCE_CONFIG;
use std::collections::HashMap;
use std::sync::Arc;
use tonic::Response;

/// Implementation of WorkerInstanceService
#[derive(DebugStub)]
pub struct WorkerInstanceGrpcImpl {
    #[debug_stub = "AppModule"]
    app_module: Arc<AppModule>,
}

impl WorkerInstanceGrpcImpl {
    pub fn new(app_module: Arc<AppModule>) -> Self {
        Self { app_module }
    }

    fn worker_instance_repository(&self) -> Arc<dyn WorkerInstanceRepository> {
        self.app_module.repositories.worker_instance_repository()
    }

    async fn get_worker_counts_by_channel(&self) -> HashMap<String, i64> {
        match self.app_module.worker_app.count_by_channel().await {
            Ok(counts) => counts.into_iter().collect(),
            Err(e) => {
                tracing::warn!("Failed to get worker counts by channel: {}", e);
                HashMap::new()
            }
        }
    }
}

impl Tracing for WorkerInstanceGrpcImpl {}

#[tonic::async_trait]
impl WorkerInstanceService for WorkerInstanceGrpcImpl {
    type FindListStream = BoxStream<'static, Result<WorkerInstance, tonic::Status>>;

    #[tracing::instrument(level = "info", skip(self, request), fields(method = "find_list"))]
    async fn find_list(
        &self,
        request: tonic::Request<FindInstanceListRequest>,
    ) -> Result<tonic::Response<Self::FindListStream>, tonic::Status> {
        let _s = Self::trace_request("worker_instance", "find_list", &request);
        let req = request.into_inner();

        let active_only = req.active_only.unwrap_or(true);
        let timeout_millis = WORKER_INSTANCE_CONFIG.timeout_millis();

        let instances = if active_only {
            self.worker_instance_repository()
                .find_all_active(timeout_millis)
                .await
        } else {
            self.worker_instance_repository().find_all().await
        }
        .map_err(|e| {
            tracing::error!("Failed to get worker instances: {}", e);
            tonic::Status::internal("Failed to get worker instances")
        })?;

        // Filter by channel if specified
        let filtered: Vec<WorkerInstance> = if let Some(channel) = req.channel {
            instances
                .into_iter()
                .filter(|inst| {
                    inst.data
                        .as_ref()
                        .map(|d| d.channels.iter().any(|c| c.name == channel))
                        .unwrap_or(false)
                })
                .collect()
        } else {
            instances
        };

        Ok(Response::new(Box::pin(stream! {
            for inst in filtered {
                yield Ok(inst);
            }
        })))
    }

    #[tracing::instrument(level = "info", skip(self, request), fields(method = "count"))]
    async fn count(
        &self,
        request: tonic::Request<Empty>,
    ) -> Result<tonic::Response<CountInstanceResponse>, tonic::Status> {
        let _s = Self::trace_request("worker_instance", "count", &request);

        let timeout_millis = WORKER_INSTANCE_CONFIG.timeout_millis();

        let all = self
            .worker_instance_repository()
            .find_all()
            .await
            .map_err(|e| {
                tracing::error!("Failed to get worker instances: {}", e);
                tonic::Status::internal("Failed to get worker instances")
            })?;

        let active = self
            .worker_instance_repository()
            .find_all_active(timeout_millis)
            .await
            .map_err(|e| {
                tracing::error!("Failed to get active worker instances: {}", e);
                tonic::Status::internal("Failed to get active worker instances")
            })?;

        Ok(Response::new(CountInstanceResponse {
            total: all.len() as i64,
            active: active.len() as i64,
        }))
    }

    #[tracing::instrument(level = "info", skip(self, request), fields(method = "find"))]
    async fn find(
        &self,
        request: tonic::Request<WorkerInstanceId>,
    ) -> Result<tonic::Response<WorkerInstance>, tonic::Status> {
        let _s = Self::trace_request("worker_instance", "find", &request);
        let id = request.into_inner();

        match self.worker_instance_repository().find(&id).await {
            Ok(Some(inst)) => Ok(Response::new(inst)),
            Ok(None) => Err(tonic::Status::not_found("Worker instance not found")),
            Err(e) => {
                tracing::error!("Failed to find worker instance: {}", e);
                Err(tonic::Status::internal("Failed to find worker instance"))
            }
        }
    }

    #[tracing::instrument(
        level = "info",
        skip(self, request),
        fields(method = "find_channel_list")
    )]
    async fn find_channel_list(
        &self,
        request: tonic::Request<Empty>,
    ) -> Result<tonic::Response<FindInstanceChannelListResponse>, tonic::Status> {
        let _s = Self::trace_request("worker_instance", "find_channel_list", &request);

        let timeout_millis = WORKER_INSTANCE_CONFIG.timeout_millis();

        // Get channel aggregation from repository
        let channel_aggregation = self
            .worker_instance_repository()
            .get_channel_aggregation(timeout_millis)
            .await
            .map_err(|e| {
                tracing::error!("Failed to get channel aggregation: {}", e);
                tonic::Status::internal("Failed to get channel aggregation")
            })?;

        // Get worker definition counts
        let worker_counts = self.get_worker_counts_by_channel().await;

        // Build response
        let channels = channel_aggregation
            .into_iter()
            .map(|(name, agg)| {
                let display_name = if name.is_empty() {
                    "[default]".to_string()
                } else {
                    name.clone()
                };
                let worker_count = *worker_counts.get(&name).unwrap_or(&0);

                InstanceChannelInfo {
                    name: display_name,
                    total_concurrency: agg.total_concurrency,
                    active_instances: agg.active_instances as i32,
                    worker_count,
                }
            })
            .collect();

        Ok(Response::new(FindInstanceChannelListResponse { channels }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::jobworkerp::data::{ChannelConfig, WorkerInstanceData};
    use app::module::test::create_rdb_chan_test_app;
    use command_utils::util::datetime;
    use infra_utils::infra::test::TEST_RUNTIME;

    async fn standalone_service() -> (WorkerInstanceGrpcImpl, Arc<AppModule>) {
        let app_module = Arc::new(create_rdb_chan_test_app(true, false).await.unwrap());
        (WorkerInstanceGrpcImpl::new(app_module.clone()), app_module)
    }

    // Registers the way worker-main does at startup: through its own call to
    // worker_instance_repository(), separate from the service's calls.
    async fn register_instance(app_module: &AppModule, id: WorkerInstanceId) {
        let now = datetime::now_millis();
        app_module
            .repositories
            .worker_instance_repository()
            .upsert(
                &id,
                &WorkerInstanceData {
                    ip_address: "192.168.1.10".to_string(),
                    hostname: Some("standalone-host".to_string()),
                    channels: vec![
                        ChannelConfig {
                            name: "".to_string(),
                            concurrency: 4,
                        },
                        ChannelConfig {
                            name: "gpu".to_string(),
                            concurrency: 1,
                        },
                    ],
                    registered_at: now,
                    last_heartbeat: now,
                    rdb_status_index_recovery_version: 0,
                    host_info: None,
                    host_status: None,
                },
            )
            .await
            .unwrap();
    }

    #[test]
    fn traced_request_leaves_out_the_auth_token() {
        use crate::service::trace_capture::{TOKEN, request_attributes, request_in_trace};
        const TRACE_ID: &str = "00000000000000000000000000000597";
        TEST_RUNTIME.block_on(async {
            let (service, _app_module) = standalone_service().await;
            let _ = service.count(request_in_trace(Empty {}, TRACE_ID)).await;

            let rendered = request_attributes(TRACE_ID);
            assert_eq!(rendered.len(), 1, "{rendered:?}");
            assert!(!rendered[0].contains(TOKEN), "{rendered:?}");
        });
    }

    #[test]
    fn standalone_service_reports_the_registered_instance() {
        TEST_RUNTIME.block_on(async {
            let (service, app_module) = standalone_service().await;
            let id = WorkerInstanceId { value: 90001 };
            register_instance(&app_module, id).await;

            let count = service
                .count(tonic::Request::new(Empty {}))
                .await
                .unwrap()
                .into_inner();
            assert_eq!((count.total, count.active), (1, 1));

            let found = service
                .find(tonic::Request::new(id))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(found.id, Some(id));
            assert_eq!(
                found.data.and_then(|data| data.hostname).as_deref(),
                Some("standalone-host")
            );

            let mut channels = service
                .find_channel_list(tonic::Request::new(Empty {}))
                .await
                .unwrap()
                .into_inner()
                .channels;
            channels.sort_by(|a, b| a.name.cmp(&b.name));
            let summary: Vec<_> = channels
                .iter()
                .map(|c| (c.name.as_str(), c.total_concurrency, c.active_instances))
                .collect();
            assert_eq!(summary, vec![("[default]", 4, 1), ("gpu", 1, 1)]);
        })
    }

    #[test]
    fn standalone_service_without_registration_is_empty() {
        TEST_RUNTIME.block_on(async {
            let (service, _app_module) = standalone_service().await;

            let count = service
                .count(tonic::Request::new(Empty {}))
                .await
                .unwrap()
                .into_inner();
            assert_eq!((count.total, count.active), (0, 0));

            let status = service
                .find(tonic::Request::new(WorkerInstanceId { value: 90002 }))
                .await
                .unwrap_err();
            assert_eq!(status.code(), tonic::Code::NotFound);
        })
    }
}
