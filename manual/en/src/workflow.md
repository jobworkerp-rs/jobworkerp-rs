# Workflow Runner

The Workflow Runner is a feature that allows executing multiple jobs in a defined order or executing reusable workflows. It conforms to the workflow logic construction methods of [Open Workflow](https://open-workflow-specification.org/) ([DSL Specification v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl.md)) — sequential task execution, branching, loops, error handling, and runtime expressions — while extending them as a custom DSL integrated with the jobworkerp-rs job execution platform. ([jobworkerp-rs Extended Schema](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/runner/schema/workflow.yaml))

## WORKFLOW Runner (Unified)

The `WORKFLOW` runner is a multi-method runner that provides workflow capabilities through jobworkerp-rs. It uses the `using` parameter to specify the execution method.

### Methods

#### run (Default)

Executes a workflow definition. This is the default method when `using` is not specified.

- Workflow can be pre-configured in `worker.runner_settings` or specified at runtime via job arguments
- When settings fix a workflow, job arguments that also specify one are rejected (see [Replacing the workflow at runtime](#replacing-the-workflow-at-runtime))
- Supports dynamic variable expansion using both jq syntax (`${}`) and Liquid template syntax (`$${}`)
- Supports streaming execution for real-time monitoring
- Supports checkpoint-based resume

#### create

Creates a new WORKFLOW runner worker from a workflow definition.

- This is a convenience method that internally calls `WorkerService/Create` with Runner=WORKFLOW. It automates workflow definition validation and `WorkerData` construction, but the resulting Worker is stored in the same storage as any other Worker (no special storage is used).
- Equivalent to manually creating a Worker via `WorkerService/Create` with `runner_id` set to WORKFLOW and `runner_settings` containing the workflow definition.
- The created worker can then be executed repeatedly with different inputs using the `run` method
- A worker whose settings fix the workflow (with `allow_workflow_source_override` disabled) rejects it with an invalid parameter error. To create workers, use a worker without a workflow in its settings or run the runner directly

### Runner Settings (WorkflowRunnerSettings)

Settings configured in `worker.runner_settings` for the `run` method:

| Field | Type | Description |
|-------|------|-------------|
| `workflow_url` | string (oneof) | Path or URL to the workflow definition file (JSON or YAML) |
| `workflow_data` | string (oneof) | Inline workflow definition as JSON or YAML string |
| `workflow_context` | string (optional) | Context variables (JSON object string). Merged with `workflow_context` in runtime args; settings keys take precedence on conflict |
| `allow_workflow_source_override` | bool (optional, default `false`) | Lets job arguments replace the workflow set in these settings. See [Replacing the workflow at runtime](#replacing-the-workflow-at-runtime) before enabling it |

> `workflow_url` and `workflow_data` are mutually exclusive (`oneof workflow_source`). Settings are optional when workflow source is provided in job arguments.

When a WORKFLOW worker is created with `FunctionService.CreateWorker` or `UpsertWorker`, the keys of `settings_json` may be snake_case or camelCase (`workflowUrl` and so on). An unknown key or a mistyped value (such as an object `workflow_context`) fails with an invalid parameter error. An empty or null `workflow_url` / `workflow_data` counts as unset.

### Job Arguments

#### For `run` method (WorkflowRunArgs)

| Field | Type | Description |
|-------|------|-------------|
| `workflow_url` | string (oneof, optional) | Workflow source as a URL/path. Required when the settings have no workflow; rejected when they have one, unless `allow_workflow_source_override` is enabled |
| `workflow_data` | string (oneof, optional) | Workflow source as an inline definition. Same rules as `workflow_url` |
| `input` | string | Input for the workflow context (JSON or plain string) |
| `workflow_context` | string (optional) | Additional context information (JSON object). Merged with `workflow_context` in runner settings; settings keys take precedence on conflict. Not allowed for a worker whose settings fix the workflow (see [Context Variables](#context-variables)) |
| `execution_id` | string (optional) | Unique identifier for the workflow execution instance. Required to [save checkpoints](#waiting-and-resuming-from-checkpoints); it is not generated automatically |
| `from_checkpoint` | Checkpoint (optional) | Resumes from a checkpoint (see [Resuming](#resuming)) |

#### Replacing the workflow at runtime

A worker whose settings specify `workflow_url` or `workflow_data` runs only that workflow. A job whose arguments also specify `workflow_url` or `workflow_data` fails with an invalid parameter error and is not retried. This keeps anyone who can enqueue jobs to the worker from running arbitrary workflows with the worker's settings. Such a worker also rejects a `workflow_context` in the job arguments (see [Context Variables](#context-variables)).

To let job arguments replace the workflow, set `allow_workflow_source_override` to `true` in the settings. The replacing workflow still receives the `workflow_context` of the settings, including `_secrets`. Enable it only when everyone who can enqueue jobs to the worker may run any workflow with that context. Never enable it for workers exposed to untrusted callers, such as LLM tools or free-form trigger arguments.

This check covers only workers whose settings specify a workflow. Keep these cases in mind as well:

- A WORKFLOW runner used directly (a worker with empty settings, `run.workflow`, or direct runner execution) runs any workflow given in its arguments.
- A worker with `workflow_context` but no workflow in its settings passes that context, including `_secrets`, to the workflow in the job arguments. Do not put `_secrets` in such workers.
- `run.workflow` passes the whole parent context to the child workflow. A workflow that builds `workflowData` from its input and runs it with `run.workflow` hands the settings `_secrets` to that workflow.

#### For `create` method (CreateWorkflowArgs)

| Field | Type | Description |
|-------|------|-------------|
| `workflow_url` | string (oneof) | Workflow source URL/path |
| `workflow_data` | string (oneof) | Inline workflow definition |
| `name` | string | Name for the worker to be created |
| `worker_options` | WorkerOptions (optional) | Worker configuration (retry policy, channel, response type, etc.) |

### Result Types

#### WorkflowResult (for `run` method)

| Field | Type | Description |
|-------|------|-------------|
| `id` | string | Unique identifier for the workflow execution (UUID v7) |
| `output` | string | Result of the workflow execution (JSON or plain string) |
| `position` | string | Execution position in JSON Pointer format. When `status` is `Waiting`, this is the position of the task that waited (the resume position) and can be passed as the `position` of `from_checkpoint`. This value alone does not indicate that a checkpoint was saved |
| `status` | WorkflowStatus | Execution status: `Completed`, `Faulted`, `Cancelled`, `Running`, `Waiting`, `Pending` (internal status, typically not seen in final results) |
| `error_message` | string (optional) | Error details if the workflow failed |

#### CreateWorkflowResult (for `create` method)

| Field | Type | Description |
|-------|------|-------------|
| `worker_id` | WorkerId (optional) | Identifier of the created worker |

### Waiting and Resuming from Checkpoints

`then: wait` is available on tasks in general, not only on tasks in `do`; it can be specified on tasks such as `set`, `run`, and `call`. It is separate from a time-based `wait` task: `then: wait` suspends execution until it is resumed.

| Placement | Behavior |
|---|---|
| A task in `do`, including top-level `do` | The workflow waits after the task completes. The resume position is that task itself. It waits even when no task follows |
| A task in a `for` body | `then: wait` causes a runtime `configuration` error. This restriction also applies inside a nested `do` |
| The `do`, `for` or `try` task itself | The `then` of these tasks themselves is not applied, so they do not wait. Specify `then: wait` on a task inside them |
| A task in a `fork` branch or in the `catch` of `try` | Waiting and resuming are outside the supported behavior. Place wait points outside them; nesting the task in a `do` does not change this |

Passing schema validation does not guarantee that waiting and resuming are supported at that placement.

On resume, the task that waited is treated as completed with its saved output (or the `resume_output`, when given), and the run continues after it, the same way it would have without the wait.

- The next task receives that value as its input (`.`).
- If a nested `do` ends with the wait, that `do` ends with the value and the run continues with the next task of the enclosing sequence.
- If no task follows, the workflow completes with the value as its output.
- The `output.as` and `export.as` of the task that waited were applied before the wait and are not applied again. Context values it exported keep their values from before the wait.

On the way to the resume position:

- The `if` and `input.from` of the enclosing tasks (such as the `do` that contains the resume position) are evaluated with a value that is not the output of the preceding task. Do not put `if` or `input.from` on the tasks that enclose a resume position.
- After resuming, `then` cannot go back to a task before the resume position.

To save checkpoints, set `checkpointing.enabled: true` in the workflow definition and provide `execution_id` at execution time. `execution_id` is not generated automatically. The `position` in a `Waiting` result identifies the resume position, but does not guarantee that a checkpoint was saved. Resuming requires a saved checkpoint.

#### Resuming

Resume with `from_checkpoint` in the job arguments. A resumed run does not use the `input` of the job arguments; it continues with the input saved in the checkpoint.

| Field | Description |
|---|---|
| `position` | The resume position. Pass the `position` of the `Waiting` result |
| `resume_output` (optional) | The value to resume with. It becomes the output of the task that waited and the input (`.`) of the next task, and the workflow can also read it as `$user_input`. Like `input`, it is read as JSON if it parses, otherwise as the string itself (to pass `123` as a string, quote it: `"123"`) |
| `data` (optional) | The checkpoint content. When set, it is used instead of the saved checkpoint, for this run only, and is not saved. The task at `position` runs from the state in `data` |

With `data`, `position` is the task to run, unlike the `position` of a `Waiting` result (the task that waited). To continue after a wait, pass the position of the task after it.

Without `data`, the run reads the checkpoint saved under `execution_id`. If `execution_id` is missing, checkpointing is disabled in the workflow, or no checkpoint is saved at the position, the job fails with an invalid parameter error and the workflow does not start.

Wait checkpoints saved by versions that saved them at the next task, not at the task that waited, still resume as before: the task at their position runs from the saved state. Conversely, a worker of such a version that resumes a wait saved by a newer version runs the task that waited again and waits once more. When upgrading, upgrade every worker before resuming waiting runs; the same applies when downgrading.

The worker that receives the resume job must be able to read the saved checkpoint. Checkpoints are saved in Redis only with `checkpointing.storage: redis` and Scalable storage; otherwise they are kept in the process memory. When workers run in several processes, use `storage: redis` with Scalable storage.

A worker whose settings fix the workflow (with `allow_workflow_source_override` disabled) has these restrictions, which keep anyone who can enqueue jobs from changing the flow or the state of the fixed workflow:

- `data` is rejected. Use `resume_output` to resume from a wait.
- It resumes only from checkpoints that a run with the same settings saved at `then: wait`. Checkpoints saved by other workers or by running the runner directly, by tasks with `checkpoint: true`, or by versions before this restriction are not resumable.
- Updating the worker settings makes runs that were already waiting impossible to resume. Finish waiting runs before updating the settings. For the same reason, finish waiting runs before upgrading to a version with this restriction.

When a worker that untrusted callers can enqueue jobs on waits, treat `resume_output` as untrusted, like the job input, and check it with the `input.schema` of the task after the one that waited. The `output.as` and `export.as` of the task that waited are not applied on resume, so they cannot check it. When the wait is at the end of the workflow, the value becomes the workflow output as is.

Conversely, checkpoints that such a worker saved hold the `workflow_context` of its settings, so workers that do not fix the workflow and direct runs of the runner cannot resume from them.

A host whose `WorkflowRunArgs.Checkpoint` schema has `resume_output` has these restrictions, and also rejects `workflow_context` in the job arguments and the `create` method on a worker whose settings fix the workflow. Callers can tell hosts apart by it.

## Workflow Example

Below is an example of a workflow that lists files and further processes directories:
(`$${...}`: Liquid template, `${...}`: jq)

```yaml
document:
  name: ls-test
  namespace: default
  title: Workflow test (ls)
  version: 0.0.1
  dsl: 0.0.1
input:
  schema:
    document:
      type: string
      description: file name
      default: /
do:
  - ListWorker:
      run:
        function:
          runnerName: COMMAND
          arguments:
            command: ls
            args: ["${.}"]
          options:
            channel: workflow
            useStatic: false
            storeSuccess: true
            storeFailure: true
      output:
        as: |-
          $${
          {%- assign files = stdout | newline_to_br | split: '<br />' -%}
          {"files": [
          {%- for file in files -%}
          "{{- file |strip_newlines -}}"{% unless forloop.last %},{% endunless -%}
          {%- endfor -%}
          ] }
          }
  - EachFileIteration:
      for:
        each: file
        in: ${.files}
        at: ind
      do:
        - ListWorkerInner:
            if: |-
              $${{%- assign head_char = file | slice: 0, 1 -%}{%- if head_char == "d" %}true{% else %}false{% endif -%}}
            run:
              function:
                runnerName: COMMAND
                arguments:
                  command: ls
                  args: ["$${/{{file}}}"]
                options:
                  channel: workflow
                  useStatic: false
                  storeSuccess: true
                  storeFailure: true
```

The root `input` section is optional. When it is omitted, jobworkerp-rs does not
apply input schema validation or `input.from` transformation, and the runtime
input is passed to the workflow tasks unchanged.

## How to Use the Workflow Runner

### Using gRPC API

The WORKFLOW runner is accessed via gRPC `JobService.Enqueue` (or `EnqueueForStream` for streaming) with:

- `worker_name`: Name of the worker created with WORKFLOW runner
- `args`: Serialized `WorkflowRunArgs` or `CreateWorkflowArgs` (protobuf)
- `using`: `"run"` (default, can be omitted) or `"create"`

### Using jobworkerp-client CLI

Save the above workflow definition as `ls.yaml` in the same directory as the worker process:

```shell
# Create a WORKFLOW worker with pre-configured workflow (run method)
$ ./target/release/jobworkerp-client worker create \
    --name "MyWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./ls.yaml"}'

# Execute workflow with input
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyWorkflow" \
    --args '{"input":"/home"}'

# Replace the workflow at runtime (only for workers that allow it; see "Replacing the workflow at runtime")
$ ./target/release/jobworkerp-client worker create \
    --name "MyOverridableWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./ls.yaml", "allow_workflow_source_override":true}'
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyOverridableWorkflow" \
    --args '{"workflow_url":"./another.yaml", "input":"/tmp"}'

# Create a reusable workflow worker (create method)
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyWorkflow" \
    --using create \
    --args '{"workflow_data":"<YAML or JSON workflow definition>", "name":"new-workflow-worker"}'

# Execute workflow directly without creating a worker (shortcut)
$ ./target/release/jobworkerp-client job enqueue-workflow -i '/path/to/list' -w ./ls.yaml
# This command automatically creates a temporary worker, executes the workflow, and deletes the worker
```

> **Note**: `workflow_url` can specify not only URLs like `https://` but also absolute/relative paths to files on the local filesystem. If a relative path is specified, it must be relative to the execution directory of jobworkerp-worker.

## Variable Expansion

Workflows support two types of variable expansion:

- **jq syntax** (`${...}`): Standard jq expressions for JSON data manipulation
- **Liquid template syntax** (`$${...}`): [Liquid](https://shopify.github.io/liquid/) template expressions for string manipulation and control flow

> **Note**: `fromjson` parses a stream of JSON values. Empty input and input containing only JSON whitespace (space, tab, carriage return, or line feed) raise a runtime expression error. Other invalid tokens, including Markdown fences (`` ```json ... ``` ``), also fail; strip fences before parsing LLM output. Multiple JSON values remain supported.

#### Handling optional or empty JSON input

Check for empty or whitespace-only strings before calling `fromjson` when an empty response is expected. Choose a fallback that matches the value's use: `[]` for an optional collection, `{}` for an optional object, or `null` for an optional value. For example:

```yaml
classifyResult: ${(.content.text | if test("^[ \\t\\r\\n]*$") then {} else fromjson end)}
```

Use an explicit `error(...)` when the parsed value is required. A `//` fallback only handles `null` and `false`; it does not replace an empty string. Keep empty-state-file handling distinct from a missing file: do not initialize or overwrite a present but empty state file unless that recovery is intended.

When migrating workflows across engine versions, add and validate these guards before deploying the version that raises on empty `fromjson` input. Preserve existing per-item catch/continue behavior where an empty response should skip only that item. Non-empty invalid JSON continues to follow the existing error path.

### Raise Task Errors

`raise.error` accepts a string or an Error object. A string is evaluated as a jq/Liquid expression; if it evaluates to a string, it is raised as the `detail` of a default runtime error (status `500`). If it evaluates to an Error object, that Error is raised unchanged. This enables rethrowing an error captured with `try.catch.as`.

```yaml
catch:
  as: error
  do:
    - rethrow:
        raise:
          error: "${ $error }"
```

The `title` and `detail` of an inline Error also evaluate runtime expressions. Both must evaluate to strings.

```yaml
raise:
  error:
    type: https://example.invalid/errors/upstream
    status: 502
    title: '$${{{ input.service }}}'
    detail: '${ "requestId=" + $error.detail.requestId }'
```

### Error Types

Errors raised by the workflow engine use the Open Workflow Specification standard error types, `https://open-workflow-specification.org/spec/1.0.0/errors/<type>`:

| type | status | Raised when |
|---|---|---|
| `configuration` | 400 | The definition or deployment cannot run as written: an unresolved timeout reference, invalid call settings, an unsupported script language or option, a missing runner required by `run.script`, [`then: wait` inside `for`](#waiting-and-resuming-from-checkpoints), a child job's runner, worker or method that does not exist |
| `validation` | 400 | Workflow or task input fails its `input.schema`, a `run.script` argument name is not a valid identifier, or a child job's arguments do not match the runner's argument schema |
| `expression` | 400 | A jq or Liquid expression fails to evaluate, or `raise.error` evaluates to a value of the wrong type |
| `authorization` | 403 | A call references a secret that is not declared in `use.secrets` or whose value is not set |
| `timeout` | 408 | A task or the workflow exceeds its `timeout` (see [Task Timeouts](#task-timeouts)), a child job exceeds a time limit inside its runner, or a `call: grpc` response has the `DEADLINE_EXCEEDED` status |
| `communication` | 500 (or the call response's status) | A `call: http` / `call: grpc` invocation fails, a `call: http` response status is outside the accepted range, a `call: grpc` response has a non-OK status, an external `run.script` source cannot be downloaded, or a child job fails to communicate with a downstream service |
| `runtime` | 500 | A child job started by a run task fails for a reason not covered by another type, or any other failure occurs while executing the workflow |

`authentication` (401) is also a standard type but is not raised by the engine. Errors thrown by a `raise` task keep the `type` and `status` they define. `call: http` raises a `communication` error when the response status is outside 200–299, or outside 200–399 with `redirect: true` (default `false`). Redirects are followed automatically and the status of the final response is checked. The error's `status` is the response status, its `title` has the form `HTTP 404 Not Found`, and its `detail` is the response body (up to 64 KiB, with secrets referenced through `$secrets`, credentials used by `authentication`, and endpoint userinfo masked). `call: grpc` raises a `communication` error for a non-OK status; `status` is the HTTP status corresponding to the gRPC code (the grpc-gateway mapping, e.g. `NOT_FOUND`→404, `UNAVAILABLE`→503), `title` has the form `gRPC NOT_FOUND`, and `detail` is the status message (with secrets and credentials masked likewise). The same values are masked in the `title` / `detail` of the error raised when the call itself fails (e.g. a connection failure). The error `detail` returned to clients in job results and streams is truncated to 4096 bytes. Using the HTTP_REQUEST / GRPC runner directly with `run.runner` still returns the response as result data.

#### Child Job Failures

Run and call tasks execute their work as child jobs on a worker. A failed child job gets a type from the stage that failed and the cause:

| Failure | type |
|---|---|
| The runner, worker or `using` method does not exist, the runner settings do not match their schema, or the worker cannot run the requested streaming mode | `configuration` |
| The arguments do not match the runner's argument schema, or the runner rejected them when it ran | `validation` |
| A time limit inside the runner (such as the GRPC runner's `timeout`) was exceeded, or a streaming run timed out waiting for results | `timeout` |
| Communication with a downstream service failed, or an LLM provider stream was interrupted | `communication` |
| A child workflow (`run.workflow`, the WORKFLOW runner) failed | The type and status of the error raised in the child workflow |
| Anything else (a failed command, a cancelled job, a failure to enqueue the job or read its result) | `runtime` for run tasks, `communication` for call tasks |

When a child workflow fails, the parent raises the child's error (a task timeout, an input validation failure, a user-defined error from `raise`, and so on) with the same type, status and title. Its `instance` is the parent task's position, and the position inside the child goes into `detail`. Errors from grandchild workflows pass through the same way.

A failure whose cause was not recorded, such as a child job run by an older worker, is treated like the last row of the table.

`catch.errors.with.type` is matched as a URI template against the error's `type`:

- A value without `{...}` must equal the type exactly. Matching is case-sensitive.
- A `{name}` placeholder matches any text: `https://open-workflow-specification.org/spec/1.0.0/errors/{kind}` catches every standard error.
- `https://serverlessworkflow.io/spec/` (the domain under which version 1.0.0 of the specification was published) and `https://open-workflow-specification.org/spec/` are treated as the same.
- A value without a scheme (e.g. `badargument`) is compared as a plain string and logs a warning, because literal error types must be absolute URIs.

Earlier versions raised `http-error://...` types (e.g. `http-error://serviceunavailable`) and completed a scheme-less filter with `http-error://`. Neither applies any more, so update such filters to the standard types. Some statuses also changed (for example, run task failures are `500` instead of `503`).

Earlier versions also turned every child job failure into `runtime` for run tasks and `communication` for call tasks. To keep catching all child job failures in one place, use a template such as `.../errors/{kind}` or drop the type filter.

### Task Timeouts

A task's `timeout` (and the workflow-level `timeout`) is optional; a task without one has no deadline. When `WORKFLOW_TASK_DEFAULT_TIMEOUT_SEC` is set, it applies only to run/call tasks that omit `timeout`. It never applies to do/try/for/fork and other tasks, so an outer task does not need a longer `timeout` than the tasks it contains. The workflow-level `timeout` applies only to the implicit root task and is not used as a default for inner tasks (when it expires, the whole workflow is interrupted).

Child jobs still running inside a timed-out task are cancelled. The raised error is the standard `timeout` error with `status` `408` (see [Error Types](#error-types)).

```yaml
- guarded:
    try:
      - slow:
          timeout:
            after:
              minutes: 10
          run:
            function:
              runnerName: COMMAND
              arguments:
                command: ./long-job.sh
    catch:
      errors:
        with:
          type: https://open-workflow-specification.org/spec/1.0.0/errors/timeout
      do:
        - fallback:
            set:
              timedOut: true
```

### Child Job Cancellation

A workflow cancels its in-flight child jobs (jobs started by run/call tasks) only when it decides to stop that work:

- The workflow job is cancelled explicitly (e.g. JobService Delete)
- The workflow job itself hits its job timeout
- A task times out (only child jobs inside the timed-out task; other fork branches and other parallel for items are left alone)
- An item of an `inParallel: true` for fails and `onError: break` stops the loop (child jobs of the other items). With `onError: continue`, other items are not affected
- A `fork` with `compete: true` has a winner (child jobs of the losing branches)

A stream consumer merely disconnecting does not cancel child jobs; their results can still be received later, e.g. with ListenStream.

### Environment Variable Access

In jq syntax, you can access process environment variables via the built-in `env` function (provided by the jaq crate):

```yaml
# Accessing environment variables in jq syntax
apiKey: ${env.API_KEY}
```

> **Note**: Environment variable access is only available in jq syntax (`${...}`). Liquid template syntax (`$${...}`) does not support direct environment variable access.

### Context Variables

You can pass global variables via the `workflow_context` parameter separately from `input` when executing a workflow. Each key of the provided JSON object becomes a top-level variable accessible throughout the entire workflow.

#### How to Pass

**Via runner settings (WorkflowRunnerSettings):**

Set `workflow_context` as a JSON string in `runner_settings` when creating the worker. It is merged with `workflow_context` in runtime args, and settings keys take precedence on conflict.

```shell
# Set context variables in worker settings
$ ./target/release/jobworkerp-client worker create \
    --name "MyWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./my-workflow.yaml", "workflow_context":"{\"api_url\":\"https://api.example.com\",\"tenant\":\"example\"}"}'
```

**Via job arguments (WorkflowRunArgs):**

Merged with `workflow_context` in runner settings; for keys present in both, the settings value is used.

A worker whose settings fix the workflow (with `allow_workflow_source_override` disabled) rejects a `workflow_context` in the job arguments with an invalid parameter error, and the workflow does not start (an unset value and `{}` are accepted). This keeps anyone who can enqueue jobs from changing the variables the fixed workflow reads.

```shell
# Pass context variables at runtime (to a worker without a workflow in its settings, or to the runner directly)
$ ./target/release/jobworkerp-client job enqueue \
    --worker "AnyWorkflow" \
    --args '{"workflow_url":"./my-workflow.yaml", "input":"/home", "workflow_context":"{\"api_url\":\"https://api.example.com\",\"max_retries\":3}"}'
```

#### How to Reference

In jq syntax use `$variable_name`, in Liquid template syntax use `{{ variable_name }}`:

```yaml
do:
  - callApi:
      run:
        function:
          runnerName: HTTP_REQUEST
          arguments:
            # jq syntax: reference with $variable_name
            url: ${"$api_url" + "/data"}
            maxRetries: ${$max_retries}
  - notify:
      run:
        function:
          runnerName: COMMAND
          arguments:
            # Liquid template syntax: reference with {{ variable_name }}
            command: "echo"
            args: ["$${API URL is {{ api_url }}}"]
```

#### Precedence Among Variables with the Same Name

In jq syntax (`${}`), the built-in names (`$input`, `$output`, `$context`, `$runtime`, `$workflow`, `$task`) take precedence over context variables with the same name. Keys of the task input are not variables (read them with `.name`).

In Liquid template syntax (`$${}`), the top-level keys of the task input are also variables when the input is a JSON object. When names collide, the higher entry wins:

1. The built-in names (`input`, `output`, `context`, `runtime`, `workflow`, `task`, `secrets`) and the keys of `workflow_context` in the runner settings
2. The keys of the task input
3. The keys of `workflow_context` in the job arguments, and variables added at runtime by `set` or `export.as`

The protection in 1 goes by name. When `set` or `export.as` overwrites a variable that has the name of a key of `workflow_context` in the runner settings, the new value still wins over the input keys. In a child workflow run by `run.workflow`, the keys of the context inherited from the parent fall under 3.

In a worker that takes untrusted input (such as an LLM tool), read values that matter for security (destinations, permissions, the fixed part of a prompt and so on) from `workflow_context` in the runner settings or with a jq expression. Do not read a variable set by `set` in Liquid. Rejecting unknown keys with `additionalProperties: false` in the input schema also helps.

#### Adding Context Variables with export.as

Use `export.as` on a task to save task output as context variables, making them available to subsequent tasks:

```yaml
do:
  - checkStatus:
      run:
        function:
          runnerName: COMMAND
          arguments:
            command: "test"
            args: ["-d", "/data"]
            treat_nonzero_as_error: false
      export:
        as:
          dir_exists: "${.exitCode == 0}"
  - processIfExists:
      if: "${$dir_exists == true}"
      run:
        # ...
```

## Schema Definition

- [Open Workflow DSL Specification v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl.md) - The base official DSL specification
- [Open Workflow DSL Reference v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl-reference.md) - Detailed reference for official DSL tasks and properties
- [Open Workflow Schema v1.0.0](https://open-workflow-specification.org/schemas/1.0.0/workflow.json) - The official JSON Schema
- [jobworkerp-rs Extended Schema (runner/schema/workflow.yaml)](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/runner/schema/workflow.yaml) - Schema definition with jobworkerp-rs-specific extensions

## Creating Workflows with Agent Skill

By installing the [jobworkerp-workflow-plugin](https://github.com/jobworkerp-rs/jobworkerp-workflow-plugin) in [Claude Code](https://docs.anthropic.com/en/docs/claude-code), the `/jobworkerp-workflow` Skill becomes available. This Skill allows you to describe workflow requirements in natural language and automatically generate YAML definitions compliant with jobworkerp-rs Custom Open Workflow DSL v1.0.0.

The Skill references DSL specifications including function/runner/worker task definitions, runner settings/arguments schemas, jq/Liquid variable expansion, flow control (for, switch, fork), and error handling (try-catch) to generate accurate workflows.

For setup instructions, see the [jobworkerp-workflow-plugin repository](https://github.com/jobworkerp-rs/jobworkerp-workflow-plugin).

## Differences from the Official Open Workflow Specification

The jobworkerp-rs workflow DSL adopts the logic construction aspects of the official specification, but does not conform to its ecosystem or operational features.

**Adopted (Flow Control & Logic Construction):**
- Task definitions: `do`, `for`, `fork`, `switch`, `try`, `set`, `raise`, `wait`, `run` (with extensions)
- `run` task: Adopts the same structure as the official `run.script` (language, code/source, arguments, environment), plus `run.shell`, `run.container`, and a jobworkerp-specific `run.workflow` source form
- `call` task: Basic `call: http` support (method, endpoint, headers, query, body, output) including endpoint `authentication` (bearer / basic), and `call: grpc` unary support (service name/host/port, method, arguments) using server reflection, with service `authentication` limited to bearer
- Runtime expressions: jq syntax (`${}`) for data transformation (plus Liquid template syntax (`$${}`) as a custom extension)
- Flow control: Flow control via the `then` property (`continue`, `exit`, `end`, `wait` directives; see [Waiting and Resuming from Checkpoints](#waiting-and-resuming-from-checkpoints) for `then: wait` placement and resume conditions)
- Input/output transformation: `input.from`, `output.as`, `export.as`

`run.shell`, `run.container`, and `run.workflow` are not exact copies of the official task definitions:

- `run.shell`: `withMemoryMonitoring`, `treatNonzeroAsError`, `successExitCodes`, and `inheritEnvironmentNames` are jobworkerp extensions. The first three affect monitoring and exit-code-to-task-failure handling.
- Environment of `run.shell` / `run.script`: the started processes inherit only the base set of the worker's environment variables ([Environment of the started processes](runners/builtin.md#environment-of-the-started-processes)). For `run.script` this holds for `uv pip install` too ([Environment of the script and uv](runners/builtin.md#environment-of-the-script-and-uv)).
  - `environment` (a map of names to values): variables to set. In `run.shell` the values are evaluated as runtime expressions, and one that does not evaluate to a string is a `configuration` error; names are not evaluated. In `run.script` the values are not evaluated either.
  - `inheritEnvironmentNames` (a list of names): names of further worker variables to inherit besides the base set. A trailing `*` matches every name with that prefix. It is not evaluated as runtime expressions, so the names come from the workflow alone.
  - For `run.shell`, both are saved in the settings (`env_options`) of the temporary worker that runs COMMAND. For `run.script`, `environment` goes into the job args (`env_vars`) and `inheritEnvironmentNames` into the PYTHON_COMMAND settings (`env_options.inherit_names`). Both are saved, so do not put secrets in `environment` values (in `run.shell`, values given through `$_secrets` or jq's `env` are saved as evaluated). Keep secrets in the worker's environment and name them in `inheritEnvironmentNames`.
- `run.container`: `timeoutSec`, `treatNonzeroAsError`, and `successExitCodes` are jobworkerp extensions. They affect job timeout and exit-code-to-task-failure handling.
- `await` is a common run option available on **every** `run.*` instance (`run.runner`, `run.function`, `run.worker`, `run.script`, `run.workflow`, `run.shell`, `run.container`). `await: false` enqueues the job fire-and-forget without waiting and continues with the current task input as the task output. The default is `await: true`. (Under `useStreaming: true`, `await: false` is rejected because streaming must collect a runner result.)
- `return` is available on the process tasks `run.script`, `run.shell`, and `run.container` because those produce a process result `{code, stdout, stderr}`; runner / function / worker / workflow have runner-defined output types and reject `return`. `return` accepts `stdout`, `stderr`, `code`, `all`, and `none`; the default is `stdout` (the **raw stdout string**), and `return: all` produces `{code, stdout, stderr}`. For `run.script`, the default `stdout` returns the raw stdout text as-is — it is no longer auto-parsed as JSON, matching the Open Workflow v1.0.0 process-result contract. To consume structured output, have the script print JSON and parse the returned string, or use `return: all`.
  - Exit-code handling differs between the process tasks. `run.shell` / `run.container` accept the `treatNonzeroAsError` and `successExitCodes` extensions and, by default, do **not** fail on a non-zero exit, so `return: code` and the `code` field of `return: all` can observe non-zero exit codes. `run.script` has no such option: a non-zero exit always fails the task before `return` is applied, so for scripts `return: code` / `return: all` only ever observe a successful exit (`0`).
- `run.container`: under `useStreaming: true` the DOCKER `run_stream` method runs the container and its output arrives as it is written (`StreamingData` events). The result passed on and `return` are built from the whole collected stream, so they do not depend on `useStreaming`. Time limits other than `timeoutSec` behave differently under `useStreaming: true` (see [DOCKER runner methods](runners/builtin.md#docker-runner-methods)).
- `run.script`: streaming is not supported (the PYTHON_COMMAND runner has no streaming output), so a script task must run with `useStreaming: false` (the default). It still runs inside a streaming workflow when its own `useStreaming` is false.
- `run.workflow`: `workflowData` / `workflowUrl` are jobworkerp extensions for specifying the nested workflow source. The official workflow process reference form is not implemented here. The parent workflow context is inherited implicitly; `workflowContext` is not a DSL field.
- `call: http`: `output: response` outputs the official HTTP Response shape `{ request: { method, uri, headers }, statusCode, headers, content }`. `request` is the request that was sent; the values of the `Authorization` / `Proxy-Authorization` / `Cookie` headers, URI userinfo (`user:password@`), and any secret referenced through `$secrets` (including percent- or form-encoded forms inside the URI) are replaced with `***`. Values passed from anywhere other than `$secrets`, such as workflow variables, are not masked, so declare credentials in `use.secrets` and reference them through `$secrets`. A value transformed from a secret by an expression (e.g. `${ $secrets.KEY | ascii_upcase }`) no longer matches the secret and is not masked either, except for credentials sent by `authentication`, which are masked as actually sent. In the response `headers`, repeated fields are joined with `, ` into one string (note that this makes `Set-Cookie` values ambiguous).
- `call: grpc`: adopts the official `service` (name / host / port / authentication), `method`, and `arguments` for unary calls. It is adapted to the jobworkerp GRPC runner; `arguments` is sent as a JSON body and converted to protobuf via server reflection (`use_reflection` must be enabled). On success the output is shaped as `{ code, body, metadata, message? }`, where `body` is the JSON-parsed response; a non-OK status raises an error (see [Error Types](#error-types)). The GRPC runner itself supports proto descriptors, but accepting the official `proto` (externalResource) in the workflow executor is deferred, so `call: grpc` still rejects it at runtime. Service `authentication` supports only bearer; basic is rejected (the GRPC runner's single `auth_token` field cannot represent it). Server streaming is not supported.

Example:

```yaml
do:
  - echo:
      run:
        shell:
          command: echo
          args: ["hello"]
          environment:
            GREETING: ${ .greeting }
          inheritEnvironmentNames: ["HTTPS_PROXY"]
  - boxed:
      run:
        container:
          image: alpine:3.20
          command: ["echo", "hello"]
  - child:
      run:
        workflow:
          workflowUrl: file:///workflows/child.yaml
          input:
            value: 1
```

**Not Adopted:**
- **Scheduling & event-driven triggers**: The official `schedule` (cron, interval), `listen`/`emit` (CloudEvents-based event waiting/emission) are not supported. Job scheduling is handled by jobworkerp-rs's [periodic job execution feature](operations.md)
- **External service calls (call task)**: `call: http` (endpoint `authentication` with the `bearer` and `basic` schemes) and `call: grpc` unary calls (service `authentication` limited to `bearer`) are supported. The `call: grpc` `proto` (externalResource, since reflection is used), basic authentication, and server streaming, plus AsyncAPI, OpenAPI, named function calls, the HTTP `digest` / `oauth2` / `oidc` / `certificate` authentication schemes, and HTTP `output: raw` are not supported
- **await / return scope**: `await` is supported on every `run.*` instance (`await: false` = fire-and-forget). `return` is available on the process tasks (script / shell / container); runner / function / worker / workflow reject it. Under `useStreaming: true`, `await: false` is rejected for all instances (and `run.script` itself does not support `useStreaming: true`).
- **Authentication & secret management**: `use.authentications` (named bearer/basic policies referenced via `authentication: { use: <name> }`), `use.secrets` (declared secret names), the official `secretBasedAuthenticationPolicy` (`bearer: { use: <name> }` / `basic: { use: <name> }`), and the `$secrets` variable are supported for `call: http` endpoint authentication. Secret values are never written in the workflow definition: declare names under `use.secrets` and supply each value through the `WORKFLOW_SECRET_<UPPER_SNAKE_NAME>` environment variable (e.g. `github-token` → `WORKFLOW_SECRET_GITHUB_TOKEN`). For a bearer secret the env value is the token string (or `{"token": "..."}` JSON); for basic it is `{"username": "...", "password": "..."}` JSON. A scheme value can be bound to a secret in three ways: (1) the official `bearer: { use: <name> }` / `basic: { use: <name> }` reference; (2) a runtime expression `bearer: { token: "${ $secrets.<name> }" }`; (3) a literal inline value (discouraged for credentials). Only names declared in `use.secrets` resolve, for both `{ use }` and `$secrets`; an undeclared reference is an `authorization` error and the environment is not read (it does not silently expand to a jq `null` or an empty Liquid string). `$secrets` is injected only for `call` task evaluation and is never written back to the workflow context. `secrets` is a reserved name: a workflow input containing `{"secrets": {...}}` cannot override the `$secrets` (authentication material) seen during expression evaluation. Secret-derived `Authorization` header values are masked in debug logs. The `digest` / `oauth2` / `oidc` / `certificate` schemes are not yet supported. (Other credentials such as LLM API keys are still managed through Runner settings or environment variables.)
- **Secrets passed with a run (`_secrets`)**: `$secrets` is available only to `call` tasks. To hand a secret to other tasks, such as a CI job token given to a COMMAND as `stdin`, pass it in the workflow context under the reserved key `_secrets` (the `workflow_context` of the job arguments or the runner settings, e.g. `{"_secrets": {"token": "..."}}`) and reference it as `${ $_secrets.token }`. Every string under `_secrets` is masked in the logs: the engine's debug logs of task input, output and arguments, the debug logs of the arguments and runner settings of the jobs it enqueues, and the `_secrets` of a WORKFLOW job's `workflow_context`. A value shorter than 4 characters is masked only where a whole log string equals it, since replacing it inside other strings would leave little of the log readable. Numbers and booleans are not masked, and only the `_secrets` the run started with (or resumed with from a checkpoint) count; values a `set` or `export` writes there later do not. The values are not masked where they are stored or returned: job arguments kept with job results, checkpoints of the context, task output (including OpenTelemetry span attributes), and output a command prints. A value transformed by an expression no longer matches and is not masked either. Give a secret to a command through `stdin`, not `args`, which the COMMAND runner logs at info level.
- **Output schema validation**: `output.schema` (of tasks and of the workflow) is accepted by the schema but not validated. To check a value, use the `input.schema` of the next task
- **Catalogs & extensions**: `use.catalogs` (external collections of reusable components), `use.extensions` (pre/post task processing injection), and `use.functions` (external function definitions) are not supported
- **Lifecycle events**: CloudEvents-based workflow/task state change notifications are not supported. Instead, real-time monitoring is available via gRPC streaming

**jobworkerp-rs-specific Extensions:**
- `run.function` / `run.runner` / `run.worker`: Unified access to jobworkerp-rs's job execution platform from workflows (built-in Runners, MCP servers, plugins, etc.)
  - `options.channel` of `run.runner` / `run.function` is a runtime expression, so the channel can come from the workflow input (e.g. `channel: '${ $workflow.input.docker_channel }'`). A `null` or empty result means the default channel. With `useStatic: true` the worker keeps the channel it was created with: its runner pools are sized by that channel, so a different channel is ignored with a warning in the log.
- `useStreaming` for streaming execution (progress monitoring for long-running tasks such as LLMs)
- `checkpoint` for checkpoint and restart functionality (see [Waiting and Resuming from Checkpoints](#waiting-and-resuming-from-checkpoints))
- Liquid template syntax (`$${}`) for string templating
- URI template matching (`{name}` placeholders) in `catch.errors.with.type`

## Related Documentation

- [Streaming](streaming.md) - Streaming execution for workflow steps
