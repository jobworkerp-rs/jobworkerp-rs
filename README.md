# jobworkerp-rs

> **Full documentation**: [https://jobworkerp-rs.github.io/jobworkerp-rs/](https://jobworkerp-rs.github.io/jobworkerp-rs/)

[Japanese ver.](README_ja.md)

## Overview

jobworkerp-rs is a scalable job worker system implemented in Rust.
The job worker system is used to process CPU-intensive and I/O-intensive tasks asynchronously.
Using gRPC, you can define [Workers](proto/protobuf/jobworkerp/service/worker.proto), register [Jobs](proto/protobuf/jobworkerp/service/job.proto) for task execution, and retrieve execution results.
Processing capabilities can be extended through plugins.
It also provides [Open Workflow](https://open-workflow-specification.org/)-based workflow execution with LLM integration and streaming support, MCP proxy for using external MCP server tools as Runners, and an MCP server mode that exposes Workers as MCP tools to external LLM applications.

## Architecture Overview

jobworkerp-rs consists of the following main components:

- **gRPC Frontend**: An interface that accepts requests from clients and handles job registration/retrieval
- **[Agent Server](agent-server/README.md)**: A separately started HTTP/JSON and SSE service for chat orchestration, Skills, approvals, and Worker tools. It calls the gRPC frontend rather than replacing its existing FunctionSet APIs.
- **Worker**: The component that performs the actual job processing, configurable with multiple channels and parallelism settings
- **Storage**: A combination of Redis (for immediate jobs) and RDB (MySQL/SQLite, for scheduled/periodic jobs)

```mermaid
graph TB
    Client[Client] --gRPC/gRPC-Web--> Frontend[gRPC Frontend]
    Client --HTTP/SSE--> AgentServer[Agent Server]
    AgentServer --gRPC--> Frontend
    Frontend --Job registration--> Storage[(Storage layer)]
    Storage --Job retrieval--> Worker[Worker]
    Worker --Result storage--> Storage
    Frontend --Result retrieval--> Storage

    subgraph "Storage layer"
    Redis[(Redis/mpsc chan<br>Immediate jobs)]
    RDB[(RDB<br>MySQL/SQLite<br>Periodic/Scheduled/Backup jobs)]
    end

    Storage --- Redis
    Storage --- RDB

    subgraph "Worker processing"
    Worker --> Runner1[Runner<br>COMMAND]
    Worker --> Runner2[Runner<br>HTTP_REQUEST]
    Worker --> Runner3[Runner<br>Other built-in Runners]
    Worker --> RunnerP[Plugin Runner<br>Custom extensions]
    end
```

### Main Features

#### Job Management Features
- Storage options for job queues: Choose between Redis and RDB (MySQL or SQLite) based on requirements
- Retry functionality for failed jobs: Configure retry count and intervals (Exponential backoff and others)
- Scheduled execution at specific times

#### Result Retrieval and Notification
- Two methods for retrieving job execution results: Direct retrieval (DIRECT), No result retrieval (NONE)
- Real-time result notification (broadcast_results): Result distribution to multiple clients, streaming retrieval (See [streaming.md](manual/en/src/streaming.md) for details)

#### Execution Environment and Scalability
- Job execution channel configuration with parallel execution settings per channel
  - For example, you can set GPU channel to execute with parallelism of 1, while normal channel executes with parallelism of 4
  - Each worker server can process jobs with specified channels and parallelism, allowing adjustment of job execution servers and parallelism

#### Extensibility
- Extensible job execution content (Runner) through plugins
- Model Context Protocol (MCP) proxy functionality: Access LLMs and various tools provided by MCP servers through Runners
- LLM integration: Text generation and chat with tool calling support (See [llm.md](manual/en/src/llm.md) for details)
- Workflow functionality: Execute multiple jobs in coordination (See [workflow.md](manual/en/src/workflow.md) for details)

## Install

Prebuilt binaries are attached to each [GitHub Release](https://github.com/jobworkerp-rs/jobworkerp-rs/releases).
They use SQLite (the standalone setup); for MySQL, build with `--features mysql`
or use the container images.

| Asset | Requirements |
|---|---|
| `jobworkerp-x86_64-unknown-linux-gnu.tar.gz` | Linux on x86_64 with glibc 2.39 or later and libstdc++ from GCC 14 or later (e.g. Ubuntu 24.04, Debian 13, RHEL 10). |
| `jobworkerp-aarch64-unknown-linux-gnu.tar.gz` | Linux on aarch64, with the same requirements. |
| `jobworkerp-aarch64-apple-darwin.tar.gz` | macOS 11 or later on Apple Silicon. |

The Linux binaries link the system glibc dynamically because the PLUGIN runner
loads plugins with `dlopen`; build plugins against the same or an older glibc.
On older distributions, use the container images or build from source.

Each archive contains the binaries (`all-in-one`, `worker`, `grpc-front`,
`mcp-http`, `mcp-stdio`, `ag-ui-http`, `ag-ui-http-async`, `agent-server`), `LICENSE-MIT`,
`LICENSE-APACHE`, `THIRD-PARTY-LICENSES.txt`, the READMEs, and `dot.env` as a
configuration example. Verify the download with `SHA256SUMS` from the same
release, and optionally verify its build provenance with the GitHub CLI:

```text
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify jobworkerp-<target>.tar.gz --repo jobworkerp-rs/jobworkerp-rs
tar -xzf jobworkerp-<target>.tar.gz
jobworkerp-<target>/all-in-one --version
```

On macOS, check the asset you downloaded with `shasum`:

```text
grep ' jobworkerp-aarch64-apple-darwin.tar.gz$' SHA256SUMS | shasum -a 256 -c
```

The macOS binaries are ad-hoc signed and not notarized. If a browser download
is blocked by Gatekeeper, download it with `curl` or remove the quarantine
attribute with `xattr -d com.apple.quarantine`.

Copy `dot.env` to `.env` next to where you run the binaries and adjust it.

## Command Examples

### Build and Launch

```shell
# fetch the submodules (both cargo and the Docker images need them)
$ git submodule update --init --recursive

# prepare .env file
$ cp dot.env .env

# build release binaries (use mysql)
$ cargo build --release --features mysql

# build release binaries (use sqlite)
$ cargo build --release

# Run the all-in-one server by release binary
$ ./target/release/all-in-one

# Run gRPC front server and worker by release binary
$ ./target/release/worker &
$ ./target/release/grpc-front &

# Print the version of a binary (any of them accepts --version)
$ ./target/release/all-in-one --version
```

#### Launch Example Using Docker Image

```shell
# Launch with docker-compose
$ docker-compose up

# Launch with scalable configuration (for production)
$ docker-compose -f docker-compose-scalable.yml up --scale worker=3

# Add Agent Server in its own container (see agent-server/README.md for the tokens)
$ docker-compose -f docker-compose-scalable.yml --profile agent up
```

#### Building Docker Image Locally

There are two Dockerfiles available for the all-in-one image:

| Dockerfile | Purpose | Description |
|------------|---------|-------------|
| `Dockerfile` | CI / Demo distribution | Requires a pre-built `./target/release/all-in-one` binary. For publishing images via GitHub Actions or environments with pre-built binaries. |
| `Dockerfile.full` | Local development / testing | Full multi-stage build. Builds both Rust binary and admin-ui inside Docker. No pre-built binary required. |

```shell
# Option 1: Using pre-built binary (Dockerfile)
# First build the Rust binary locally
$ cargo build --release
# Generate the third-party license listing the image ships
# (needs cargo-about: scripts/install-cargo-about.sh of
#  https://github.com/sutr-app/portable-binary-release, then set CARGO_ABOUT)
$ bash scripts/generate-third-party-licenses.sh THIRD-PARTY-LICENSES.txt
# Then build the Docker image
$ docker build -t jobworkerp-all-in-one .

# Option 2: Full build inside Docker (Dockerfile.full)
# No pre-built binary required - everything is built inside Docker
$ docker build -f Dockerfile.full -t jobworkerp-all-in-one .

# Run the container
# - Port 8080: Admin UI (nginx + MCP/AG-UI reverse proxy)
# - Port 9000: gRPC / gRPC-Web
# - Port 8000: MCP Server (direct access)
# - Port 8001: AG-UI Server (direct access)
# - docker.sock: Mount host Docker daemon (for DOCKER runner)
$ docker run -p 8080:8080 -p 9000:9000 -p 8000:8000 -p 8001:8001 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  jobworkerp-all-in-one
```

Set `AUTH_TOKEN` for deployments that expose gRPC. When `AUTH_TOKEN` is set, every business gRPC service (Worker, Runner, Job, JobResult, JobProcessingStatus, JobRestore, FunctionSet, Function, WorkerInstance, Plugin; read-only RPCs included) requires the metadata header `jobworkerp-auth: <AUTH_TOKEN>`; only the gRPC health check and server reflection are exempt. **Do not set `AUTH_TOKEN` when using the Admin UI**: the bundled Admin UI client does not yet send this header, so every call from it would fail with `Unauthenticated`. Leave `AUTH_TOKEN` unset until Admin UI support for the auth header is added.

**Port configuration:**

| Port | Service | Access URL |
|------|---------|------------|
| 8080 | Admin UI (nginx) | `http://localhost:8080` |
| 9000 | gRPC / gRPC-Web | `http://localhost:9000` |
| 8000 | MCP Server | `http://localhost:8000/mcp` |
| 8001 | AG-UI Server | `http://localhost:8001/ag-ui/run` |

Proxy access via nginx is also available: `http://localhost:8080/mcp`, `http://localhost:8080/ag-ui/`

The Admin UI calls gRPC-Web on port 9000, which is a different origin, so the image sets `GRPC_WEB_ALLOWED_ORIGINS=http://localhost:8080`. If you open the Admin UI through another host name or port, set `GRPC_WEB_ALLOWED_ORIGINS` to that origin (e.g. `-e GRPC_WEB_ALLOWED_ORIGINS=http://myhost:8080`). See [gRPC-Web API](manual/en/src/grpc-web-api.md) for details.

> **Note**: `Dockerfile.full` takes longer to build but is convenient for local development and testing as it doesn't require a local Rust toolchain.

### Execution Examples Using jobworkerp-client

Using [jobworkerp-client](https://github.com/jobworkerp-rs/jobworkerp-client-rs), you can create/retrieve workers, enqueue jobs, and get processing results as follows:

(If you don't need to encode/decode worker.runner_settings, job.job_arg, and job_result.output, you can also execute using grpcurl. Reference: [proto files](proto/protobuf/jobworkerp/service/))

#### Setup

```shell
# clone
$ git clone https://github.com/jobworkerp-rs/jobworkerp-client-rs
$ cd jobworkerp-client-rs

# build
$ cargo build --release

# run (show help)
$ ./target/release/jobworkerp-client

# list runner (need launching jobworkerp-rs in localhost:9000(default))
$ ./target/release/jobworkerp-client runner list
```

#### Normal Job Execution (Direct Result Retrieval)

```shell
# create worker (specify runner id from runner list)
1. $ ./target/release/jobworkerp-client worker create --name "ExampleRequest" --description "" --runner-id 2 --settings '{"base_url":"https://www.example.com/search"}' --response-type DIRECT

# enqueue job
# specify worker_id value or worker name created by `worker create` (command 1. response)
2-1. $ ./target/release/jobworkerp-client job enqueue --worker 1 --args '{"headers":[],"method":"GET","path":"/search","queries":[{"key":"q","value":"test"}]}'
2-2. $ ./target/release/jobworkerp-client job enqueue --worker "ExampleRequest" --args '{"headers":[],"method":"GET","path":"/search","queries":[{"key":"q","value":"test"}]}'
```

#### Real-time Result Notification Job

```shell
# create shell command `sleep` worker (must specify store_success and store_failure to be true)
1. $ ./target/release/jobworkerp-client worker create --name "SleepWorker" --description "" --runner-id 1 --settings '' --response-type NO_RESULT --broadcast-results --store-success --store-failure

# enqueue job
# sleep 60 seconds
2. $ ./target/release/jobworkerp-client job enqueue --worker 'SleepWorker' --args '{"command":"sleep","args":["60"]}'

# listen job (long polling with grpc)
# specify job_id created by `job enqueue` (command 2. response)
3. $ ./target/release/jobworkerp-client job-result listen --job-id <got job id above> --timeout 70000 --worker 'SleepWorker'
# (The response is returned as soon as the result is available, to all clients to listen. You can request repeatedly)
```

#### Periodic Job Execution

```shell
# create periodic worker (repeat per 3 seconds)
1. $ ./target/release/jobworkerp-client worker create --name "PeriodicEchoWorker" --description "" --runner-id 1 --settings '' --periodic 3000 --response-type NO_RESULT --store-success --store-failure --broadcast-results

# enqueue job (echo Hello World !)
# start job at [epoch second] % 3 == 1, per 3 seconds by run_after_time (epoch milliseconds) (see info log of jobworkerp all-in-one execution)
# (If run_after_time is not specified, the command is executed repeatedly based on enqueue_time)
2. $ ./target/release/jobworkerp-client job enqueue --worker 'PeriodicEchoWorker' --args '{"command":"echo","args":["Hello", "World", "!"]}' --run-after-time 1000

# listen by worker (stream)
 ./target/release/jobworkerp-client job-result listen-by-worker --worker 'PeriodicEchoWorker'

# stop periodic job
# specify job_id created by `job enqueue` (command 2. response)
3. $ ./target/release/jobworkerp-client job delete --id <got job id above>
```

## Detailed Features of jobworkerp-worker

### Built-in Functions of worker.runner_id

The following features are built into the runner definition.
Each feature requires setting necessary values in protobuf format for worker.runner_settings and job.args. The protobuf definitions can be obtained from runner.runner_settings_proto and runner.job_arg_proto.

| Runner ID | Name | Description | Settings |
|----------|------|-------------|---------|
| COMMAND | Command execution | Executes shell commands | worker.runner_settings: command name, job.args: argument array |
| PYTHON_COMMAND | Python execution | Executes Python scripts using uv | worker.runner_settings: uv environment settings, job.args: python script, input, etc. |
| HTTP_REQUEST | HTTP requests | HTTP communication using reqwest | worker.runner_settings: base URL, job.args: headers, method, body, path, etc. |
| GRPC | gRPC communication (multi-method) | gRPC unary/streaming requests | worker.runner_settings: URL+connection settings, job.args: method, request, metadata |
| DOCKER | Docker container execution | Equivalent to docker run | worker.runner_settings: FromImage/Tag, job.args: Image/Cmd, etc. |
| LLM | LLM execution (multi-method) | Uses various LLMs via external servers | See [llm.md](manual/en/src/llm.md) for details |
| WORKFLOW | Workflow execution (multi-method) | Executes multiple jobs in defined order | See [workflow.md](manual/en/src/workflow.md) for details |

### Job Queue Types

Environment variable `STORAGE_TYPE`

- Standalone: Immediate jobs use memory (mpsc, mpmc channel), while scheduled jobs are stored in RDB (sqlite, mysql). Only supports single instance execution
- Scalable: Immediate jobs use Redis, while scheduled jobs are stored in RDB (sqlite, mysql). This allows multiple grpc-front and worker instances to be configured
  - Must be built with `--features mysql` when building with cargo

worker.queue_type

- NORMAL: Immediate execution jobs (regular jobs without time specification) are stored in channel (redis), while periodic and scheduled jobs are stored in db
- WITH_BACKUP: Immediate execution jobs are stored in both channel and RDB (can restore jobs from RDB during failures)
- DB_ONLY: Immediate execution jobs are also stored only in RDB (may result in slower execution)

### Result Storage (worker.store_success, worker.store_failure)

- Execution results are saved to RDB (job_result table) on success/failure based on worker.store_success and worker.store_failure settings
- For streaming jobs, the stored result is settled after the stream ends: if the stream's End reports an error (`Trailer.error`), the result is stored as a failure (or removed when only successes are stored)
- Results can be referenced after execution using [JobResultService](proto/protobuf/jobworkerp/service/job_result.proto)

### Result Retrieval Methods (worker.response_type)

There are two methods for retrieving results via worker.response_type:

- No result retrieval (NO_RESULT): (Default value) Returns Job ID in response. If results are stored, they can be retrieved after job completion using [JobResultService/FindListByJobId](proto/protobuf/jobworkerp/service/job_result.proto)
- Direct retrieval (DIRECT): Waits for execution completion in the enqueue request and returns results directly in the response (If results are not stored, only the requesting client can obtain results)

Additionally, when worker.broadcast_results is enabled:

- Immediate result notification: After enqueue, results can be retrieved immediately after execution completion using the Listen feature of [job_result](proto/protobuf/jobworkerp/service/job_result.proto) service (Long polling method)
  - Multiple clients can Listen and receive the same results (delivered via Redis pubsub)
  - See the "listen result after request" example in the "Execution Examples Using jobworkerp-client" section
- You can continuously receive execution results from a specific worker as a stream (JobResultService.ListenByWorker)

### MCP Proxy Functionality

Model Context Protocol (MCP) is a standard communication protocol between LLM applications and tools. jobworkerp-rs's MCP proxy functionality enables you to:

- Execute MCP tools (LLMs, time information retrieval, web page fetching, etc.) provided by various MCP servers as Runners
- Run MCP tools as asynchronous jobs and retrieve their results
- Configure multiple MCP servers and combine different tools

#### MCP Server Configuration

MCP server configurations are defined in a TOML file. Here's an example configuration:

```toml
[[server]]
name = "time"
description = "timezone"
protocol = "stdio"
command = "uvx"
args = ["mcp-server-time", "--local-timezone=Asia/Tokyo"]

[[server]]
name = "fetch"
description = "fetch web page as markdown from web"
protocol = "stdio"
command = "uvx"
args = ["mcp-server-fetch"]

# SSE protocol example
#[[server]]
#name = "test-server"
#protocol = "sse"
#url = "http://localhost:8080"
```

Place the configuration file at the path specified by the `MCP_CONFIG` environment variable. If the environment variable is not set, the default path `mcp-settings.toml` will be used.

#### MCP Proxy Usage Examples

1. Prepare an MCP server configuration file
2. When creating a worker, specify the numeric ID of the specific MCP server as runner_id (you can check available MCP servers using the `jobworkerp-client runner list` command)
3. When enqueueing a job, select the tool with `--using` (gRPC: `JobRequest.using`; may be omitted only for single-tool servers) and pass the tool's own arguments as JSON

```shell
# First, check the available runner-id
$ ./target/release/jobworkerp-client runner list
# Identify the specific MCP server's ID here (e.g., 3 for "time" server)

# Create a worker that uses an MCP server (e.g., time information retrieval)
# Specify the MCP server's ID number confirmed above for runner-id
$ ./target/release/jobworkerp-client worker create --name "TimeInfo" --description "" --runner-id <runner id> --response-type DIRECT --settings '' --use-static

# Execute a job to retrieve current time information
$ ./target/release/jobworkerp-client job enqueue --worker "TimeInfo" --using get_current_time --args '{"timezone":"Asia/Tokyo"}'

# Web page fetching example
$ ./target/release/jobworkerp-client worker create --name "WebFetch" --description "" --response-type DIRECT --settings '' --runner-id <runner id>
$ ./target/release/jobworkerp-client job enqueue --worker "WebFetch" --using fetch --args '{"url":"https://example.com"}'
```

Responses from the MCP server can be retrieved as job results and processed directly or asynchronously according to the response_type setting.

> **Note**: Runners that take time to initialize, such as PYTHON_COMMAND or MCP server tools (stdio), can be reused without reinitializing the MCP server process for each tool execution by setting the `use_static` option to `true` when creating a worker. This increases memory usage but improves execution speed.

For detailed MCP protocol specifications, refer to the [official documentation](https://modelcontextprotocol.io/).
For information about the MCP server samples used above, refer to the [official documentation](https://github.com/modelcontextprotocol/servers).

## Other Details

### Worker Definition

- **run_after_time**: Specifies the execution time of the job (epoch time)
- **timeout**: Timeout duration
- **worker.periodic_interval**: Interval for periodic job execution (must be greater than 1)
- **worker.retry_policy**: Retry policy for job execution failures (RetryType: CONSTANT, LINEAR, EXPONENTIAL), maximum retries (max_retry), maximum interval (max_interval), etc.
- **worker.next_workers**: Executes another worker after job completion using the result as arguments (Specify worker.id as a comma-separated list)
  - The specified worker must be able to process the result value directly as job_arg
- **worker.use_static**: Allows static allocation of runner processes for parallelism (pooling runners without initializing them each time)
- **worker.broadcast_results**: Enables real-time notification of job execution results (true/false)
  - Multiple clients can simultaneously retrieve results (uses Redis pubsub)

### RDB Definition

Database schema:
- [MySQL schema (completed reference)](infra/sql/mysql/schema.sql)
- [SQLite schema (reference)](infra/sql/sqlite/schema.sql)

SQLite is migrated automatically from `infra/sql/migrations/sqlite` when the
application starts. The reference schema is for inspection only; do not apply
`schema.sql` manually for SQLite. MySQL is migrated manually; existing MySQL
databases with the pre-recovery schema must apply subsequent files in
`infra/sql/migrations/mysql` in order. See [the migration procedure](infra/sql/migrations/README.md)
before upgrading an existing database.

(The runner table contains fixed records as built-in features)

### Environment Variables

(Refer to the [dot.env](dot.env) file for specific examples)

| Category | Environment Variable Name | Description | Default Value |
|---------|----------------------------|-------------|---------------|
| **Runner Execution Settings** | PLUGINS_RUNNER_DIR | Directory for storing plugins | ./ |
| | DOCKER_GID | Docker group ID (for DockerRunner) | - |
| **Job Queue Settings** | WORKER_DEFAULT_CONCURRENCY | Default channel concurrency (`0` disables the default channel) | Number of CPU cores |
| | WORKER_DEFAULT_CHANNEL_DISABLED | Explicitly disable the default channel (takes precedence over concurrency) | false |
| | WORKER_CHANNELS | Names of additional job queue channels (comma-separated) | - |
| | WORKER_CHANNEL_CONCURRENCIES | Concurrency of additional job queue channels (comma-separated) | - |
| **Log Settings** | LOG_LEVEL | Log level (trace, debug, info, warn, error) | info |
| | LOG_FILE_DIR | Directory for log output | - |
| | LOG_USE_JSON | Whether to output logs in JSON format (boolean) | false |
| | LOG_USE_STDOUT | Whether to output logs to stdout (boolean) | true |
| | OTLP_ADDR | Retrieve request metrics using otlp | - |
| **Storage Settings** | STORAGE_TYPE | Standalone: Single instance, Scalable: Multiple instances | Standalone |
| | JOB_QUEUE_EXPIRE_JOB_RESULT_SECONDS | Retention time for completed results when `worker.broadcast_results=true`; it does not limit active result streams or Direct response waits | 3600 |
| | JOB_QUEUE_FETCH_INTERVAL | Interval for periodic fetch of jobs stored in RDB | 1000 |
| | JOB_QUEUE_FEED_RETENTION_SECONDS | Retention (seconds) of client streaming input sent before the runner starts, counted from the last send. 0 uses the default; capped at 31536000 (one year). See the streaming chapter of the manual for details | 3600 |
| | STORAGE_RESTORE_AT_STARTUP | Flag for restoring jobs after crashes | false |
| **gRPC Settings** | GRPC_ADDR | gRPC server address:port | 0.0.0.0:9000 |
| | USE_GRPC_WEB | Whether to use gRPC web on the gRPC server (boolean) | false |
| | GRPC_WEB_ALLOWED_ORIGINS | Comma-separated origins allowed to call gRPC-Web from browsers (CORS). `*` allows every origin (development only). Unset allows no cross-origin access. Only used when USE_GRPC_WEB is true | (unset) |
| | AUTH_TOKEN | Token required by all gRPC services except health/reflection via `jobworkerp-auth` metadata when set | - |
| **MCP Settings** | MCP_CONFIG | Path to MCP server configuration file | mcp-settings.toml |
| **Worker Instance Settings** | WORKER_INSTANCE_ENABLED | Enable/disable worker instance registration | true |
| | WORKER_INSTANCE_HEARTBEAT_INTERVAL_SEC | Heartbeat interval | 30 |
| | WORKER_INSTANCE_TIMEOUT_SEC | Inactive timeout (Scalable only) | 90 |
| | WORKER_INSTANCE_RDB_STATUS_RECOVERY_ENABLED | Enable best-effort RDB status-index recovery; enable on grpc-front and every worker instance | false |
| | WORKER_INSTANCE_RDB_STATUS_RECOVERY_EXECUTION_COMPLETION_RESERVE_SEC | Grace period after a timed runner expires before recovery | 5 |
| | WORKER_INSTANCE_RDB_STATUS_RECOVERY_UNBOUNDED_EXECUTION_TIMEOUT_SEC | Maximum additional wait after instance expiry before recovering an unlimited runner | 86400 |

## About Plugins

### Plugin Development

- Implement the [Runner trait](infra/src/infra/runner/plugins.rs) as a dylib
  - Place it in the directory specified by the `PLUGINS_RUNNER_DIR` environment variable to register it as a runner
  - Or send a V2 plugin to a running server through `PluginService` (opt-in): see [Installing Plugins over gRPC](manual/en/src/plugin-install.md)
  - Example implementation: [HelloPlugin](plugins/hello_runner/src/lib.rs)

### About Error Codes

TBD

## Operational Notes

- For periodic job execution, the periodic interval (in milliseconds) specified in `.env` must not be shorter than JOB_QUEUE_FETCH_INTERVAL (interval for periodic job fetch queries to RDB)
  - For time-specified jobs, prefetching from RDB ensures execution at the specified time even if there is a delay between fetch and execution
- Workers terminate gracefully upon receiving a SIGINT (Ctrl + c) signal, waiting for ongoing job execution to complete
- IDs (e.g., job IDs) use snowflake, with machine IDs derived from the 10-bit host part of each host's IPv4 address. Avoid using subnets with host parts exceeding 10 bits or instances with identical host parts across different subnets, as this may result in duplicate job IDs.
- When executing worker.type = DOCKER on k8s environments, Docker Outside Of Docker or Docker in Docker settings are required (untested)
- If a panic occurs within the runner plugin's processing, the worker process itself will crash. It is recommended to operate workers with fault-tolerant systems such as supervisord or Kubernetes deployment. (Applying C-unwind is a future consideration)

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in this work by you, as defined in the Apache-2.0 license, shall
be dual licensed as above, without any additional terms or conditions.
