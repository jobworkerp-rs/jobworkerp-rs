# Configuration

## Worker/Job Definition

- **job.run_after_time**: Specifies the execution time of the job (epoch time)
- **job.timeout**: Timeout duration
- **worker.periodic_interval**: Interval for periodic job execution (must be greater than 1)
- **worker.retry_policy**: Retry policy for job execution failures (RetryType: CONSTANT, LINEAR, EXPONENTIAL), maximum retries (max_retry), maximum interval (max_interval), etc.
- **worker.use_static**: Allows static allocation of runner processes for parallelism (pooling runners without initializing them each time)
- **worker.broadcast_results**: Enables real-time notification of job execution results (true/false)
  - Multiple clients can simultaneously retrieve results (uses Redis pubsub)

## RDB Definition

Database schema:
- [MySQL schema (completed reference)](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/mysql/schema.sql)
- [SQLite schema (reference)](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/sqlite/schema.sql)

SQLite migrations are applied automatically from `infra/sql/migrations/sqlite` at startup.
The linked `schema.sql` is the completed reference schema and must not be applied manually.
MySQL migrations are applied manually. Existing MySQL databases with the
pre-recovery schema must apply subsequent files in
`infra/sql/migrations/mysql` in order. See the [migration procedure](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/migrations/README.md)
before upgrading an existing database.

(The runner table contains fixed records as built-in features)

## Environment Variables

(Refer to the [dot.env](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/dot.env) file for specific examples)

| Category | Environment Variable Name | Description | Default Value |
|---------|----------------------------|-------------|---------------|
| **Runner Execution Settings** | PLUGINS_RUNNER_DIR | Directory for storing plugins | ./ |
| | DOCKER_GID | Docker group ID (for DockerRunner) | - |
| **Job Queue Settings** | WORKER_DEFAULT_CONCURRENCY | Default channel concurrency. Set to `0` to disable it | Number of CPU cores (`num_cpus::get()`). dot.env uses 8 as an example. |
| | WORKER_DEFAULT_CHANNEL_DISABLED | Explicitly disables the default channel. `true` takes precedence over concurrency and does not affect custom channels | false |
| | WORKER_CHANNELS | Names of additional job queue channels (comma-separated) | - |
| | WORKER_CHANNEL_CONCURRENCIES | Concurrency of additional job queue channels (comma-separated) | - |
| **Log Settings** | LOG_LEVEL | Log level (trace, debug, info, warn, error) | info |
| | LOG_FILE_DIR | Directory for log output | - |
| | LOG_USE_JSON | Whether to output logs in JSON format (boolean) | false |
| | LOG_USE_STDOUT | Whether to output logs to stdout (boolean) | true |
| | OTLP_ADDR | OpenTelemetry gRPC endpoint for distributed tracing and metrics | - (disabled when unset) |
| **Storage Settings** | STORAGE_TYPE | Standalone: Single instance, Scalable: Multiple instances | Standalone |
| | JOB_QUEUE_EXPIRE_JOB_RESULT_SECONDS | Retention time for completed results when `worker.broadcast_results=true`; it does not limit active result streams or Direct response waits | 86400 (dot.env recommends 3600) |
| | JOB_QUEUE_FETCH_INTERVAL | Interval for periodic fetch of jobs stored in RDB | 1000 |
| | JOB_QUEUE_FEED_RETENTION_SECONDS | Retention (seconds) of client streaming input. 0 uses the default; capped at 31536000 (one year). See the client streaming section of [Streaming](streaming.md) for details | 3600 |
| | STORAGE_RESTORE_AT_STARTUP | Flag for restoring jobs after crashes | false |
| **gRPC Settings** | GRPC_ADDR | gRPC server address:port | 0.0.0.0:9000 |
| | USE_GRPC_WEB | Whether to use gRPC web on the gRPC server (boolean). `PluginService` is never served over gRPC-Web | false |
| | GRPC_WEB_ALLOWED_ORIGINS | Comma-separated origins allowed to call gRPC-Web from browsers (CORS). `*` allows every origin (development only). Unset allows no cross-origin access. Only used when USE_GRPC_WEB is true | (unset) |
| | AUTH_TOKEN | Token required by all gRPC services except health/reflection via `jobworkerp-auth` metadata when set. Set it when `PLUGIN_INSTALL_ENABLED` is true | - |
| **Feature Flags** | MCP_ENABLED | Enable MCP server mode (all-in-one mode only) | false |
| | MCP_ADDR | MCP server bind address | 127.0.0.1:8000 |
| | AG_UI_ENABLED | Enable AG-UI server (all-in-one mode only) | false |
| | AG_UI_ADDR | AG-UI server bind address | 127.0.0.1:8001 |
| | AGENT_SERVER_ENABLED | Run Agent Server in the all-in-one process (all-in-one mode only; `true`/`1` or `false`/`0`, any other value stops startup). It reads the `AGENT_SERVER_*` settings of `agent-server/README.md`; without `AGENT_SERVER_GRPC_ENDPOINT` it connects to this process's gRPC server, sending `AUTH_TOKEN` unless `AGENT_SERVER_GRPC_AUTH_TOKEN` is set (with `AGENT_SERVER_GRPC_ENDPOINT` set, `AUTH_TOKEN` is never sent). When Agent Server or another service of the process fails, the whole process stops | false |
| **Job Status** | JOB_STATUS_RDB_INDEXING | Enable RDB indexing for job status (allows querying) | false |
| | JOB_STATUS_CLEANUP_INTERVAL_HOURS | Cleanup task interval (hours) | 1 |
| | JOB_STATUS_RETENTION_HOURS | Retention period for deleted records (hours) | 24 |
| **MCP Settings** | MCP_CONFIG | Path to MCP server configuration file | mcp-settings.toml |
| **Worker Instance Settings** | WORKER_INSTANCE_ENABLED | Enable/disable worker instance registration | true |
| | WORKER_INSTANCE_HEARTBEAT_INTERVAL_SEC | Heartbeat interval | 30 |
| | WORKER_INSTANCE_TIMEOUT_SEC | Inactive timeout (Scalable only) | 90 |
| | WORKER_INSTANCE_CLEANUP_INTERVAL_SEC | Cleanup interval (seconds) | 300 |
| | WORKER_INSTANCE_LABELS | Labels reported with the host info, as `key=value` pairs separated by commas. The host info (OS, CPU, memory, GPU via `nvidia-smi`, disks, run user) is collected at registration and the host status (free memory, load, free disk space, running jobs) with each heartbeat; `WorkerInstanceService` returns both. For each GPU it reports the model, video memory, compute capability and driver version | (none) |
| **Conductor Registration** | CONDUCTOR_URL | gRPC URL of a jobworkerp-conductor to register this node with (grpc-front and all-in-one). Unset: no registration. The node registers on start, sends heartbeats, unregisters on shutdown, and keeps retrying while the conductor is down; a rejected join token stops it. Plain text: use it on a trusted network | (none) |
| | CONDUCTOR_JOIN_TOKEN / CONDUCTOR_JOIN_TOKEN_FILE | Join token shared with the conductor, as a value or a file holding it. Required with CONDUCTOR_URL; setting both is an error | (none) |
| | CONDUCTOR_NODE_NAME | Node name in the conductor. Required for scalable storage | hostname |
| | CONDUCTOR_NODE_URL | gRPC URL the conductor uses to reach this node. Required for scalable storage | `http://` + GRPC_ADDR (the detected LAN IPv4 when it listens on 0.0.0.0) |
| | CONDUCTOR_NODE_DESCRIPTION | Description sent with the registration | (none) |
| **Temporary Worker Settings** | TEMP_WORKER_REAP_INTERVAL_SEC | Interval (seconds) to remove temporary workers left behind by jobs that did not finish normally (e.g. a failed enqueue or a crashed worker process). 0 disables it. Runs in grpc-front, all-in-one, the MCP servers and the AG-UI servers. A temporary worker is removed when its job no longer exists, after max(interval, 300) seconds, or when its job has run past its timeout by max(interval, 300, WORKER_INSTANCE_TIMEOUT_SEC + 2 × WORKER_INSTANCE_CLEANUP_INTERVAL_SEC + 5) seconds; the latter does not apply to jobs with timeout 0 or streaming jobs | 600 |
| **Workflow Settings** | WORKFLOW_TASK_DEFAULT_TIMEOUT_SEC | Default timeout (seconds) for run/call tasks without their own `timeout`; used for both the task deadline and the child job timeout. Never applied to other task kinds | None (no limit). 0 also means no limit |
| | WORKFLOW_CHECKPOINT_EXPIRE_SEC | Checkpoint expiration (seconds) | None (no limit). dot.env uses 86400 as example |
| | WORKFLOW_CHECKPOINT_MAX_COUNT | Maximum checkpoint count | None (no limit). dot.env uses 100000 as example |
| | WORKFLOW_SKIP_SCHEMA_VALIDATION | Skip schema validation | false |
| | WORKFLOW_JQ_CACHE_MAX_BYTES | Upper bound (bytes) of the estimated memory held by the cache of compiled jq expressions. 0 disables the cache | 1/64 of available memory (the lower of the cgroup limit and physical memory), clamped to 16-256 MiB; 32 MiB if it cannot be determined |
| | WORKFLOW_LIQUID_CACHE_MAX_BYTES | Upper bound (bytes) of the estimated memory held by the cache of parsed Liquid templates. 0 disables the cache | 1/512 of available memory, clamped to 4-32 MiB; 8 MiB if it cannot be determined |
| | WORKFLOW_EXPRESSION_CACHE_TTI_SEC | Evict cached expressions not used for this many seconds. 0 disables idle expiry | 1800 |
| **Runner/Plugin Settings** | PLUGIN_LOAD_TIMEOUT_SECS | Plugin load timeout (seconds) | 10 |
| | MCP_CONNECTION_TIMEOUT_SECS | MCP connection timeout (seconds) | 15 |
| **Plugin Install Settings** | PLUGIN_INSTALL_ENABLED | Enables installing plugins over gRPC (`PluginService`; grpc-front and all-in-one, Standalone only). See [Installing Plugins over gRPC](plugin-install.md) before enabling it | false |
| | PLUGIN_INSTALL_DIR | Absolute path of a new, empty directory for the installed plugins, paired with one database. Every process that sets it refuses plugin runners inside it and leaves it out of the `PLUGINS_RUNNER_DIR` scan, even when installing is disabled | (none) |
| | PLUGIN_INSTALL_MAX_BYTES | Largest plugin file accepted (bytes) | 1073741824 (1 GiB) |

## Scalable status-format rollout

Job statuses in Redis `JOB_STATUS` use the `status:retried` format, which includes the retry count. It is incompatible with the integer format written by older versions, so old and new versions must not share the same Redis deployment.

Use the following sequence when rolling a Scalable deployment over to this format:

1. Stop accepting new jobs and drain both normal and delayed queues. Wait for running jobs to finish or be cancelled.
2. Stop every worker running the old version. Do not upgrade with unfinished jobs, including when `STORAGE_RESTORE_AT_STARTUP` is enabled.
3. After verifying that every job is complete or cancelled, delete the Redis `JOB_STATUS` hash. This permanently removes stored statuses, so never do this before draining has finished.
4. Deploy the new version to every instance, then resume job acceptance and workers.

For additional environment variables (database connections, Redis, cache, LLM API keys, etc.), see [Advanced Configuration](./configuration-advanced.md).
