# gRPC-Web Function Interface 利用ガイド

## 概要

jobworkerp-rsでは、ブラウザベースのWebクライアント向けにgRPC-Web対応の`FunctionService`インターフェースを提供しています。このインターフェースにより、ブラウザから直接、JSON形式でrunner設定、引数、結果を扱うことができます。

## CORS(許可オリジン)

ブラウザからgRPC-Webを呼び出せるのは、`GRPC_WEB_ALLOWED_ORIGINS`(カンマ区切り。例: `https://admin.example.com,http://localhost:5173`)に含まれるオリジンのみです。

- 各オリジンは、ブラウザが`Origin`ヘッダーで送る形のまま`scheme://host[:port]`で書きます(`http`または`https`。パスや末尾の`/`は付けない)。不正な値があるとサーバーは起動時にエラーで停止します。
- 未設定(既定): CORSヘッダーを返さないため、他オリジンからのブラウザ要求は拒否されます。同一オリジン(リバースプロキシ経由など)のアクセスには影響しません。
- `*`: 全オリジンを許可します。`AUTH_TOKEN`を設定しない限りAPIは認証なしで呼べるため（設定時は health / reflection 以外の全サービスが`jobworkerp-auth`ヘッダーを要求します。CORS preflightは認証の前に処理されます）、ブラウザで開いた任意のサイトからAPIを呼べてしまいます。開発用途に限ってください。
- `Content-Type`がgRPCまたはgRPC-Webでない要求は415で拒否します。CORSはページから応答を隠すだけなので、プリフライトを伴わない`text/plain`の要求でブラウザからRPCが実行されるのを防ぐためです。
- Dockerイメージは、同梱のAdmin UIからポート9000を呼べるよう`GRPC_WEB_ALLOWED_ORIGINS=http://localhost:8080`を設定しています。別のホスト名やポートでUIにアクセスする場合は変更してください。

**破壊的変更**: 従来は`USE_GRPC_WEB=true`のとき常に全オリジンを許可していました。別オリジンのブラウザクライアントを使う場合は`GRPC_WEB_ALLOWED_ORIGINS`の設定が必要です。

## アーキテクチャと概念

### Function Service の位置づけ

`FunctionService`は、jobworkerp-rsの中核となる`JobService`の高レベルなラッパーとして機能し、ブラウザからのアクセスを容易にするために設計されています。

```mermaid
graph TB
    Browser[ブラウザクライアント<br/>gRPC-Web] --> Function[FunctionService<br/>JSON インターフェース]
    Function --> Job[JobService<br/>protobuf インターフェース]
    Function --> Worker[WorkerService]
    Function --> Runner[RunnerService]
    Job --> Queue[(Job Queue<br/>Redis/Memory)]
    Job --> Storage[(Storage<br/>MySQL/SQLite<br/>&lt;optional&gt;)]
    Queue --> WorkerProcess[Worker Process]
    WorkerProcess --> RunnerImpl[Runner実装<br/>COMMAND/HTTP/Python/etc.]
```

### Functionの概念とJobとの関係

#### 1. Functionとは
- **Function**: Runner（実行エンジン）またはWorker（事前設定済みジョブ）をJSON形式で実行可能にする統一インターフェース
- **Job**: 実際の処理単位。Functionから内部的に生成され、Worker Processで実行される

#### 2. 実行フロー

**Runner指定の場合（`runner_name`）:**
1. `FunctionService.Call()` → 一時的なWorkerを内部作成
2. Workerを使用してJobをエンキュー（`JobService.Enqueue`）
3. Worker Processがジョブを取得・実行
4. 結果をストリーミングで返却

**Worker指定の場合（`worker_name`）:**
1. `FunctionService.Call()` → 既存のWorkerを使用
2. JobをエンキューしWorkerがジョブ実行
3. 結果をストリーミングで返却

#### 3. パフォーマンスの考慮事項

**Runner直接実行の場合:**
- **メリット**: 設定の柔軟性、一回限りの実行に最適
- **デメリット**: 毎回Workerを作成するオーバーヘッド

**Worker事前作成の場合:**
- **メリット**: 高スループット、設定済み実行環境の再利用
- **デメリット**: 事前設定が必要

**推奨事項:**
- **高頻度・大量実行**: 事前にWorkerを作成し`worker_name`で実行
- **一回限り・設定変更頻度高**: `runner_name`で直接実行
- **初期化コストが高いRunner**: Workerの`use_static=true`設定を検討

### ストリーミング対応

Functionは非同期ジョブ実行の特性上、必ずストリーミングレスポンスを返します：

1. **実行開始**: ジョブがエンキューされ、`job_id`を含む初期レスポンス
2. **進行状況**: ランナーによってはリアルタイムな出力（例：長時間のコマンド実行）
3. **完了**: 最終結果と実行メタデータ（`FunctionExecutionInfo`）

### 内部実行詳細

`FunctionService.Call()`の内部動作：

```rust
// Runner名での実行の場合
async fn handle_runner_for_front() {
    // 1. Runnerを名前で検索
    let runner = find_runner_by_name(runner_name);

    // 2. 一時的なWorkerデータを作成
    let worker_data = create_worker_data(runner, runner_settings, worker_options);

    // 3. Jobをエンキュー（JobService.Enqueueと同等）
    let (job_id, job_result, stream) = setup_worker_and_enqueue_with_json_full_output();

    // 4. 結果をFunctionResult形式でストリーミング
    return process_job_result_to_stream();
}
```

この設計により、複雑な内部処理を隠蔽し、ブラウザクライアントから簡単にjobworkerp-rsの機能を利用できます。

## Function Serviceの機能概要

`FunctionService`は以下の主要機能を提供します：

- **Function検索・発見**: ランナーやワーカーの検索
- **Function呼び出し**: JSONペイロードによる非同期ジョブ実行
- **ストリーミング対応**: リアルタイムな結果取得

## protobuf定義

### サービス定義

```proto
service FunctionService {
  // 利用可能なFunction一覧の取得（ストリーミング）
  rpc FindList(FindFunctionRequest)
    returns (stream FunctionSpecs);

  // FunctionSet別のFunction一覧の取得
  rpc FindListBySet(FindFunctionSetRequest)
    returns (stream FunctionSpecs);

  // Function実行（ストリーミング結果）
  rpc Call(FunctionCallRequest)
    returns (stream FunctionResult);

  // FunctionUsing（FunctionId + optional using）による検索
  rpc Find(FunctionUsing)
    returns (OptionalFunctionSpecsResponse);

  // 名前別のFunction検索
  rpc FindByName(FindFunctionByNameRequest)
    returns (OptionalFunctionSpecsResponse);

  // 任意のRunnerから詳細設定付きWorkerを作成
  rpc CreateWorker(CreateWorkerRequest)
    returns (CreateWorkerResponse);
}
```

### 主要メッセージ

#### FunctionCallRequest（重要）

```proto
message FunctionCallRequest {
  // 実行対象の名前
  oneof name {
    string runner_name = 1;    // ランナー名
    string worker_name = 2;    // ワーカー名
  }

  // ランナーパラメータ（runner_nameが指定された場合のみ）
  optional RunnerParameters runner_parameters = 3;

  // ジョブ引数（JSON形式）
  string args_json = 4;

  // 重複実行防止キー
  optional string uniq_key = 5;

  // 実行オプション
  optional FunctionCallOptions options = 6;
}
```

#### RunnerParameters

```proto
message RunnerParameters {
  // ランナー設定（JSON形式）
  string settings_json = 1;

  // ワーカーオプション
  WorkerOptions worker_options = 2;
}
```

#### FunctionResult

```proto
message FunctionResult {
  // 実行結果（JSON形式）
  string output = 1;

  // 実行ステータス
  optional ResultStatus status = 2;

  // エラーメッセージ
  optional string error_message = 3;

  // エラーコード
  optional string error_code = 4;

  // 実行情報（ストリーム最後）
  optional FunctionExecutionInfo last_info = 5;
}
```

## gRPC-Web クライアント実装例

### 1. 基本的な接続設定

```typescript
import { FunctionServiceClient } from './generated/jobworkerp/function/service/function_grpc_web_pb';
import { FunctionCallRequest, FindFunctionRequest } from './generated/jobworkerp/function/service/function_pb';

const client = new FunctionServiceClient('http://localhost:8080', null, null);
```

### 2. Function一覧の取得

```typescript
async function listFunctions() {
  const request = new FindFunctionRequest();
  request.setExcludeRunner(false);
  request.setExcludeWorker(false);

  const stream = client.findList(request);

  stream.on('data', (response) => {
    console.log('Function:', response.getName());
    console.log('Description:', response.getDescription());
    console.log('Runner Type:', response.getRunnerType());
  });

  stream.on('end', () => {
    console.log('Function list completed');
  });

  stream.on('error', (err) => {
    console.error('Error:', err);
  });
}
```

### 3. Function実行（ランナー）

```typescript
async function callRunner() {
  const request = new FunctionCallRequest();
  request.setRunnerName('command');

  // ランナーパラメータの設定
  const runnerParams = new RunnerParameters();
  runnerParams.setSettingsJson(JSON.stringify({
    // ランナー固有の設定
  }));

  const workerOptions = new WorkerOptions();
  workerOptions.setStoreSuccess(true);
  workerOptions.setStoreFailure(true);
  runnerParams.setWorkerOptions(workerOptions);

  request.setRunnerParameters(runnerParams);

  // ジョブ引数（JSON形式）
  request.setArgsJson(JSON.stringify({
    command: 'echo "Hello World"'
  }));

  request.setUniqKey('unique-job-' + Date.now());

  const stream = client.call(request);

  stream.on('data', (result) => {
    console.log('Output:', result.getOutput());
    console.log('Status:', result.getStatus());

    if (result.getLastInfo()) {
      console.log('Job ID:', result.getLastInfo().getJobId());
      console.log('Execution Time:', result.getLastInfo().getExecutionTimeMs());
    }
  });

  stream.on('end', () => {
    console.log('Job execution completed');
  });

  stream.on('error', (err) => {
    console.error('Execution error:', err);
  });
}
```

### 4. Function実行（ワーカー）

```typescript
async function callWorker() {
  const request = new FunctionCallRequest();
  request.setWorkerName('my-worker');

  // ジョブ引数のみ指定（ワーカーの設定は事前に定義済み）
  request.setArgsJson(JSON.stringify({
    input: 'processing data'
  }));

  const stream = client.call(request);

  stream.on('data', (result) => {
    try {
      const output = JSON.parse(result.getOutput());
      console.log('Processing result:', output);
    } catch (e) {
      console.log('Raw output:', result.getOutput());
    }
  });

  stream.on('end', () => {
    console.log('Worker execution completed');
  });
}
```

## 設定とデプロイメント

### サーバー設定

gRPC-Web対応サーバーを起動するには、以下の環境変数を設定してください：

```env
# gRPC-Web有効化
USE_GRPC_WEB=true

# その他の関連設定
MAX_FRAME_SIZE=16777215  # 16MB - 1
GRPC_ADDR=0.0.0.0:9000
```

### サーバー起動

```bash
# gRPC-Web対応サーバーの起動
# USE_GRPC_WEB=trueの環境変数で起動
USE_GRPC_WEB=true ./target/release/grpc-front
```

## 利用可能なRunner Types

以下のRunner Typeが利用可能です：

### COMMAND - ホスト上のコマンド実行（シェル構文は自動解釈しない）

**Runner Settings (settings_json):**
```json
{}
```

**Job Arguments (args_json):**
```json
{
  "command": "echo",
  "args": ["Hello", "World"],
  "with_memory_monitoring": false
}
```

### HTTP_REQUEST - HTTP リクエスト実行

**Runner Settings (settings_json):**
```json
{
  "base_url": "https://api.example.com"
}
```

**Job Arguments (args_json):**
```json
{
  "method": "GET",
  "path": "/users/123",
  "headers": [
    {"key": "Content-Type", "value": "application/json"},
    {"key": "Authorization", "value": "Bearer token"}
  ],
  "queries": [
    {"key": "page", "value": "1"},
    {"key": "limit", "value": "10"}
  ],
  "body": "{\"name\": \"example\"}"
}
```

### PYTHON_COMMAND - Python スクリプト実行

**Runner Settings (settings_json):**
```json
{
  "python_version": "3.11",
  "uv_path": "/usr/bin/uv",
  "packages": {
    "list": ["requests", "pandas", "numpy"]
  }
}
```

**Job Arguments (args_json):**
```json
{
  "script_content": "import sys\nprint('Hello from Python!')\nprint(f'Arguments: {sys.argv[1:]}')",
  "env_vars": {
    "MY_VAR": "example_value"
  },
  "data_body": "input data for script",
  "with_stderr": true
}
```

### DOCKER - Docker コンテナ実行

**Runner Settings (settings_json):**
```json
{
  "from_image": "python:3.11-slim",
  "tag": "latest",
  "env": ["PYTHONPATH=/app"],
  "working_dir": "/app",
  "volumes": ["/tmp"],
  "entrypoint": ["python"]
}
```

**Job Arguments (args_json):**
```json
{
  "cmd": ["-c", "print('Hello from Docker!')"],
  "env": ["DEBUG=1"],
  "working_dir": "/workspace",
  "user": "1000:1000"
}
```

### GRPC - gRPCリクエスト（マルチメソッド）

unaryおよびサーバストリーミングの両方のgRPC呼び出しをサポートするマルチメソッドランナーです。

**Runner Settings (settings_json):**
```json
{
  "host": "localhost",
  "port": 9090,
  "tls": false,
  "connection_timeout": 30000,
  "use_reflection": true,
  "method": "example.v1.ExampleService/GetUser",
  "metadata": {
    "authorization": "Bearer token"
  },
  "timeout": 10000,
  "as_json": true,
  "proto": {
    "source": "https://example.com/protos/example.proto",
    "fetch_headers": {
      "authorization": "Bearer proto-token"
    }
  }
}
```

以下のフィールドをRunner Settingsでデフォルト値として設定できます。設定時はジョブ引数（GrpcArgs）の対応フィールドより優先されます：

- `connection_timeout`（任意）: 接続タイムアウト（ミリ秒）。gRPCチャネル確立時に使用されます。
- `method`（任意）: デフォルトのgRPCメソッド（"service/method"形式）。同一エンドポイントに繰り返しリクエストするワーカーで有用です。
- `metadata`（任意）: デフォルトのリクエストメタデータ（キー・値ペア）。Args側のmetadataとマージされ、同一キーはsettings側が優先されます。
- `timeout`（任意）: デフォルトのリクエストタイムアウト（ミリ秒）。`connection_timeout`（チャネル確立用）とは異なります。
- `as_json`（任意）: レスポンスをJSONに変換するかのデフォルト値。`use_reflection` または `proto` が必要です。
- `proto`（任意）: リフレクションを使わずにJSONとprotobufを変換するための `.proto` 定義です。`source` には `https://` URI、`file://` URI、またはinline proto文字列を指定できます。`http://` は `allow_insecure_http: true` の場合のみ許可されます。`fetch_headers` はHTTP(S)取得時に送信されます。`file://` は環境変数 `GRPC_PROTO_ALLOWED_DIR` に許可ディレクトリを設定した場合のみ使用できます。

`proto` を指定した場合、Runnerは起動時または実行時にproto descriptorを構築してキャッシュします。protoはプロセス内でコンパイルするため、worker実行環境に `protoc` は不要です。Runner Settings側の `proto` はJob Arguments側の `proto` より優先されます。

**Job Arguments (args_json) - Unary (using: "unary", デフォルト):**
```json
{
  "method": "example.v1.ExampleService/GetUser",
  "request": "{\"user_id\": \"123\"}",
  "metadata": {
    "authorization": "Bearer token"
  },
  "timeout": 10000,
  "proto": {
    "source": "syntax = \"proto3\"; package example.v1; ..."
  }
}
```

- `method`, `metadata`, `timeout`, `as_json`, `proto` はすべてrunner settingsで対応フィールドが設定されている場合は省略可能。両方設定されている場合はsettings側が優先されます。

**Job Arguments (args_json) - サーバストリーミング (using: "streaming"):**
```json
{
  "method": "example.v1.ExampleService/ListUsers",
  "request": "{\"page_size\": 10}",
  "metadata": {
    "authorization": "Bearer token"
  },
  "timeout": 30000
}
```

### LLM - LLM テキスト生成 / チャット

**Runner Settings (settings_json) - Ollama:**
```json
{
  "ollama": {
    "base_url": "http://localhost:11434",
    "model": "llama3.2",
    "system_prompt": "You are a helpful assistant.",
    "pull_model": true
  }
}
```

**Job Arguments (args_json) - Ollama completionの場合:**
```json
{
  "prompt": "Write a short story about a robot.",
  "options": {
    "max_tokens": 1000,
    "temperature": 0.7,
    "top_p": 0.9
  }
}
```

**Runner Settings (settings_json) - GenAI:**
```json
{
  "genai": {
    "model": "gpt-4o-mini",
    "system_prompt": "You are a helpful assistant."
  }
}
```

**Job Arguments (args_json) - GenAI chat（`chat`メソッド使用時）:**
```json
{
  "messages": [
    {"role": "USER", "content": {"text": "Write a short story about a robot."}}
  ],
  "options": {
    "max_tokens": 1000,
    "temperature": 0.7
  },
  "function_options": {
    "use_function_calling": true,
    "use_runners_as_function": true
  }
}
```

### MCP_SERVER - MCP サーバーツール実行

**Runner Settings (settings_json):**
MCPサーバーの設定は`mcp-settings.toml`ファイルで定義されます

**Job Arguments (args_json):**
```json
{
  "url": "https://api.example.com/data"
}
```

引数はツール自身の入力フィールドです。ツールはメソッドとして指定します（gRPCでは`JobRequest.using`、FunctionService.Call経由では`<サーバー名>___<ツール名>`形式。ツールが1つだけのサーバーでは省略可）。

> **注意**: メソッド選択（`"completion"`/`"chat"`）はgRPC直接利用時に`JobRequest.using`で指定します。FunctionService.Call経由では、`runner_name___method_name`形式（トリプルアンダースコア区切り）でメソッドを指定できます（例: `llm___chat`）。指定しない場合はデフォルトの`run`メソッドが実行されます。

### FUNCTION_SET_SELECTOR - FunctionSet一覧（内部利用）

LLMのAutoSelection機能で使用される内部Runner。利用可能なFunctionSetをツール概要付きで一覧表示します。通常はユーザーが直接利用することはありません。

### WORKFLOW - ワークフロー実行

WORKFLOWランナーはマルチメソッドランナーです。実行メソッド（`run`または`create`）は、gRPC直接利用時に`JobRequest.using`で指定するか、FunctionService.Call経由では`runner_name___method_name`形式（例: `workflow___run`）で指定します。

**インライン実行 (using: "run"):**

**Runner Settings (settings_json):**
```json
{}
```

**Job Arguments (args_json):**
```json
{
  "workflow_data": "{\"document\": {\"dsl\": \"1.0.0-alpha\", \"namespace\": \"examples\", \"name\": \"hello-world\", \"version\": \"1.0.0\"}, \"do\": [{\"call\": \"http\", \"with\": {\"method\": \"get\", \"endpoint\": {\"uri\": \"https://api.example.com/hello\"}}}]}",
  "input": "{\"name\": \"World\"}",
  "workflow_context": "{\"timeout\": 30000}"
}
```

**再利用可能ワークフローWorkerの作成 (using: "create"):**

**Runner Settings (settings_json):**
```json
{}
```

**Job Arguments (args_json):**
```json
{
  "workflow_url": "./data-processing-workflow.yaml",
  "name": "data-processing-workflow"
}
```

### PLUGIN - カスタムプラグイン

**Runner Settings (settings_json):**
プラグイン固有の設定（プラグインの実装による）

**Job Arguments (args_json):**
プラグイン固有の引数（プラグインの実装による）

## エラーハンドリング

```typescript
stream.on('error', (err) => {
  console.error('gRPC Error:', err.code, err.message);

  switch (err.code) {
    case grpc.StatusCode.INVALID_ARGUMENT:
      console.error('Invalid arguments provided');
      break;
    case grpc.StatusCode.NOT_FOUND:
      console.error('Function not found');
      break;
    case grpc.StatusCode.UNAVAILABLE:
      console.error('Service unavailable');
      break;
    default:
      console.error('Unexpected error');
  }
});
```

## ベストプラクティス

### 1. 適切なタイムアウト設定

```typescript
const options = new FunctionCallOptions();
options.setTimeoutMs(30000); // 30秒
request.setOptions(options);
```

### 2. 重複実行の防止

重複実行を防ぐ必要のあるジョブに関して、ユニークなキーを設定します。

```typescript
request.setUniqKey(`job-uniq-task-${userId}`);
```

### 3. リソースの適切な管理

```typescript
// ストリームの適切なクリーンアップ
const stream = client.call(request);
const controller = new AbortController();

// タイムアウトでストリームを終了
setTimeout(() => {
  controller.abort();
  stream.cancel();
}, 60000);
```

### 4. 結果のJSONパース

```typescript
stream.on('data', (result) => {
  try {
    const parsedOutput = JSON.parse(result.getOutput());
    // パースされた結果を処理
    handleStructuredOutput(parsedOutput);
  } catch (e) {
    // 生のテキスト出力として処理
    handleRawOutput(result.getOutput());
  }
});
```

## 参考リンク

- [gRPC-Web 公式ドキュメント](https://github.com/grpc/grpc-web)
- [設定と環境変数](configuration.md)
- [protobuf スキーマ定義](https://github.com/jobworkerp-rs/jobworkerp-rs/tree/main/proto/protobuf/jobworkerp/function/)
