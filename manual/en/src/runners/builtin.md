# Built-in Runners

The following features are built into the runner definition.
Each feature requires setting necessary values in protobuf format for worker.runner_settings and job.args. The protobuf definitions can be obtained from runner.data.runner_settings_proto. Per-method argument and result schemas can be obtained from runner.data.method_proto_map.

| Runner ID | Name | Description | Settings |
|----------|------|-------------|---------|
| COMMAND | Command execution (multi-method) | Starts an executable directly on the worker host (shell syntax is not interpreted); `run_with_client` runs it on an interactive terminal | worker.runner_settings: `default_stream_timeout_ms`, `env_options` (both optional), job.args: command name and argument array. worker.using: "run" (default) or "run_with_client" (see [COMMAND runner methods](#command-runner-methods)) |
| PYTHON_COMMAND | Python execution | Executes Python scripts using uv | worker.runner_settings: uv environment settings, job.args: python script, input, etc. |
| HTTP_REQUEST | HTTP requests | HTTP communication using reqwest | worker.runner_settings: base URL, job.args: headers, method, body, path, etc. |
| GRPC | gRPC communication (multi-method) | gRPC unary and server streaming requests | worker.runner_settings: host, port, TLS settings, default method/metadata/timeout/as_json/proto (all optional), etc., job.args: method, request, metadata, timeout, as_json, proto (all optional if set in settings). With proto, JSON/protobuf conversion works without reflection. worker.using: "unary" or "streaming" |
| DOCKER | Docker container execution (multi-method) | Equivalent to docker run; `run_stream` streams the output and `run_with_client` runs an interactive terminal | worker.runner_settings: FromImage/Tag, etc., job.args: Image/Cmd, etc. worker.using: "run" (default), "run_stream" or "run_with_client" (see [DOCKER runner methods](#docker-runner-methods)) |
| LLM | LLM execution (multi-method) | Uses various LLMs via external servers | See [LLM](../llm.md) for details |
| WORKFLOW | Workflow execution (multi-method) | Executes multiple jobs in defined order | See [Workflow](../workflow.md) for details |
| MCP_SERVER | MCP server tool execution | Executes MCP server tools | See [MCP Proxy](mcp-proxy.md) for details |
| FUNCTION_SET_SELECTOR | FunctionSet listing | Lists available FunctionSets with tool summaries for LLM tool selection | - |

## Failures in streaming execution

Streaming failures are returned in `Trailer.error` on the End. See [Streaming — Stream Error Contract](../streaming.md#stream-error-contract) for the rules and the list of codes. The main runners behave as follows.

| Runner | Failures that set `error` on the End | Returned as result data (no `error`) |
|---|---|---|
| COMMAND | Spawn failure, stdout/stderr not available, stdin write failure (`EXECUTION_FAILED`). Non-zero exit with `treat_nonzero_as_error=true` (`EXECUTION_FAILED`). Cancellation (`CANCELLED`). Exceeding `stream_timeout_ms` of `run_with_client` (`TIMEOUT`) | Non-zero exit with `treat_nonzero_as_error=false` |
| HTTP_REQUEST | Connection failure or a body cut off mid-transfer (`TRANSPORT_FAILED`). Invalid method / URL (`INVALID_ARGUMENT`). Cancellation (`CANCELLED`) | HTTP 4xx/5xx responses |
| GRPC | Cancellation (`CANCELLED`; the `grpc-status` metadata on the End is kept) | Non-OK status from the downstream service (`grpc-status` / `grpc-message` metadata) |
| LLM | Interrupted provider stream, or a stream that ends before the terminal result (`PROVIDER_STREAM_FAILED`). Cancellation (`CANCELLED`) | — |
| WORKFLOW | Workflow execution error (`EXECUTION_FAILED`, sent after the Faulted `WorkflowResult` Data) | Faulted / Cancelled results |
| MCP_SERVER | Tool call failure (`EXECUTION_FAILED`). Cancellation (`CANCELLED`) | Tool `is_error` |
| Plugin | Error from the plugin's `run_stream` (`EXECUTION_FAILED`). Cancellation (`CANCELLED`) | — |
| DOCKER (`run_stream` / `run_with_client`) | Non-zero exit with `treat_nonzero_as_error=true` (`EXECUTION_FAILED`, sent after the exit Data). Failure to remove the container after the exit (`EXECUTION_FAILED`). Cancellation (`CANCELLED`). Exceeding `stream_timeout_ms` (`TIMEOUT`) | Non-zero exit with `treat_nonzero_as_error=false` |

A stream idle timeout caused by the worker's `JobData.timeout` is reported as `TIMEOUT` for every runner. `run_with_client` (SANDBOX, DOCKER, COMMAND), which waits for client input, has no idle timeout.

## COMMAND runner methods

| Method (`using`) | Output | Arguments | Result |
|---|---|---|---|
| `run` (default) | Both non-streaming and streaming | `CommandArgs` | `CommandResult`. When streamed, it arrives line by line |
| `run_with_client` | Streaming only; runs only through `EnqueueWithClientStream` | `CommandSessionArgs` | `CommandStreamResult`. Output arrives as `output` items (`stream` is always `stdout`, `data` is the raw bytes) as soon as it is read, followed by an `exit` (`exitCode`, `executionTimeMs`, `startedAt`, `maxMemoryUsageKb`) and the End |

An unset or empty `using` runs `run`. A job naming a method that does not exist fails with an invalid-parameter error (it used to run `run`).

When `run` has no `stdin`, the command's standard input is `/dev/null`, so a command that reads it gets the end of input at once. (It used to inherit the worker's standard input.) The same holds for PYTHON_COMMAND scripts, which get their input as a file argument.

`run` starts the command in a new session. When the job is cancelled or times out, the processes the command started (including grandchildren) are stopped too: every process of the session gets SIGTERM, and those still running after a grace period get SIGKILL (5 seconds for a non-streaming cancel, 500ms when a streaming command is cancelled from outside). Cancelling while stdin is being written, and dropping the job's processing midway (such as abandoning a stream), stop them without a grace period. Nothing is stopped when the command finishes normally, so a command may start a daemon and exit.

- The command has no controlling terminal. A command that opens `/dev/tty` (such as an ssh or git credential prompt) fails at once instead of stopping until the timeout.
- A process that leaves the session itself (with `setsid` and the like) is not stopped.
- If a grandchild keeps standard output open, reading the output does not end when the command exits (as before).
- With the worker in the foreground of a terminal, Ctrl-C no longer reaches the command. The worker stops fetching new jobs and waits for the running command to finish. Stopping under k8s or systemd is unchanged.

### Environment of the started processes

The processes COMMAND starts inherit only this base set of the worker's environment variables, with both `run` and `run_with_client`. (They used to inherit every variable.)

`PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `LANG`, `LANGUAGE`, `LC_*`, `TZ`, `TMPDIR`, `TERM`, `XDG_RUNTIME_DIR`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, `SSL_CERT_FILE`, `SSL_CERT_DIR`

Other variables are given in `env_options` of `worker.runner_settings` (`CommandRunnerSettings`). Job args cannot give them. PYTHON_COMMAND uses the same `env_options` ([Environment of the script and uv](#environment-of-the-script-and-uv)).

| Field | Meaning |
|---|---|
| `env_options.inherit_names` | Names of further worker variables to inherit. A trailing `*` matches a prefix (for example `DOCKER_*`); `*` is allowed nowhere else |
| `env_options.vars` | Variables to set, over the inherited values. A `PATH` set here is also where the command is looked up |
| `env_options.inherit_all` | When `true`, every worker variable is inherited (the earlier behavior) |

```json
{
  "env_options": {
    "inherit_names": ["HTTP_PROXY", "DOCKER_*"],
    "vars": { "LANG": "C.UTF-8" }
  }
}
```

- Proxy variables (`HTTP_PROXY` and so on), `SSH_AUTH_SOCK` and `GIT_CONFIG_*` can carry credentials, so they are not in the base set. List them in `inherit_names` for commands that need them.
- `vars` is stored in the worker settings. Keep secrets in the worker's environment and list only their names in `inherit_names`.
- Settings with an empty name, a name that is `*` alone, a name containing `=` or NUL, or a value containing NUL are rejected on worker create and update (temporary workers included) with an invalid-parameter error. The jobs of workers already saved with such settings fail with the same error.
- `run_with_client` starts the process on its own terminal, so it does not inherit `TERM` from the base set. `TERM` is `xterm` unless `vars`, `inherit_names` or `inherit_all` gives it.
- In a workflow, `run.runner` takes the same `env_options` in `settings`. `run.shell` takes `environment` and `inheritEnvironmentNames` instead (see "Environment of `run.shell` / `run.script`" in [Differences from the Official Open Workflow Specification](../workflow.md#differences-from-the-official-open-workflow-specification)).
- This hides the worker's variables from the started processes; it does not protect the worker from callers it does not trust. Callers choose the command, and callers that run the runner directly (such as FunctionService with `runner_name`) choose the settings too. Files the worker's user can read (token files, `~/.docker/config.json`, `~/.git-credentials`, sockets under `XDG_RUNTIME_DIR` and so on) are not hidden.

### run_with_client (interactive terminal on the worker host)

`run_with_client` starts a process on a pseudo terminal (pty) on the worker host, writes the input (feeds) sent through `EnqueueWithClientStream` to its stdin and streams its output, so shells and REPLs can be driven interactively. It is used the same way as `run_with_client` of DOCKER and SANDBOX.

- The arguments are `CommandSessionArgs`. `command`, `args`, `working_dir`, `treat_nonzero_as_error`, `success_exit_codes` and `with_memory_monitoring` mean the same as in `CommandArgs`. There is no `stdin`: input is sent as feeds. `with_memory_monitoring` measures only the started process, not the processes it starts.
- On a terminal, stdout and stderr are merged, the input is echoed in the output and line ends become `\r\n`. Programs that detect a terminal write line by line, so prompts arrive while they wait for input. `TERM` is `xterm` unless the settings give it (see [Environment of the started processes](#environment-of-the-started-processes)).
- On the final feed, its data is written followed by two EOT bytes (`0x04`). An EOT at the start of a line ends the input of programs that read lines, such as shells and `cat`. The terminal itself is not closed. Programs in raw mode do not end on EOT: let them exit by themselves, or stop them by cancellation or `stream_timeout_ms`.
- Input goes through the terminal line discipline. In line-by-line input (canonical mode), a line without a newline is kept up to 4095 bytes and the rest is discarded. `0x03` sends SIGINT, `0x1a` SIGTSTP and `0x1c` SIGQUIT, and `0x7f` and similar bytes edit the line. To pass bytes unchanged, put the terminal in raw mode from the process (`stty raw`, for example).
- The initial terminal size is set by `tty_rows` and `tty_cols` (both, 1 to 65535). It is set when the terminal is created, so it applies from the first output of the process. Resizing during the session is not supported.
- Output stops while the process waits for input, so the gap limit of `JobData.timeout` does not apply. Limit the whole session with `stream_timeout_ms`, or `worker.runner_settings.default_stream_timeout_ms` when it is unset (milliseconds, positive; no limit when both are unset). Past the limit the process is stopped and the stream ends with `TIMEOUT`. Setting a limit is recommended so that abandoned sessions do not remain.
- When the started process exits, the output left on the terminal is read (for at most 2 seconds if output keeps coming) and the session ends. Processes left in the terminal session at that point, such as background jobs of a shell, are stopped as well. Cancellation, the time limit and a disconnected stream also stop every process of the session (SIGTERM, then SIGKILL after a short grace period). Processes that moved to another session, with `setsid` for example, are not stopped. Stopped processes whose parent has already exited are reaped by PID 1, so when the worker runs as PID 1 in a container, run it under an init (`docker run --init`, tini and so on); otherwise the stopped processes remain as zombies.
- On a static worker (`use_static=true`), a session holds one slot of the pool, so the number of concurrent sessions is at most the channel concurrency.
- `run_with_client` jobs are not retried. They cannot run through paths other than `EnqueueWithClientStream`, such as workflows and functions (LLM tool calls, MCP server tools), and they do not appear in tool lists; see [Streaming](../streaming.md).
- Stopping the worker does not wait for open sessions to end. If the worker process is killed (SIGKILL, for example), processes of a session may remain.

`worker.runner_settings` is `CommandRunnerSettings`. Its fields are `default_stream_timeout_ms` (used only by `run_with_client`) and the environment field `env_options` (see [Environment of the started processes](#environment-of-the-started-processes)), and everything may be omitted. Existing workers without settings keep working, but the processes they start inherit only the base set of environment variables. A worker whose settings cannot be read as `CommandRunnerSettings` is rejected on create and update with an invalid-parameter error, and its jobs fail; clear settings left in an older format. Settings with `default_stream_timeout_ms` of 0 are also rejected on create and update.

Security: `run_with_client` gives an interactive shell on the worker host with the privileges of the worker's user and the environment variables the settings pass on. The privileges are the same as with `run`, but any command can be run interactively one after another. Run COMMAND workers as a dedicated user or on a dedicated host, and restrict who can use them.

## DOCKER runner methods

| Method (`using`) | Output | Result |
|---|---|---|
| `run` (default) | Non-streaming | `DockerResult` (stdout / stderr returned at once) |
| `run_stream` | Streaming only (`EnqueueForStream`, etc.) | `DockerStreamResult`. Output arrives as `output` items (`stream` is `stdout` / `stderr`, `data` is the raw bytes) as soon as it is written, followed by an `exit` (`exitCode`, `executionTimeMs`, `containerId`, `startedAt`) and the End |
| `run_with_client` | Streaming only, and only through `EnqueueWithClientStream` | `DockerStreamResult` (same shape as `run_stream`). The process runs on a terminal, so stdout and stderr are merged and all arrive as `stdout` output |

`run_stream` output is not split into lines and need not be UTF-8. Calls that need one result, such as workflow `useStreaming: true`, LLM tool calls and MCP server tools, receive the whole stream collected into one `DockerStreamResult` whose `exit.stdout` / `exit.stderr` hold the whole output.

Time limits:

- With `run_stream`, `JobRequest.timeout` (`JobData.timeout`) limits the gap between outputs, as for other streaming executions. Set 0 (no limit) or a large enough value for commands that run long without output.
- The limit of the whole execution (`run_stream`, `run_with_client`) is `job.args.stream_timeout_ms`, or `worker.runner_settings.default_stream_timeout_ms` when unset (milliseconds, positive; no limit when both are unset). When it is exceeded the process is stopped and the stream ends with `TIMEOUT`. `stream_timeout_ms` is rejected for `run`. Settings with `default_stream_timeout_ms` of 0 are rejected on worker create and update with an invalid-parameter error.
- `timeout_sec` bounds Docker API calls; it is not an execution time limit.

Stopping:

- In run mode (`use_static=false`), cancellation, an exceeded time limit or a disconnected stream removes the job's own container.
- In exec mode (`use_static=true`), the Docker API cannot stop an exec process, so the resident container is killed and restarted before the next job (for both `run` and `run_stream`). The container ID and file system are kept, but the main process starts again and background processes left by earlier jobs stop as well. Jobs that finish normally never trigger a restart.
- If receiving the output from Docker fails partway (for example, the connection drops), the output is incomplete and the process may still be running, so the job fails and the process is stopped in the same way as above.

### run_with_client (interactive terminal)

`run_with_client` writes the input (feeds) sent through `EnqueueWithClientStream` to the stdin of a process started on a terminal (TTY), and streams its output, so a container can be used as an interactive terminal. Run mode starts a container of its own from the image in the arguments; exec mode runs an exec in the resident container.

- On a terminal, stdout and stderr are merged, the input is echoed in the output and line ends become `\r\n`.
- On the final feed, its data is written followed by two EOT bytes (`0x04`). An EOT at the start of a line ends the input of programs that read lines, such as shells and `cat`. Stdin itself is not closed, because Docker cuts the output off, without waiting for output still to come, once stdin is closed. Programs in raw mode, such as editors, do not end on EOT: let them exit by themselves, or stop them by cancellation or `stream_timeout_ms`.
- The initial terminal size is set by `job.args.tty_rows` and `tty_cols` (both, 1 to 65535), once, right after the process starts. Output written before that uses the default size. If the process has already exited, the size is not set and the job continues. Resizing during the session is not supported. They are rejected for the other methods.
- Output stops while the process waits for input, so the gap limit of `JobData.timeout` does not apply. Set an overall limit with `stream_timeout_ms` or `default_stream_timeout_ms` so that abandoned sessions do not remain.
- In exec mode (`use_static=true`), a session holds one slot of the static pool, so the number of concurrent sessions is at most the channel concurrency; further jobs wait for a free slot.
- `run_with_client` jobs are not retried, and they cannot run through paths other than `EnqueueWithClientStream`, such as workflows and functions (LLM tool calls, MCP server tools); see [Streaming](../streaming.md).
- Input goes through the terminal line discipline: in line-by-line input a line without a newline is kept up to 4095 bytes, and control bytes such as `0x03` send signals or edit the line (the same as `run_with_client` in [COMMAND runner methods](#command-runner-methods)).
- Limitation: output that begins with a byte from 0x00 to 0x02 (some control characters and binary data) is lost because of a limitation of the Docker client library, and the job fails.

Security: in run mode you get an interactive shell with the image, bind mounts (`volumes`), `network_mode` and `user` given in the arguments. In exec mode the image and mounts come from the worker settings, and the arguments can change only `user`, `env` and `working_dir`. The privileges are the same as with `run`, but any command can be run interactively one after another, so restrict who can use DOCKER workers.

Containers created by the DOCKER runner carry owner labels: `jobworkerp.runner=DOCKER`, `jobworkerp.mode` (`run` / `exec`) and `jobworkerp.process` (an ID per worker process). Run-mode containers also carry `jobworkerp.worker_id` and `jobworkerp.job_id`.

## DOCKER runner mounts and networks

These `job.args` fields decide what the container is connected to. All of them apply in run mode (`use_static=false`) and are ignored in exec mode.

| Field | Description |
|-------|-------------|
| `volumes` | Entries in the form `host:container[:mode]` become bind mounts; entries without `:` declare anonymous volumes. |
| `network_disabled` | When `true`, the container has no networking. |
| `network_mode` | Network to connect to, with the same values as `docker run --network`: a user-defined network name (e.g. a compose project's `<project>_default`), `bridge`, `host`, `none` or `container:<name\|id>`. Empty or unset keeps Docker's default network. Ignored when `network_disabled` is `true`. |

With a user-defined network in `network_mode`, the container reaches other containers on that network by service name, for example test services started per run with `docker compose -p <project> up -d`.

## PYTHON_COMMAND runner processes

Like COMMAND's `run`, the script starts in a new session, and when the job is cancelled or times out, the processes the script started (including grandchildren) are stopped too. The notes in [COMMAND runner methods](#command-runner-methods) on the missing controlling terminal, processes that leave the session, a grandchild keeping standard output open, and Ctrl-C apply as well. The differences:

- The grace period is 5 seconds for both a cancel and a timeout. (A cancel used to send SIGKILL, and a timeout SIGTERM, to the Python process alone.)
- When the worker discards the runner, the processes are stopped without a grace period.

### Environment of the script and uv

The script and the `uv` commands that prepare its venv (`uv venv` and `uv pip install`) inherit only the base set of the worker's environment variables that COMMAND uses. (They used to inherit every variable.) Other variables are given in `env_options` of `worker.runner_settings` (`PythonCommandRunnerSettings`). The base set and the `env_options` fields and notes are those in COMMAND's [Environment of the started processes](#environment-of-the-started-processes).

```json
{
  "python_version": "3.12",
  "env_options": {
    "inherit_names": ["HTTPS_PROXY", "UV_*"],
    "vars": { "PYTHONIOENCODING": "utf-8" }
  }
}
```

- `uv` runs with the same environment as the script. Where `uv` needs proxy or `UV_*` variables (such as `UV_INDEX_*` credentials of a private index), add them to `inherit_names`. The script sees them as well.
- Where HOME is not writable, also inherit `UV_CACHE_DIR`, the location of the `uv` cache, or set it in `vars`.
- The `env_vars` of the job args are set over the environment the settings give; on the same name, `env_vars` wins. The caller chooses the script, so `env_vars` are variables the caller chooses. Keep the worker's secrets in its environment, not in `env_vars`.
- Workflow `run.script` also runs on PYTHON_COMMAND, so its script and `uv pip install` get the same environment. Worker variables outside the base set are named in the `inheritEnvironmentNames` of `run.script`.

## GRPC runner proto sources

The GRPC runner resolves the schema of the target service and method in one of two ways:

- **Server reflection** (default): when the target server has gRPC reflection enabled, the schema is obtained without specifying any proto.
- **External proto source**: setting `worker.runner_settings.proto` (per connection) or `job.args.proto` (per request) resolves the schema without reflection. The `source` may be an inline string, a `file://` path, or an `http(s)://` URL.

### What a proto source must contain

A proto source does not need the full implementation of a gRPC service, but it must satisfy the following:

- **It must be a syntactically complete `proto2` or `proto3` file.** It is compiled internally as a single file, so **a proto that `import`s other files cannot be resolved**; only the well-known types (`google/protobuf/*.proto`, such as `timestamp.proto`) can be imported. The proto must otherwise be self-contained. Protobuf editions (`edition = "2023"`) are not supported.
- **It must include the `service { rpc ... }` declaration of the method being called.** The method is resolved from the service definition, so a proto that defines only message types and omits the service/RPC declaration fails to resolve.
- **It must include the definitions of that method's input/output message types (and any message types they depend on).** These are used for JSON ⇔ protobuf conversion. Definitions of other services or unused methods are not required.

### When a proto source is not needed

If requests and responses are exchanged as raw protobuf bytes, neither a proto source nor reflection is required:

- Request: pass `job.args.request` as `body` (pre-serialized protobuf bytes) instead of `json_body` (a JSON string).
- Response: do not set `as_json` (receive raw bytes).

Schema resolution (reflection or a proto source) is required only when sending `json_body` or returning the response as JSON via `as_json`.

### Proto source security constraints

- `http://` (plaintext) is rejected by default and allowed only when `allow_insecure_http` is explicitly enabled.
- `file://` is usable only when the allowed directory is configured via the `GRPC_PROTO_ALLOWED_DIR` environment variable; paths outside the allowed directory are rejected.
- The fetched size is capped.
