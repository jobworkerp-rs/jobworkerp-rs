//! E2E tests for EnqueueWithClientStream.
//!
//! These tests exercise the full dispatcher pipeline with hello_runner's
//! "feed_hello" method, verifying that client streaming feed data flows
//! through RedisFeedPublisher (Scalable) → feed_bridge → runner → streaming output.
//!
//! All sub-tests share a single `start_test_worker` call to avoid
//! accumulating leaked dispatchers (Box::leak in start_test_worker),
//! which would exhaust the shared DB connection pool.
//! Must run with --test-threads=1.
//! The Scalable test requires Redis (create_hybrid_test_app); the Standalone
//! test uses create_rdb_chan_test_app.

use anyhow::Result;
use futures::StreamExt;
use infra::infra::job::queue::redis::{RedisJobQueueRepository, UseRedisJobQueueRepository};
use infra_utils::infra::test::TEST_RUNTIME;
use proto::jobworkerp::data::result_output_item;
use proto::jobworkerp::data::{Priority, ResponseType, StreamingType, WorkerData};
use std::collections::HashMap;
use std::sync::Arc;
use tests_with_worker::{TestWorkerHandle, start_test_worker};
use tokio::time::Duration;
use tokio_util::task::AbortOnDropHandle;

/// Encode a string as HelloArgs protobuf (field 1, string).
fn encode_hello_args(s: &str) -> Vec<u8> {
    use prost::encoding::{WireType, encode_key, encode_varint};
    let bytes = s.as_bytes();
    let mut buf = Vec::new();
    encode_key(1, WireType::LengthDelimited, &mut buf);
    encode_varint(bytes.len() as u64, &mut buf);
    buf.extend_from_slice(bytes);
    buf
}

/// Decode HelloRunnerResult protobuf (field 1, string) to String.
fn decode_hello_result(data: &[u8]) -> String {
    use prost::encoding::{WireType, decode_key, decode_varint};
    let mut buf = data;
    let key = decode_key(&mut buf);
    if !matches!(key, Ok((1, WireType::LengthDelimited))) {
        return String::new();
    }
    if let Ok(len) = decode_varint(&mut buf) {
        let len = len as usize;
        if buf.len() >= len {
            return String::from_utf8_lossy(&buf[..len]).to_string();
        }
    }
    String::new()
}

/// Ensure the HelloPlugin runner exists in DB and return its ID.
///
/// In test setup, plugins are loaded into memory by setup_test_*_module
/// but not inserted into DB. We insert a runner row directly using
/// INSERT OR IGNORE, then find by ID (bypassing name cache).
async fn find_or_create_hello_runner_id(
    app_module: &app::module::AppModule,
) -> Result<proto::jobworkerp::data::RunnerId> {
    let plugin_path = find_hello_plugin_path()?;
    let rdb_module = app_module
        .repositories
        .rdb_module
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("No RDB module available"))?;

    // Generate a stable ID for the runner
    let runner_id = app_module.job_app.generate_job_id()?.value;

    use infra::infra::runner::rdb::RunnerRepository;
    let runner_row = infra::infra::runner::rows::RunnerRow {
        id: runner_id,
        name: "HelloPlugin".to_string(),
        description: "Hello plugin for E2E test".to_string(),
        definition: plugin_path,
        r#type: proto::jobworkerp::data::RunnerType::Plugin as i32,
        created_at: command_utils::util::datetime::now_millis(),
    };
    // INSERT OR IGNORE: succeeds if new, silently skips if name already exists
    let _ = rdb_module.runner_repository.create(&runner_row).await;

    // Find by direct DB query (bypasses moka name cache)
    let runner = rdb_module
        .runner_repository
        .find_by_name("HelloPlugin")
        .await?
        .ok_or_else(|| anyhow::anyhow!("HelloPlugin runner not found after insert"))?;
    runner
        .id
        .ok_or_else(|| anyhow::anyhow!("HelloPlugin runner has no ID"))
}

/// Find the hello_runner dylib path from TEST_PLUGIN_DIR locations.
fn find_hello_plugin_path() -> Result<String> {
    let ext = if cfg!(target_os = "macos") {
        "dylib"
    } else if cfg!(target_os = "windows") {
        "dll"
    } else {
        "so"
    };

    let dirs = app::module::test::TEST_PLUGIN_DIR;
    for dir in dirs.split(',') {
        let path = std::path::Path::new(dir).join(format!("libplugin_runner_hello.{}", ext));
        if path.exists() {
            return Ok(path.to_string_lossy().to_string());
        }
    }
    Err(anyhow::anyhow!(
        "HelloPlugin dylib not found in TEST_PLUGIN_DIR: {}",
        dirs
    ))
}

/// Load HelloPlugin into the AppModule's runner_factory plugins.
///
/// `create_hybrid_test_app` creates an empty `Plugins` instance for
/// `config_module.runner_factory`, so plugin runners are not available
/// to the worker dispatcher. This helper loads them explicitly.
async fn load_hello_plugin(app_module: &app::module::AppModule) {
    let plugins = &app_module.config_module.runner_factory.plugins;
    plugins
        .load_plugin_files(app::module::test::TEST_PLUGIN_DIR)
        .await;
}

/// Create a worker configured for feed_hello method.
async fn create_feed_hello_worker(
    app_module: &app::module::AppModule,
    runner_id: proto::jobworkerp::data::RunnerId,
) -> Result<proto::jobworkerp::data::WorkerId> {
    let worker_data = WorkerData {
        name: format!(
            "feed_hello_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ),
        runner_id: Some(runner_id),
        runner_settings: Vec::new(),
        use_static: true,
        response_type: ResponseType::Direct as i32,
        store_success: false,
        store_failure: false,
        ..Default::default()
    };
    app_module.worker_app.create(&worker_data).await
}

/// Concatenates the text of the Data items of a result stream.
fn data_text(items: &[proto::jobworkerp::data::ResultOutputItem]) -> String {
    items
        .iter()
        .filter_map(|item| match &item.item {
            Some(result_output_item::Item::Data(data)) => Some(decode_hello_result(data)),
            _ => None,
        })
        .collect()
}

type EnqueueOutput = (
    proto::jobworkerp::data::JobId,
    Option<proto::jobworkerp::data::JobResult>,
    Option<futures::stream::BoxStream<'static, proto::jobworkerp::data::ResultOutputItem>>,
);

/// Enqueues a `feed_hello` job as EnqueueWithClientStream does and returns
/// its output stream; the wait for the final result runs in the background.
async fn enqueue_feed_hello(
    app_module: &app::module::AppModule,
    worker_id: proto::jobworkerp::data::WorkerId,
    job_id: proto::jobworkerp::data::JobId,
) -> Result<EnqueueOutput> {
    let worker = app_module
        .worker_app
        .find(&worker_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("worker not found"))?;
    let (job_id, result) = app_module
        .job_app
        .enqueue_job_with_client_stream(
            Arc::new(HashMap::new()),
            worker,
            encode_hello_args("World"),
            None,
            0,
            0,
            30000,
            job_id,
            Some("feed_hello".to_string()),
            None,
        )
        .await?;
    let (result, stream) = result.into_parts();
    tokio::spawn(result);
    Ok((job_id, None, stream))
}

/// Enqueues a `feed_hello` streaming job with a reserved ID in the background.
fn spawn_feed_hello_enqueue(
    app_module: &Arc<app::module::AppModule>,
    worker_id: proto::jobworkerp::data::WorkerId,
    job_id: proto::jobworkerp::data::JobId,
) -> AbortOnDropHandle<Result<EnqueueOutput>> {
    let app = app_module.clone();
    AbortOnDropHandle::new(tokio::spawn(async move {
        enqueue_feed_hello(&app, worker_id, job_id).await
    }))
}

/// Waits for an enqueue started by `spawn_feed_hello_enqueue` and collects its
/// Direct response stream.
async fn collect_enqueued_output(
    enqueue_task: AbortOnDropHandle<Result<EnqueueOutput>>,
) -> Result<Vec<proto::jobworkerp::data::ResultOutputItem>> {
    let (_job_id, _job_result, stream) =
        tokio::time::timeout(Duration::from_secs(30), enqueue_task)
            .await
            .map_err(|_| anyhow::anyhow!("Enqueue task did not finish"))???;
    let stream = stream.ok_or_else(|| anyhow::anyhow!("Expected a Direct response stream"))?;
    tokio::time::timeout(Duration::from_secs(30), stream.collect::<Vec<_>>())
        .await
        .map_err(|_| anyhow::anyhow!("Stream collection timed out"))
}

/// Waits until the worker runs the job, so that input sent afterwards reaches
/// a runner that is already waiting for it.
async fn wait_until_running(
    app_module: &app::module::AppModule,
    job_id: &proto::jobworkerp::data::JobId,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(10), async {
        while app_module.job_app.find_job_status(job_id).await?
            != Some(proto::jobworkerp::data::JobProcessingStatus::Running)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await
    .map_err(|_| anyhow::anyhow!("the job did not start running"))?
}

/// The Redis repositories of a Scalable test app.
fn redis_module(
    app_module: &app::module::AppModule,
) -> Result<&infra::infra::module::redis::RedisRepositoryModule> {
    app_module
        .repositories
        .redis_module
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("This test requires Redis"))
}

// ---------------------------------------------------------------------------
// Sub-test functions called from the single entry-point test below.
// Each is a standalone async fn receiving shared AppModule & runner/worker IDs.
// ---------------------------------------------------------------------------

/// Normal flow: enqueue with reserved_job_id + feed via Redis List → verify streaming output.
async fn sub_test_normal_flow(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;

    // Pre-allocate job ID
    let job_id = app_module.job_app.generate_job_id()?;

    let feed_pub = app_module.feed_publisher.clone();
    let feed_job_id = job_id;

    let enqueue_handle = enqueue_feed_hello(app_module, worker_id, job_id);

    let feed_handle = async move {
        wait_until_running(app_module, &feed_job_id).await?;

        // Send feed chunks
        feed_pub
            .publish_feed(&feed_job_id, encode_hello_args("chunk1"), false)
            .await?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        feed_pub
            .publish_feed(&feed_job_id, encode_hello_args("chunk2"), false)
            .await?;

        tokio::time::sleep(Duration::from_millis(50)).await;

        // Send final
        feed_pub
            .publish_feed(&feed_job_id, Vec::new(), true)
            .await?;

        Ok::<(), anyhow::Error>(())
    };

    let (enqueue_result, feed_result) = tokio::join!(enqueue_handle, feed_handle);
    feed_result?;
    let (_job_id, _job_result, stream) = enqueue_result?;

    let stream = stream.expect("Direct + Response streaming should return a stream");

    // Collect all stream items with timeout
    let items: Vec<_> = tokio::time::timeout(Duration::from_secs(30), stream.collect())
        .await
        .expect("Stream collection timed out");

    // Extract text from Data items
    let collected_text = data_text(&items);

    tracing::info!("sub_test_normal_flow: collected text: {}", collected_text);

    assert!(
        collected_text.contains("Hello World! "),
        "Output should contain greeting. Got: {}",
        collected_text
    );
    assert!(
        collected_text.contains("chunk1"),
        "Output should contain fed data 'chunk1'. Got: {}",
        collected_text
    );
    assert!(
        collected_text.contains("chunk2"),
        "Output should contain fed data 'chunk2'. Got: {}",
        collected_text
    );

    // Verify End trailer exists
    let end_count = items
        .iter()
        .filter(|i| matches!(&i.item, Some(result_output_item::Item::End(_))))
        .count();
    assert_eq!(end_count, 1, "Should have exactly 1 End trailer");

    Ok(())
}

/// Verify a streaming Direct job is not visible until its result stream is subscribed.
async fn sub_test_stream_subscription_precedes_enqueue(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<(
    TestWorkerHandle,
    i64,
    i64,
    Vec<proto::jobworkerp::data::ResultOutputItem>,
)> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;
    let job_id = app_module.job_app.generate_job_id()?;
    let mut subscription_gate =
        infra::infra::job_result::pubsub::test_hooks::ResultStreamSubscriptionGate::install(
            job_id,
        )?;
    let queue = redis_module(app_module)?.redis_job_queue_repository();
    let queue_count_before = queue.count_queue(None, Priority::Medium).await?;

    let enqueue_task = spawn_feed_hello_enqueue(app_module, worker_id, job_id);

    tokio::time::timeout(
        Duration::from_secs(30),
        subscription_gate.wait_until_blocked(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("Timed out waiting for result-stream subscription gate"))??;
    let queue_count_while_subscription_is_gated = queue.count_queue(None, Priority::Medium).await?;
    subscription_gate.release();
    assert_never_retried(app_module, &job_id).await?;

    // Start the worker only after the subscription gate opens; Redis buffers feed data until
    // the worker registers the runner's client-stream receiver.
    let worker_handle = start_test_worker(app_module.clone()).await?;
    let feed_pub = app_module.feed_publisher.clone();
    feed_pub
        .publish_feed(&job_id, encode_hello_args("chunk1"), false)
        .await?;
    feed_pub
        .publish_feed(&job_id, encode_hello_args("chunk2"), false)
        .await?;
    feed_pub.publish_feed(&job_id, Vec::new(), true).await?;

    let items = collect_enqueued_output(enqueue_task).await?;

    Ok((
        worker_handle,
        queue_count_before,
        queue_count_while_subscription_is_gated,
        items,
    ))
}

/// Empty feed: enqueue + immediate final → verify greeting only.
async fn sub_test_empty_feed(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;

    let job_id = app_module.job_app.generate_job_id()?;

    let feed_pub = app_module.feed_publisher.clone();
    let feed_job_id = job_id;

    let enqueue_handle = enqueue_feed_hello(app_module, worker_id, job_id);

    let feed_handle = async move {
        wait_until_running(app_module, &feed_job_id).await?;

        // Send final immediately (no data chunks)
        feed_pub
            .publish_feed(&feed_job_id, Vec::new(), true)
            .await?;

        Ok::<(), anyhow::Error>(())
    };

    let (enqueue_result, feed_result) = tokio::join!(enqueue_handle, feed_handle);
    feed_result?;
    let (_job_id, _job_result, stream) = enqueue_result?;

    let stream = stream.expect("Direct + Response streaming should return a stream");

    let items: Vec<_> = tokio::time::timeout(Duration::from_secs(30), stream.collect())
        .await
        .expect("Stream collection timed out");

    let collected_text = data_text(&items);

    tracing::info!("sub_test_empty_feed: collected text: {}", collected_text);

    assert!(
        collected_text.contains("Hello World! "),
        "Output should contain greeting. Got: {}",
        collected_text
    );

    let end_count = items
        .iter()
        .filter(|i| matches!(&i.item, Some(result_output_item::Item::End(_))))
        .count();
    assert_eq!(end_count, 1, "Should have exactly 1 End trailer");

    Ok(())
}

/// Scalable: input the runner never reads (here, sent after the final) is
/// deleted from Redis when the job ends rather than kept for the retention.
async fn sub_test_unconsumed_input_is_deleted_when_the_job_ends(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    use redis::AsyncCommands;

    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;
    let job_id = app_module.job_app.generate_job_id()?;
    let feed_pub = app_module.feed_publisher.clone();
    feed_pub
        .publish_feed(&job_id, encode_hello_args("chunk"), false)
        .await?;
    feed_pub.publish_feed(&job_id, Vec::new(), true).await?;
    feed_pub
        .publish_feed(&job_id, encode_hello_args("unread"), false)
        .await?;

    let enqueue_task = spawn_feed_hello_enqueue(app_module, worker_id, job_id);
    let items = collect_enqueued_output(enqueue_task).await?;
    let text = data_text(&items);
    assert!(text.contains("chunk"), "Got: {text}");

    let mut conn = redis_module(app_module)?
        .redis_client
        .get_multiplexed_async_connection()
        .await?;
    let key = infra::infra::feed::job_feed_buf_key(&job_id);
    // The deletion runs in the background after the job ends.
    let deleted = tokio::time::timeout(Duration::from_secs(10), async {
        while conn.exists::<_, bool>(&key).await? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::Ok(())
    })
    .await;
    assert!(
        matches!(deleted, Ok(Ok(()))),
        "the unread input must be deleted when the job ends: {deleted:?}"
    );
    Ok(())
}

/// Error case: check_worker_streaming rejects non-client-streaming method
/// when require_client_stream=true is requested.
async fn sub_test_require_check_error(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;

    // "run" method does not support client streaming
    let result = app_module
        .worker_app
        .check_worker_streaming(&worker_id, true, Some(true), Some("run"))
        .await;

    assert!(
        result.is_err(),
        "check_worker_streaming should reject 'run' method with require_client_stream=true"
    );
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("client streaming"),
        "Error should mention client streaming. Got: {}",
        err_msg
    );

    // Reverse guard: "feed_hello" requires client streaming, so non-client-stream call should fail
    let result2 = app_module
        .worker_app
        .check_worker_streaming(&worker_id, true, Some(false), Some("feed_hello"))
        .await;

    assert!(
        result2.is_err(),
        "check_worker_streaming should reject 'feed_hello' when require_client_stream=false"
    );
    let err_msg2 = result2.unwrap_err().to_string();
    assert!(
        err_msg2.contains("EnqueueWithClientStream"),
        "Error should mention EnqueueWithClientStream. Got: {}",
        err_msg2
    );

    Ok(())
}

/// A client-streaming job carries a no-retry policy, so neither the worker
/// nor the recovery of a lost worker reruns it without its input.
async fn assert_never_retried(
    app_module: &app::module::AppModule,
    job_id: &proto::jobworkerp::data::JobId,
) -> Result<()> {
    let job = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(job) = app_module.job_app.find_job(job_id).await? {
                break anyhow::Ok(job);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("the enqueued job was not found"))??;
    let policy = job
        .data
        .and_then(|data| data.overrides)
        .and_then(|overrides| overrides.retry_policy)
        .ok_or_else(|| anyhow::anyhow!("no retry policy override"))?;
    assert_eq!(
        policy.r#type,
        proto::jobworkerp::data::RetryType::None as i32
    );
    assert_eq!(policy.max_retry, 0);
    Ok(())
}

fn assert_invalid_parameter(error: &anyhow::Error, needle: &str) {
    assert!(
        matches!(
            error.downcast_ref::<jobworkerp_base::error::JobWorkerError>(),
            Some(jobworkerp_base::error::JobWorkerError::InvalidParameter(m)) if m.contains(needle)
        ),
        "{error:#}"
    );
}

/// Client-streaming methods run only through EnqueueWithClientStream: the
/// enqueue paths used by workflows, functions and the other RPCs reject them,
/// because a job without a feed would wait for input forever.
async fn sub_test_internal_paths_reject_client_stream_methods(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;
    let worker = app_module
        .worker_app
        .find(&worker_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("worker not found"))?;
    let worker_data = worker.data.clone().unwrap();
    let job_app = &app_module.job_app;
    let meta = Arc::new(HashMap::new());
    let args = encode_hello_args("World");
    let using = Some("feed_hello".to_string());
    for streaming_type in [StreamingType::Response, StreamingType::Internal] {
        let results = [
            job_app
                .enqueue_job(
                    meta.clone(),
                    Some(&worker_id),
                    None,
                    args.clone(),
                    None,
                    0,
                    0,
                    30000,
                    None,
                    streaming_type,
                    using.clone(),
                    None,
                )
                .await
                .map(|_| ()),
            job_app
                .enqueue_job_with_worker(
                    meta.clone(),
                    worker.clone(),
                    args.clone(),
                    None,
                    0,
                    0,
                    30000,
                    None,
                    streaming_type,
                    using.clone(),
                    None,
                )
                .await
                .map(|_| ()),
            job_app
                .enqueue_job_with_channel(
                    meta.clone(),
                    worker.clone(),
                    args.clone(),
                    None,
                    0,
                    0,
                    30000,
                    None,
                    streaming_type,
                    using.clone(),
                    None,
                )
                .await
                .map(|_| ()),
            job_app
                .enqueue_job_with_temp_worker(
                    meta.clone(),
                    worker_data.clone(),
                    args.clone(),
                    None,
                    0,
                    0,
                    30000,
                    None,
                    streaming_type,
                    using.clone(),
                    None,
                )
                .await
                .map(|_| ()),
        ];
        for result in results {
            let error = result.expect_err("a client-streaming method must be rejected");
            assert_invalid_parameter(&error, "EnqueueWithClientStream");
        }
    }
    // Even EnqueueWithClientStream rejects a periodic worker, whose later
    // periods would run without input.
    let periodic_id = app_module
        .worker_app
        .create(&WorkerData {
            name: format!("feed_hello_periodic_{}", job_app.generate_job_id()?.value),
            runner_id: Some(*runner_id),
            periodic_interval: 60_000,
            response_type: ResponseType::NoResult as i32,
            ..Default::default()
        })
        .await?;
    let error = enqueue_feed_hello(app_module, periodic_id, job_app.generate_job_id()?)
        .await
        .map(|_| ())
        .expect_err("a periodic worker cannot run a client-streaming method");
    assert_invalid_parameter(&error, "periodic");
    Ok(())
}

/// Standalone: the client sends all input, including the final, before the
/// runner registers (the worker is not running yet). The input is kept for the
/// runner, and once the job ends the feed rejects late input.
async fn sub_test_standalone_input_sent_before_the_worker_starts(
    app_module: &Arc<app::module::AppModule>,
    runner_id: &proto::jobworkerp::data::RunnerId,
) -> Result<()> {
    let worker_id = create_feed_hello_worker(app_module, *runner_id).await?;
    let job_id = app_module.job_app.generate_job_id()?;
    let enqueue_task = spawn_feed_hello_enqueue(app_module, worker_id, job_id);

    let feed_pub = app_module.feed_publisher.clone();
    feed_pub
        .publish_feed(&job_id, encode_hello_args("early1"), false)
        .await?;
    feed_pub
        .publish_feed(&job_id, encode_hello_args("early2"), false)
        .await?;
    feed_pub.publish_feed(&job_id, Vec::new(), true).await?;
    assert_never_retried(app_module, &job_id).await?;

    let worker_handle = start_test_worker(app_module.clone()).await?;
    let items = collect_enqueued_output(enqueue_task).await?;
    worker_handle.shutdown().await;

    let text = data_text(&items);
    assert!(text.contains("early1"), "Got: {text}");
    assert!(text.contains("early2"), "Got: {text}");
    assert!(
        feed_pub
            .publish_feed(&job_id, encode_hello_args("late"), false)
            .await
            .is_err(),
        "input after the job ended must be rejected"
    );
    Ok(())
}

/// COMMAND `run_with_client` through the worker, for both runner pool kinds.
/// The input arrives after a pause longer than the job timeout, which bounds
/// the gap between outputs of other streaming methods but must not cut off a
/// session waiting for input.
async fn sub_test_command_run_with_client(app_module: &Arc<app::module::AppModule>) -> Result<()> {
    use jobworkerp_base::codec::{ProstMessageCodec, UseProstCodec};
    use jobworkerp_runner::jobworkerp::runner::{
        CommandSessionArgs, CommandStreamResult, command_stream_result,
    };
    use prost::Message;
    use proto::jobworkerp::data::{RunnerId, RunnerType};

    const JOB_TIMEOUT_MS: u64 = 600;
    for use_static in [false, true] {
        let job_app = &app_module.job_app;
        let worker_id = app_module
            .worker_app
            .create(&WorkerData {
                name: format!(
                    "command_run_with_client_{use_static}_{}",
                    job_app.generate_job_id()?.value
                ),
                runner_id: Some(RunnerId {
                    value: RunnerType::Command as i64,
                }),
                // Workers created before COMMAND had settings keep empty ones.
                runner_settings: Vec::new(),
                use_static,
                response_type: ResponseType::Direct as i32,
                ..Default::default()
            })
            .await?;
        // Each worker is removed even when the check fails, so that later
        // sub-tests sharing this app do not see it.
        let checked: Result<()> = async {
            let worker = app_module
                .worker_app
                .find(&worker_id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("worker not found"))?;
            let job_id = job_app.generate_job_id()?;
            let args = ProstMessageCodec::serialize_message(&CommandSessionArgs {
                command: "cat".to_string(),
                ..Default::default()
            })?;
            let (_, result) = job_app
                .enqueue_job_with_client_stream(
                    Arc::new(HashMap::new()),
                    worker,
                    args,
                    None,
                    0,
                    0,
                    JOB_TIMEOUT_MS,
                    job_id,
                    Some("run_with_client".to_string()),
                    None,
                )
                .await?;
            let (result, stream) = result.into_parts();
            tokio::spawn(result);
            let stream = stream
                .ok_or_else(|| anyhow::anyhow!("a Direct streaming job returns its stream"))?;

            wait_until_running(app_module, &job_id).await?;
            tokio::time::sleep(Duration::from_millis(JOB_TIMEOUT_MS + 300)).await;
            let feed_pub = app_module.feed_publisher.clone();
            feed_pub
                .publish_feed(&job_id, b"hello\n".to_vec(), false)
                .await?;
            feed_pub.publish_feed(&job_id, Vec::new(), true).await?;

            let items: Vec<_> = tokio::time::timeout(Duration::from_secs(30), stream.collect())
                .await
                .map_err(|_| anyhow::anyhow!("use_static={use_static}: session did not end"))?;
            let mut text = String::new();
            let mut exit_code = None;
            let mut end_error = None;
            for item in items {
                match item.item {
                    Some(result_output_item::Item::Data(bytes)) => {
                        match CommandStreamResult::decode(bytes.as_slice())?.result {
                            Some(command_stream_result::Result::Output(output)) => {
                                text.push_str(&String::from_utf8_lossy(&output.data))
                            }
                            Some(command_stream_result::Result::Exit(exit)) => {
                                exit_code = exit.exit_code
                            }
                            None => {}
                        }
                    }
                    Some(result_output_item::Item::End(trailer)) => end_error = Some(trailer.error),
                    _ => {}
                }
            }
            anyhow::ensure!(text.contains("hello"), "use_static={use_static}: {text:?}");
            anyhow::ensure!(
                exit_code == Some(0),
                "use_static={use_static}: {exit_code:?}"
            );
            anyhow::ensure!(
                end_error == Some(None),
                "use_static={use_static}: the session must end normally: {end_error:?}"
            );
            Ok(())
        }
        .await;
        let _ = app_module.worker_app.delete(&worker_id).await;
        checked?;
    }
    Ok(())
}

#[test]
fn test_client_stream_standalone_e2e() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        let app_module = Arc::new(app::module::test::create_rdb_chan_test_app(false, false).await?);
        load_hello_plugin(&app_module).await;
        let runner_id = find_or_create_hello_runner_id(&app_module).await?;
        sub_test_internal_paths_reject_client_stream_methods(&app_module, &runner_id).await?;
        sub_test_standalone_input_sent_before_the_worker_starts(&app_module, &runner_id).await?;
        let worker_handle = start_test_worker(app_module.clone()).await?;
        let result = sub_test_command_run_with_client(&app_module).await;
        worker_handle.shutdown().await;
        result
    })
}

// ---------------------------------------------------------------------------
// Single test entry point — starts one worker, runs all sub-tests, shuts down.
// ---------------------------------------------------------------------------

/// Unified E2E test that shares a single start_test_worker invocation
/// across all client-stream sub-tests.
#[test]
fn test_client_stream_e2e() -> Result<()> {
    TEST_RUNTIME.block_on(async {
        // command_utils::util::tracing::tracing_init_test(tracing::Level::DEBUG);

        let app_module = Arc::new(app::module::test::create_hybrid_test_app().await?);
        load_hello_plugin(&app_module).await;
        let runner_id = find_or_create_hello_runner_id(&app_module).await?;
        sub_test_internal_paths_reject_client_stream_methods(&app_module, &runner_id).await?;
        let (worker_handle, queue_before, queue_while_gated, gated_items) =
            sub_test_stream_subscription_precedes_enqueue(&app_module, &runner_id).await?;

        // Run all sub-tests sequentially, sharing the same worker.
        sub_test_normal_flow(&app_module, &runner_id).await?;
        sub_test_empty_feed(&app_module, &runner_id).await?;
        sub_test_unconsumed_input_is_deleted_when_the_job_ends(&app_module, &runner_id).await?;
        sub_test_require_check_error(&app_module, &runner_id).await?;
        sub_test_command_run_with_client(&app_module).await?;

        worker_handle.shutdown().await;

        assert_eq!(
            queue_while_gated, queue_before,
            "A Direct streaming job must not be visible in Redis before its stream subscription is active"
        );
        let gated_text = data_text(&gated_items);
        assert!(gated_text.contains("Hello World! "), "Got: {gated_text}");
        assert!(gated_text.contains("chunk1"), "Got: {gated_text}");
        assert!(gated_text.contains("chunk2"), "Got: {gated_text}");
        assert!(
            gated_text.find("Hello World! ") < gated_text.find("chunk1")
                && gated_text.find("chunk1") < gated_text.find("chunk2"),
            "Stream data should preserve greeting/feed order. Got: {gated_text}"
        );
        let end_count = gated_items
            .iter()
            .filter(|item| matches!(&item.item, Some(result_output_item::Item::End(_))))
            .count();
        assert_eq!(end_count, 1, "Should have exactly one End trailer");
        Ok(())
    })
}
