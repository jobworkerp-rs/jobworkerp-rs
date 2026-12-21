pub mod hybrid;
pub mod rdb;
pub mod temp_reaper;

#[cfg(test)]
pub mod check_worker_streaming_test;

use anyhow::Result;
use async_trait::async_trait;
use infra::infra::job::rows::{JobqueueAndCodec, UseJobqueueAndCodec};
use infra::infra::runner::rows::RunnerWithSchema;
use jobworkerp_base::error::JobWorkerError;
use memory_utils::cache::moka::{MokaCacheImpl, UseMokaCache};
use proto::jobworkerp::data::{Worker, WorkerData, WorkerId};
use std::fmt;

pub use infra::infra::worker::temp::{TempWorkerEntry, TempWorkerJob, TempWorkerRecord};
use std::sync::Arc;

use super::runner::UseRunnerApp;

/// Prefix of the names of temporary workers (`WorkerApp::create_temp`).
/// Persistent workers may not use it, so the name alone tells the two apart
/// without asking the RDB.
pub const TEMP_WORKER_NAME_PREFIX: &str = "__";

pub fn is_temp_worker_name(name: &str) -> bool {
    name.starts_with(TEMP_WORKER_NAME_PREFIX)
}

/// A unique temporary worker name derived from `name`.
pub(crate) fn temp_worker_name(name: &str) -> String {
    format!(
        "{TEMP_WORKER_NAME_PREFIX}{}",
        command_utils::text::TextUtil::generate_random_key(Some(&name.to_string()))
    )
}

/// The definition a temp worker is stored with: a temp name, and no static
/// runner pool, since a new id each time would never reuse one and
/// `delete_temp` does not release pools.
pub(crate) fn temp_worker_data(worker: WorkerData) -> WorkerData {
    WorkerData {
        name: temp_worker_name(&worker.name),
        use_static: false,
        ..worker
    }
}

/// The (id, name) of the workers whose names are reserved for temp workers.
pub(crate) fn temp_named_workers(workers: &[Worker]) -> Vec<(i64, &str)> {
    workers
        .iter()
        .filter_map(|w| Some((w.id?.value, w.data.as_ref()?.name.as_str())))
        .filter(|(_, name)| is_temp_worker_name(name))
        .collect()
}

/// A job for the temp workers of tests that do not care which job it is.
#[cfg(any(test, feature = "test-utils"))]
pub fn test_temp_job() -> TempWorkerJob {
    TempWorkerJob {
        job_id: proto::jobworkerp::data::JobId { value: 1 },
        timeout: 0,
        streaming: false,
    }
}

/// The temp worker recorded for `job_id`, for tests.
#[cfg(any(test, feature = "test-utils"))]
pub async fn find_temp_entry_by_job(
    worker_app: &dyn WorkerApp,
    job_id: proto::jobworkerp::data::JobId,
) -> Result<Option<TempWorkerEntry>> {
    Ok(worker_app
        .find_all_temp_entries()
        .await?
        .into_iter()
        .find(|e| e.record.job_id == Some(job_id)))
}

/// Checks shared by every `WorkerApp`: settings a built-in runner would reject
/// fail on create, update and temp worker creation, and nothing is saved.
#[cfg(test)]
pub(crate) async fn assert_invalid_builtin_settings_are_rejected(
    app: &dyn WorkerApp,
) -> Result<()> {
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
    use jobworkerp_base::error::JobWorkerError;
    use jobworkerp_runner::jobworkerp::runner::EnvOptions;
    use jobworkerp_runner::jobworkerp::runner::{
        CommandRunnerSettings, DockerRunnerSettings, PythonCommandRunnerSettings,
    };
    use proto::jobworkerp::data::{RunnerId, RunnerType};

    fn assert_invalid<T: std::fmt::Debug>(result: Result<T>, case: &str) {
        let error = result.expect_err(case);
        assert!(
            matches!(
                error.downcast_ref::<JobWorkerError>(),
                Some(JobWorkerError::InvalidParameter(_))
            ),
            "{case}: {error:#}"
        );
    }
    let command = |env_options: EnvOptions, default_stream_timeout_ms: Option<u64>| {
        ProstMessageCodec::serialize_message(&CommandRunnerSettings {
            env_options: Some(env_options),
            default_stream_timeout_ms,
        })
        .unwrap()
    };
    let worker = |name: &str, runner_type: RunnerType, runner_settings: Vec<u8>| WorkerData {
        name: name.to_string(),
        runner_id: Some(RunnerId {
            value: runner_type as i64,
        }),
        runner_settings,
        ..Default::default()
    };
    let inherit = |pattern: &str| EnvOptions {
        inherit_names: vec![pattern.to_string()],
        ..Default::default()
    };

    // The rules themselves are tested with the runner; these cases show each
    // kind of check is applied on every path that saves settings.
    let invalid = [
        (
            "env options",
            RunnerType::Command,
            command(inherit("*"), None),
        ),
        (
            "command zero timeout",
            RunnerType::Command,
            command(EnvOptions::default(), Some(0)),
        ),
        (
            "python env options",
            RunnerType::PythonCommand,
            ProstMessageCodec::serialize_message(&PythonCommandRunnerSettings {
                python_version: "3.12".to_string(),
                env_options: Some(inherit("*")),
                ..Default::default()
            })
            .unwrap(),
        ),
        (
            "docker zero timeout",
            RunnerType::Docker,
            ProstMessageCodec::serialize_message(&DockerRunnerSettings {
                default_stream_timeout_ms: Some(0),
                ..Default::default()
            })
            .unwrap(),
        ),
    ];
    for (case, runner_type, settings) in invalid {
        let name = format!("invalid_settings_{}", case.replace(' ', "_"));
        let data = worker(&name, runner_type, settings);
        assert_invalid(app.create(&data).await, case);
        assert!(
            app.find_by_name(&name).await?.is_none(),
            "{case}: not saved"
        );
        assert_invalid(app.upsert_by_name(&data).await, case);
        let job = TempWorkerJob {
            job_id: proto::jobworkerp::data::JobId { value: 9_300_001 },
            timeout: 1_000,
            streaming: false,
        };
        assert_invalid(app.create_temp(data, job).await, case);
    }

    let valid = command(inherit("CARGO_*"), Some(1_000));
    let id = app
        .create(&worker(
            "valid_command_settings",
            RunnerType::Command,
            valid.clone(),
        ))
        .await?;
    assert_invalid(
        app.update(
            &id,
            &Some(worker(
                "valid_command_settings",
                RunnerType::Command,
                command(inherit("*"), None),
            )),
        )
        .await,
        "update",
    );
    let saved = app
        .find(&id)
        .await?
        .and_then(|w| w.data)
        .expect("worker is saved");
    assert_eq!(
        saved.runner_settings, valid,
        "update must not change the worker"
    );

    for (name, runner_type, settings) in [
        ("empty_command_settings", RunnerType::Command, vec![]),
        ("empty_docker_settings", RunnerType::Docker, vec![]),
        ("unchecked_runner_settings", RunnerType::HttpRequest, vec![]),
    ] {
        app.create(&worker(name, runner_type, settings)).await?;
    }
    Ok(())
}

/// Checks shared by the temp worker tests of every `WorkerApp`.
#[cfg(test)]
pub(crate) async fn assert_temp_worker_is_recorded_with_its_job(
    app: &dyn WorkerApp,
    runner_id: proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let job = TempWorkerJob {
        job_id: proto::jobworkerp::data::JobId { value: 9_200_001 },
        timeout: 45_000,
        streaming: true,
    };
    let entry_of = |entries: Vec<TempWorkerEntry>, id: WorkerId| {
        entries
            .into_iter()
            .find(|e| e.record.worker_id() == Some(id))
    };
    let before = command_utils::util::datetime::now_millis();
    let worker = app
        .create_temp(
            WorkerData {
                name: "recorded".to_string(),
                runner_id: Some(runner_id),
                ..Default::default()
            },
            job,
        )
        .await?;
    let id = worker.id.unwrap();

    let entry = entry_of(app.find_all_temp_entries().await?, id).expect("recorded");
    assert_eq!(entry.record.worker.as_ref(), Some(&worker));
    assert_eq!(entry.record.job_id, Some(job.job_id));
    assert_eq!(entry.record.timeout, 45_000);
    assert!(entry.record.streaming);
    assert!(entry.record.created_at >= before);
    assert_eq!(entry.started_at, None);

    assert!(app.mark_temp_started(&id, 1_700_000_000_000).await?);
    let entry = entry_of(app.find_all_temp_entries().await?, id).expect("recorded");
    assert_eq!(entry.started_at, Some(1_700_000_000_000));
    assert_eq!(app.find_temp_entry(&id).await?, Some(entry));

    assert!(app.delete_temp(&id).await?);
    assert!(entry_of(app.find_all_temp_entries().await?, id).is_none());
    assert_eq!(app.find_temp_entry(&id).await?, None);
    assert!(!app.mark_temp_started(&id, 1_700_000_001_000).await?);
    assert!(entry_of(app.find_all_temp_entries().await?, id).is_none());
    Ok(())
}

pub(crate) fn validate_persistent_worker_name(name: &str) -> Result<()> {
    if is_temp_worker_name(name) {
        Err(JobWorkerError::InvalidParameter(format!(
            "worker name must not start with {TEMP_WORKER_NAME_PREFIX:?}, which is reserved for temporary workers: {name}"
        ))
        .into())
    } else {
        Ok(())
    }
}

/// Check if an anyhow::Error wraps a DB unique constraint violation.
pub(crate) fn is_unique_violation(e: &anyhow::Error) -> bool {
    if let Some(JobWorkerError::DBError(sqlx_err)) = e.downcast_ref::<JobWorkerError>() {
        return sqlx_err
            .as_database_error()
            .is_some_and(|dbe| dbe.is_unique_violation());
    }
    false
}

#[async_trait]
pub trait WorkerAppCacheHelper: Send + Sync {
    fn memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Worker>;
    /// Lists of persistent workers: every `find_list` and the persistent part
    /// of `find_all_worker_list`.
    fn list_memory_cache(&self) -> &MokaCacheImpl<Arc<String>, Vec<Worker>>;
    /// Drop the cached temp workers of `find_all_worker_list`, where they are
    /// cached apart from `list_memory_cache` so that creating a temp worker
    /// does not make every process reread the RDB list.
    async fn clear_temp_list_cache(&self) {}
    //cache control
    // create cache for temporary worker
    async fn create_cache(&self, id: &WorkerId, worker: &Worker) -> Result<()> {
        let k = Arc::new(Self::find_cache_key(id));
        self.memory_cache()
            .set_cache(k.clone(), worker.clone())
            .await;
        Ok(())
    }
    /// Drop the in-memory caches of one worker. The lists dropped follow the
    /// kind its name tells; without a name it may be either, so both go.
    /// Without an id either, everything goes (a delete-all event).
    async fn clear_worker_cache(&self, id: Option<&WorkerId>, name: Option<&str>) {
        if id.is_none() && name.is_none() {
            return self.clear_cache_all().await;
        }
        if let Some(id) = id {
            let k = Arc::new(Self::find_cache_key(id));
            let _ = self.memory_cache().delete_cache(&k).await; // ignore error
        }
        if let Some(name) = name {
            let k = Arc::new(Self::find_name_cache_key(name));
            let _ = self.memory_cache().delete_cache(&k).await; // ignore error
        }
        match name {
            Some(name) if is_temp_worker_name(name) => self.clear_temp_list_cache().await,
            Some(_) => {
                let _ = self.list_memory_cache().clear().await;
            }
            None => self.clear_all_list_cache().await,
        }
    }
    async fn clear_cache(&self, id: &WorkerId) {
        self.clear_worker_cache(Some(id), None).await;
    }
    async fn clear_cache_by_name(&self, name: &str) {
        self.clear_worker_cache(None, Some(name)).await;
    }
    /// Drop the caches of a worker known to be temporary, without its name.
    async fn clear_temp_worker_cache(&self, id: &WorkerId) {
        let k = Arc::new(Self::find_cache_key(id));
        let _ = self.memory_cache().delete_cache(&k).await; // ignore error
        self.clear_temp_list_cache().await;
    }
    async fn clear_all_list_cache(&self) {
        let _ = self.list_memory_cache().clear().await;
        self.clear_temp_list_cache().await;
    }
    // all clear
    async fn clear_cache_all(&self) {
        let _ = self.memory_cache().clear().await; // ignore error
        self.clear_all_list_cache().await;
    }

    fn find_list_cache_key(limit: Option<i32>, offset: Option<i64>) -> String {
        if let Some(l) = limit {
            [
                "worker_list:",
                l.to_string().as_str(),
                ":",
                offset.unwrap_or(0i64).to_string().as_str(),
            ]
            .join("")
        } else {
            Self::find_all_list_cache_key()
        }
    }
    fn find_all_list_cache_key() -> String {
        "worker_list:all".to_string()
    }

    fn find_cache_key(id: &WorkerId) -> String {
        ["worker_id:", &id.value.to_string()].join("")
    }

    fn find_name_cache_key(name: &str) -> String {
        ["wn:", name].join("")
    }
}

#[async_trait]
pub trait WorkerApp: UseRunnerApp + fmt::Debug + Send + Sync + 'static {
    // async fn reflesh_redis_record_from_rdb(&self) -> Result<()> ;

    async fn create(&self, worker: &WorkerData) -> Result<WorkerId>;
    // create a temp worker (only in redis or memory) for `job` and return it
    // as stored (`temp_worker_data`), so that callers enqueue the same
    // definition. `job` is kept with it to decide when it may be reaped.
    async fn create_temp(&self, worker: WorkerData, job: TempWorkerJob) -> Result<Worker>;
    /// Every temp worker with the job it was created for.
    async fn find_all_temp_entries(&self) -> Result<Vec<TempWorkerEntry>>;
    /// One temp worker with the job it was created for.
    async fn find_temp_entry(&self, id: &WorkerId) -> Result<Option<TempWorkerEntry>>;
    /// Record when the job of a temp worker started running. Returns false
    /// when the temp worker no longer exists (nothing is recorded then).
    async fn mark_temp_started(&self, id: &WorkerId, started_at: i64) -> Result<bool>;
    // if worker is None, clear cache only
    async fn update(&self, id: &WorkerId, worker: &Option<WorkerData>) -> Result<bool>;
    // upsert: update-first by name, fallback to create if not found
    async fn upsert_by_name(&self, worker: &WorkerData) -> Result<WorkerId>;
    async fn delete(&self, id: &WorkerId) -> Result<bool>;
    // Delete a temp worker (only from redis/memory, not from RDB)
    async fn delete_temp(&self, id: &WorkerId) -> Result<bool>;
    async fn delete_all(&self) -> Result<bool>;

    /// Release a static worker by id: release its runner pool via pubsub.
    /// Verifies worker existence and use_static=true.
    async fn release_static_worker(&self, id: &WorkerId) -> Result<bool>;

    /// Release a static worker by name: resolves name to id, then releases its runner pool.
    async fn release_static_worker_by_name(&self, name: &str) -> Result<bool>;

    /// The workers of `runner_id`.
    async fn find_list_of_runner(
        &self,
        runner_id: &proto::jobworkerp::data::RunnerId,
    ) -> Result<Vec<Worker>> {
        self.find_list(
            vec![],
            None,
            None,
            None,
            None,
            None,
            vec![runner_id.value],
            None,
            None,
        )
        .await
    }

    /// Deletes the runner `id`, then releases its static workers whatever
    /// the delete returned: the removal unloads the runner before it
    /// commits, and static pools would keep its instances.
    async fn delete_runner_releasing_static_workers(
        &self,
        id: &proto::jobworkerp::data::RunnerId,
    ) -> Result<bool> {
        let deleted = self.runner_app().delete_runner(id).await;
        self.release_static_workers_of(id).await;
        deleted
    }

    /// Releases the static workers of `runner_id`, whose pools keep instances
    /// of a runner that changed or is gone. Failures only warn.
    async fn release_static_workers_of(&self, runner_id: &proto::jobworkerp::data::RunnerId) {
        let workers = match self.find_list_of_runner(runner_id).await {
            Ok(workers) => workers,
            Err(e) => {
                tracing::warn!(
                    "cannot find the workers of runner {}: {e:#}",
                    runner_id.value
                );
                return;
            }
        };
        for worker in workers {
            if let (Some(worker_id), Some(data)) = (worker.id, worker.data)
                && data.use_static
                && let Err(e) = self.release_static_worker(&worker_id).await
            {
                tracing::warn!(
                    "cannot release the static runners of worker {}: {e:#}",
                    worker_id.value
                );
            }
        }
    }

    /// Release all static workers: release all runner pools via pubsub.
    /// Note: uses `publish_worker_all_deleted`, which clears runner pools for all static workers
    /// and also clears worker definition caches for all workers (including non-static) as a side effect.
    /// Non-static workers are unaffected in terms of runner pools (they don't use pooling).
    async fn release_all_static_workers(&self) -> Result<bool>;

    async fn find_data_by_name(&self, name: &str) -> Result<Option<WorkerData>>
    where
        Self: Send + 'static,
    {
        self.find_by_name(name)
            .await
            .map(|w| w.and_then(|w| w.data))
    }

    async fn find_data(&self, id: &WorkerId) -> Result<Option<WorkerData>>
    where
        Self: Send + 'static,
    {
        self.find(id).await.map(|w| w.and_then(|w| w.data))
    }

    async fn find_data_by_opt(&self, idopt: Option<&WorkerId>) -> Result<Option<WorkerData>>
    where
        Self: Send + 'static,
    {
        if let Some(id) = idopt {
            self.find_data(id).await
        } else {
            Ok(None)
        }
    }

    async fn find_by_opt(&self, idopt: Option<&WorkerId>) -> Result<Option<Worker>>
    where
        Self: Send + 'static,
    {
        if let Some(id) = idopt {
            self.find(id).await
        } else {
            Ok(None)
        }
    }

    async fn find(&self, id: &WorkerId) -> Result<Option<Worker>>
    where
        Self: Send + 'static;

    async fn find_by_name(&self, name: &str) -> Result<Option<Worker>>
    where
        Self: Send + 'static;

    #[allow(clippy::too_many_arguments)]
    async fn find_list(
        &self,
        runner_types: Vec<i32>,
        channel: Option<String>,
        limit: Option<i32>,
        offset: Option<i64>,
        name_filter: Option<String>,
        is_periodic: Option<bool>,
        runner_ids: Vec<i64>,
        sort_by: Option<proto::jobworkerp::data::WorkerSortField>,
        ascending: Option<bool>,
    ) -> Result<Vec<Worker>>
    where
        Self: Send + 'static;

    async fn find_by_id_or_name(
        &self,
        id: Option<&WorkerId>,
        name: Option<&String>,
    ) -> Result<Worker>
    where
        Self: Send + 'static,
    {
        // get worker data
        match (id, name) {
            (Some(wid), _) => {
                // found worker_id: use it
                self.find(wid).await?.ok_or(
                    JobWorkerError::InvalidParameter(format!(
                        "cannot listen job which worker is None: id={}",
                        wid.value
                    ))
                    .into(),
                )
            }
            (_, Some(wname)) => {
                // found worker_name: use it
                self.find_by_name(wname).await?.ok_or(
                    JobWorkerError::InvalidParameter(format!(
                        "cannot listen job which worker is None: id={wname}"
                    ))
                    .into(),
                )
            }
            (None, None) => Err(JobWorkerError::InvalidParameter(
                "cannot listen job which worker_id is None".to_string(),
            )
            .into()),
        }
    }

    async fn find_all_worker_list(&self) -> Result<Vec<Worker>>
    where
        Self: Send + 'static;

    async fn count(&self) -> Result<i64>
    where
        Self: Send + 'static;

    async fn count_by(
        &self,
        runner_types: Vec<i32>,
        channel: Option<String>,
        name_filter: Option<String>,
        is_periodic: Option<bool>,
        runner_ids: Vec<i64>,
    ) -> Result<i64>
    where
        Self: Send + 'static;

    async fn count_by_channel(&self) -> Result<Vec<(String, i64)>>
    where
        Self: Send + 'static;

    // TODO use memory cache or not.
    // XXX use find_all_worker_list()
    async fn find_worker_ids_by_channel(&self, channel: &String) -> Result<Vec<WorkerId>> {
        self.find_all_worker_list().await.map(|ws| {
            ws.into_iter()
                .filter(|w| {
                    w.data
                        .as_ref()
                        .map(|d| d.channel.as_ref())
                        .is_some_and(|c| {
                            c.unwrap_or(&JobqueueAndCodec::DEFAULT_CHANNEL_NAME.to_string())
                                == channel
                        })
                })
                .filter_map(|w| w.id)
                .collect()
        })
    }
    // for pubsub
    async fn clear_cache_by(&self, id: Option<&WorkerId>, name: Option<&String>) -> Result<()>;

    async fn check_worker_streaming(
        &self,
        id: &WorkerId,
        request_streaming: bool,
        require_client_stream: Option<bool>,
        using: Option<&str>,
    ) -> Result<()> {
        let worker_data = if let Some(Worker {
            id: _,
            data: Some(wd),
        }) = self.find(id).await?
        {
            wd
        } else {
            return Err(
                JobWorkerError::NotFound(format!("worker not found: id={}", id.value)).into(),
            );
        };
        self.check_worker_data_streaming(
            id,
            &worker_data,
            request_streaming,
            require_client_stream,
            using,
        )
        .await
    }

    async fn check_worker_data_streaming(
        &self,
        id: &WorkerId,
        worker_data: &WorkerData,
        request_streaming: bool,
        require_client_stream: Option<bool>,
        using: Option<&str>,
    ) -> Result<()> {
        let runner_id = worker_data.runner_id.ok_or_else(|| {
            anyhow::Error::from(JobWorkerError::InvalidParameter(format!(
                "worker does not have runner_id: id={}",
                id.value
            )))
        })?;
        if let Some(RunnerWithSchema {
            id: _,
            data: Some(runner_data),
            ..
        }) = self.runner_app().find_runner(&runner_id).await?
        {
            let schema = crate::app::runner::find_method_schema(&runner_data, using);
            let (output_type, schema_require_client_stream) = (
                schema
                    .map(|s| s.output_type)
                    .unwrap_or(proto::jobworkerp::data::StreamingOutputType::NonStreaming as i32),
                schema.map(|s| s.require_client_stream).unwrap_or(false),
            );

            // Check streaming output compatibility
            match proto::jobworkerp::data::StreamingOutputType::try_from(output_type).ok() {
                Some(proto::jobworkerp::data::StreamingOutputType::Streaming) => {
                    if !request_streaming {
                        return Err(JobWorkerError::InvalidParameter(
                            "runner does not support non-streaming".to_string(),
                        )
                        .into());
                    }
                }
                Some(proto::jobworkerp::data::StreamingOutputType::NonStreaming) => {
                    if request_streaming {
                        return Err(JobWorkerError::InvalidParameter(
                            "runner does not support streaming".to_string(),
                        )
                        .into());
                    }
                }
                Some(_) => {} // Both
                None => {
                    return Err(JobWorkerError::InvalidParameter(format!(
                        "runner does not support streaming mode: {}",
                        output_type
                    ))
                    .into());
                }
            }

            // Check client streaming compatibility (skip when None)
            if let Some(require) = require_client_stream {
                if require && !schema_require_client_stream {
                    return Err(JobWorkerError::InvalidParameter(
                        "runner does not support client streaming input".to_string(),
                    )
                    .into());
                }
                // Later periods would rerun the method without input.
                if require && worker_data.periodic_interval > 0 {
                    return Err(JobWorkerError::InvalidParameter(
                        "client-streaming methods cannot run on a periodic worker".to_string(),
                    )
                    .into());
                }
                if !require && schema_require_client_stream {
                    return Err(JobWorkerError::InvalidParameter(
                        "runner requires client streaming input; use EnqueueWithClientStream"
                            .to_string(),
                    )
                    .into());
                }
            }

            Ok(())
        } else {
            Err(JobWorkerError::InvalidParameter("runner not found".to_string()).into())
        }
    }
}

pub trait UseWorkerApp {
    fn worker_app(&self) -> &Arc<dyn WorkerApp + 'static>;
}

#[cfg(test)]
mod temp_worker_name_tests {
    use super::*;

    #[test]
    fn temp_names_carry_the_prefix_and_differ() {
        let a = temp_worker_name("job");
        let b = temp_worker_name("job");
        assert!(a.starts_with("__job_"), "{a}");
        assert!(is_temp_worker_name(&a));
        assert_ne!(a, b);
    }

    #[test]
    fn temp_worker_data_renames_and_drops_the_static_pool() {
        let data = temp_worker_data(WorkerData {
            name: "copy".to_string(),
            use_static: true,
            description: "kept".to_string(),
            ..Default::default()
        });
        assert!(data.name.starts_with("__copy_"), "{}", data.name);
        assert!(!data.use_static);
        assert_eq!(data.description, "kept");
    }

    #[test]
    fn only_workers_named_with_the_temp_prefix_are_reported() {
        let worker = |id: i64, name: &str| Worker {
            id: Some(WorkerId { value: id }),
            data: Some(WorkerData {
                name: name.to_string(),
                ..Default::default()
            }),
        };
        let workers = [worker(1, "__legacy"), worker(2, "_ok"), worker(3, "a__b")];
        assert_eq!(temp_named_workers(&workers), vec![(1, "__legacy")]);
    }

    #[test]
    fn only_names_starting_with_the_prefix_are_reserved() {
        for reserved in ["__", "__x", "___x"] {
            assert!(
                validate_persistent_worker_name(reserved).is_err(),
                "{reserved}"
            );
        }
        for allowed in ["x", "_x", "a__b", "x__"] {
            assert!(
                validate_persistent_worker_name(allowed).is_ok(),
                "{allowed}"
            );
        }
    }
}
