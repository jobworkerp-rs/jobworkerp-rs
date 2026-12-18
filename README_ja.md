# jobworkerp-rs

> **ドキュメントサイト**: [https://jobworkerp-rs.github.io/jobworkerp-rs/](https://jobworkerp-rs.github.io/jobworkerp-rs/)

## 概要

jobworkerp-rs は、Rustで実装されたスケーラブルなジョブワーカーシステム。
ジョブワーカーシステムは、CPU負荷やI/O負荷の高いタスクを非同期に処理するために利用する。
gRPCをつかって処理内容となる[Worker](proto/protobuf/jobworkerp/service/worker.proto)の定義・処理実行のための[Job](proto/protobuf/jobworkerp/service/job.proto)の登録、実行結果の取得などを実行できる。
プラグイン形式で処理を拡張できる。
また、[Open Workflow](https://open-workflow-specification.org/)ベースのワークフロー実行（LLM統合・ストリーミング対応）、外部MCPサーバーのツールをRunnerとして利用するMCPプロキシ、Workerを外部LLMアプリケーションにMCPツールとして公開するMCPサーバーモードを提供する。

## アーキテクチャ概要

jobworkerp-rsは以下の主要コンポーネントで構成されています：

- **gRPC フロントエンド**: クライアントからのリクエストを受け付け、ジョブの登録・取得を行うインターフェース
- **[Agent Server](agent-server/README.md)**: 別プロセスで起動する HTTP/JSON・SSE の chat／Skills／承認／Worker ツール用サービス。既存の FunctionSet API を置き換えず、gRPC フロントエンドに接続します。
- **ワーカー**: 実際のジョブ処理を行うコンポーネント、複数のチャンネルと並列度の設定が可能
- **ストレージ**: Redis（即時ジョブ）とRDB（MySQL/SQLite、定期実行/時刻指定ジョブ）の組み合わせ

```mermaid
graph TB
    Client[クライアント] --gRPC/gRPC-Web--> Frontend[gRPCフロントエンド]
    Client --HTTP/SSE--> AgentServer[Agent Server]
    AgentServer --gRPC--> Frontend
    Frontend --Job登録--> Storage[(ストレージ層)]
    Storage --Job取得--> Worker[ワーカー]
    Worker --結果保存--> Storage
    Frontend --結果取得--> Storage

    subgraph "ストレージ層"
    Redis[(Redis/mpsc chan<br>即時ジョブ)]
    RDB[(RDB<br>MySQL/SQLite<br>定期/時刻指定/backupジョブ)]
    end

    Storage --- Redis
    Storage --- RDB

    subgraph "ワーカー処理"
    Worker --> Runner1[Runner<br>COMMAND]
    Worker --> Runner2[Runner<br>HTTP_REQUEST]
    Worker --> Runner3[Runner<br>その他組込みRunner]
    Worker --> RunnerP[Plugin Runner<br>カスタム拡張]
    end
```

## 主な機能

### ジョブ管理機能
- ジョブキューとして利用できるストレージ: 状況に応じてRedis、RDB（MySQLまたはSQLite）を使いわける
- ジョブ実行失敗時のリトライ機能: リトライ回数や間隔の設定（Exponential backoff 他）
- 指定時刻実行が可能です

### 結果取得と通知
- 2種類のジョブ実行結果の取得方法: 直接取得（DIRECT）、結果取得しない（NONE）
- リアルタイム結果通知機能（broadcast_results）: 複数クライアントへの結果配信、ストリーミング取得（詳細は[streaming.md](manual/ja/src/streaming.md)を参照）

### 実行環境とスケーラビリティ
- ジョブ実行チャネルの設定とチャネル毎の並列実行数の設定
  - 例えば、GPUチャネルでは並列度1で実行、通常チャネルでは並列度4で実行などの設定が可能
  - 各ワーカーサーバではチャンネルと並列度を指定してジョブ処理できるので、ジョブの実行サーバと並列度を調整可能

### 拡張機能
- プラグインによる実行ジョブ内容（Runner）の拡張
- Model Context Protocol (MCP) プロキシ機能: MCPサーバーで提供されるLLMや各種ツールをRunner経由で利用可能
- LLM統合: テキスト生成やツール呼び出し付きチャット（詳細は[llm.md](manual/ja/src/llm.md)を参照）
- ワークフロー機能: 複数のジョブを連携して実行（詳細は[workflow.md](manual/ja/src/workflow.md)を参照）

## インストール

ビルド済みバイナリを各 [GitHub Release](https://github.com/jobworkerp-rs/jobworkerp-rs/releases) に添付しています。
SQLite 版 (スタンドアロン構成) です。MySQL を使う場合は `--features mysql` でビルドするか、コンテナイメージを使ってください。

| Asset | 動作要件 |
|---|---|
| `jobworkerp-x86_64-unknown-linux-gnu.tar.gz` | x86_64 の Linux。glibc 2.39 以上と GCC 14 以降の libstdc++ が必要 (Ubuntu 24.04、Debian 13、RHEL 10 など) |
| `jobworkerp-aarch64-unknown-linux-gnu.tar.gz` | aarch64 の Linux。要件は同上 |
| `jobworkerp-aarch64-apple-darwin.tar.gz` | Apple Silicon の macOS 11 以降 |

PLUGIN runner が plugin を `dlopen` で読み込むため、Linux 版はシステムの glibc を動的リンクしています。plugin は同じか古い glibc の環境でビルドしてください。古いディストリビューションではコンテナイメージを使うか、ソースからビルドしてください。

各アーカイブには、バイナリ (`all-in-one`, `worker`, `grpc-front`, `mcp-http`, `mcp-stdio`, `ag-ui-http`, `ag-ui-http-async`, `agent-server`)、`LICENSE-MIT`、`LICENSE-APACHE`、`THIRD-PARTY-LICENSES.txt`、README、設定例の `dot.env` が入っています。同じ Release の `SHA256SUMS` でダウンロードを検証し、必要に応じて GitHub CLI でビルドの provenance も検証できます。

```text
sha256sum --ignore-missing -c SHA256SUMS
gh attestation verify jobworkerp-<target>.tar.gz --repo jobworkerp-rs/jobworkerp-rs
tar -xzf jobworkerp-<target>.tar.gz
jobworkerp-<target>/all-in-one --version
```

macOS では、ダウンロードした asset を `shasum` で確認します。

```text
grep ' jobworkerp-aarch64-apple-darwin.tar.gz$' SHA256SUMS | shasum -a 256 -c
```

macOS 版は ad-hoc 署名のみで notarize していません。ブラウザでのダウンロードが Gatekeeper に止められる場合は、`curl` でダウンロードするか、`xattr -d com.apple.quarantine` で quarantine 属性を外してください。

実行するディレクトリに `dot.env` を `.env` としてコピーし、環境に合わせて編集してください。

## クイックスタート

### ビルドと起動

```shell
# submodule を取得する（cargo のビルドにも Docker の image にも要る）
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

# バイナリのバージョンを表示 (どのバイナリも --version を受け付ける)
$ ./target/release/all-in-one --version
```

### Docker環境での実行

```shell
# docker-compose で起動
$ docker-compose up

# スケーラブル構成で起動（本番環境向け）
$ docker-compose -f docker-compose-scalable.yml up --scale worker=3

# Agent Server を別のコンテナで加える（token の設定は agent-server/README.md を参照）
$ docker-compose -f docker-compose-scalable.yml --profile agent up
```

### ローカルでのDockerイメージビルド

all-in-oneイメージ用に2つのDockerfileがあります：

| Dockerfile | 用途 | 説明 |
|------------|------|------|
| `Dockerfile` | CI / デモ配布用 | 事前にビルドされた `./target/release/all-in-one` が必要。GitHub Actionsでのイメージ公開やビルド済みバイナリがある環境向け。 |
| `Dockerfile.full` | ローカル開発・テスト用 | フルマルチステージビルド。RustバイナリとAdmin UIの両方をDocker内でビルド。事前ビルド不要。 |

```shell
# オプション1: ビルド済みバイナリを使用 (Dockerfile)
# まずRustバイナリをローカルでビルド
$ cargo build --release
# イメージに同梱する依存ライセンス一覧を生成
# (cargo-about が必要: https://github.com/sutr-app/portable-binary-release の
#  scripts/install-cargo-about.sh で取得し CARGO_ABOUT を設定)
$ bash scripts/generate-third-party-licenses.sh THIRD-PARTY-LICENSES.txt
# Dockerイメージをビルド
$ docker build -t jobworkerp-all-in-one .

# オプション2: Docker内でフルビルド (Dockerfile.full)
# 事前ビルド不要 - すべてDocker内でビルドされます
$ docker build -f Dockerfile.full -t jobworkerp-all-in-one .

# コンテナを実行
# - ポート8080: Admin UI (nginx + MCP/AG-UIリバースプロキシ)
# - ポート9000: gRPC / gRPC-Web
# - ポート8000: MCP Server (直接アクセス)
# - ポート8001: AG-UI Server (直接アクセス)
# - docker.sock: ホストのDockerデーモンをマウント (DOCKERランナー用)
$ docker run -p 8080:8080 -p 9000:9000 -p 8000:8000 -p 8001:8001 \
  -v /var/run/docker.sock:/var/run/docker.sock \
  jobworkerp-all-in-one
```

gRPC を公開する環境では `AUTH_TOKEN` を設定してください。`AUTH_TOKEN` 設定時は、すべての業務 gRPC サービス（Worker, Runner, Job, JobResult, JobProcessingStatus, JobRestore, FunctionSet, Function, WorkerInstance, Plugin。参照系 RPC を含む）で metadata header `jobworkerp-auth: <AUTH_TOKEN>` が必要です。gRPC の health check と server reflection だけは対象外です。**Admin UI を使う場合は `AUTH_TOKEN` を設定しないでください**: 同梱の Admin UI クライアントはこのヘッダをまだ送信しないため、Admin UI からのすべての呼び出しが `Unauthenticated` で失敗します。Admin UI が認証ヘッダに対応するまでは `AUTH_TOKEN` を未設定のままにしてください。

**ポート構成:**

| ポート | サービス | アクセスURL |
|--------|----------|-------------|
| 8080 | Admin UI (nginx) | `http://localhost:8080` |
| 9000 | gRPC / gRPC-Web | `http://localhost:9000` |
| 8000 | MCP Server | `http://localhost:8000/mcp` |
| 8001 | AG-UI Server | `http://localhost:8001/ag-ui/run` |

nginx経由でのプロキシアクセスも可能: `http://localhost:8080/mcp`, `http://localhost:8080/ag-ui/`

Admin UI は別オリジンとなるポート9000の gRPC-Web を呼び出すため、イメージには `GRPC_WEB_ALLOWED_ORIGINS=http://localhost:8080` を設定しています。別のホスト名やポートで Admin UI を開く場合は、そのオリジンを `GRPC_WEB_ALLOWED_ORIGINS` に設定してください（例: `-e GRPC_WEB_ALLOWED_ORIGINS=http://myhost:8080`）。詳細は [gRPC-Web API](manual/ja/src/grpc-web-api.md) を参照してください。

> **注意**: `Dockerfile.full`はビルドに時間がかかりますが、ローカルにRustツールチェーンが不要なため、ローカル開発・テスト時に便利です。

### クライアントによる実行例

[jobworkerp-client](https://github.com/jobworkerp-rs/jobworkerp-client-rs)をつかって以下のようにworkerの作成・取得、jobのenqueue、処理結果の取得が可能です。

#### セットアップ

```shell
# clone
$ git clone https://github.com/jobworkerp-rs/jobworkerp-client-rs
$ cd jobworkerp-client-rs

# build
$ cargo build --release

# run (show help)
$ ./target/release/jobworkerp-client

# list runner (need launching jobworkerp-rs in http://localhost:9000(default))
$ ./target/release/jobworkerp-client runner list
```

#### 通常ジョブ実行（結果直接取得）

```shell
# create worker (specify runner id from runner list)
1. $ ./target/release/jobworkerp-client worker create --name "ExampleRequest" --description "" --runner-id 2 --settings '{"base_url":"https://www.example.com/search"}' --response-type DIRECT

# enqueue job
# specify worker_id value or worker name created by `worker create` (command 1. response)
2-1. $ ./target/release/jobworkerp-client job enqueue --worker 1 --args '{"headers":[],"method":"GET","path":"/search","queries":[{"key":"q","value":"test"}]}'
2-2. $ ./target/release/jobworkerp-client job enqueue --worker "ExampleRequest" --args '{"headers":[],"method":"GET","path":"/search","queries":[{"key":"q","value":"test"}]}'
```

#### リアルタイム結果通知ジョブ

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

#### 定期実行ジョブ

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

## 機能詳細

### 組み込みRunner機能

worker_runnerに組み込み定義されている機能を以下に記載します。
各機能のworker.runner_settings、job.argsにはprotobufでそれぞれの機能に必要な値を設定します。[protobuf定義](runner/protobuf/jobworkerp/runner)は[RunnerService](proto/protobuf/jobworkerp/service/runner.proto)によりrunner.data.runner_settings_proto, runner.data.job_arg_protoとして取得可能です。

| Runner ID | 名称 | 説明 | 設定項目 |
|----------|------|------|---------|
| COMMAND | コマンド実行 | シェルコマンドを実行 | worker.runner_settings: コマンド名, job.args: 引数配列 |
| PYTHON_COMMAND | pythonコマンド実行 | uvを利用したpython script実行 | worker.runner_settings: uv環境設定, job.args: python script、入力など |
| HTTP_REQUEST | HTTPリクエスト | reqwestによるHTTP通信 | worker.runner_settings: base URL, job.args: headers, method, body, path など |
| GRPC | gRPC通信（マルチメソッド） | gRPC unary/streamingリクエスト | worker.runner_settings: URL+接続設定, job.args: method, request, metadata |
| DOCKER | Dockerコンテナ実行 | docker run相当 | worker.runner_settings: FromImage/Tag, job.args: Image/Cmd など |
| LLM | LLM実行（マルチメソッド） | 各種LLMを外部サーバ経由で利用 | 詳細は[llm.md](manual/ja/src/llm.md)を参照 |
| WORKFLOW | ワークフロー実行（マルチメソッド） | 複数のジョブを定義された順序で実行 | 詳細は[workflow.md](manual/ja/src/workflow.md)を参照 |

### ジョブキュー種別

環境変数`STORAGE_TYPE`で全体の動作モードを設定します：

- **Standalone**: 即時ジョブは memory(mpsc, mpmc channel) 、時刻指定ジョブなどはrdb(sqlite, mysql)に格納するためシングルインスタンスでの実行のみサポート
- **Scalable**: 即時ジョブは redis 、時刻指定ジョブなどはrdb(sqlite, mysql)に格納するためgrpc-front、workerをそれぞれ複数台で構成することができる
  - cargoでのビルド時に `--features mysql` を付けてビルドする必要があります

worker.queue_typeでは個別のジョブキュー種別を指定します：

- **NORMAL**: 即時実行ジョブ(時刻指定のない通常のジョブ)はchannel (redis) に、定期実行や時刻指定ジョブはdbに格納
- **WITH_BACKUP**: 即時実行ジョブをchannelとrdbの両方に格納する(障害時にrdb内のジョブをリストアできる)
- **DB_ONLY**: 即時実行ジョブもrdbのみに格納する (実行が遅くなることがある)

### 結果の格納と取得

#### 結果の格納
- worker.data.store_success、worker.data.store_failureの指定により実行成功、失敗時にrdb(job_resultテーブル) に保存
- ストリーミングジョブの結果は stream 終了後に確定する。stream の End がエラー（`Trailer.error`）を報告した場合は失敗として保存される（成功のみ保存する設定では削除される）
- [JobResultService](proto/protobuf/jobworkerp/service/job_result.proto)で実行後に参照できます

#### 結果の取得方法

worker.response_typeにより以下の取得方法があります：

- **結果取得なし (NO_RESULT)**: (デフォルト値) Job IDがレスポンスで返される。結果を格納している場合はjobの終了後に [JobResultService/FindListByJobId](proto/protobuf/jobworkerp/service/job_result.proto) をつかって取得できる。
- **直接取得(DIRECT)**: enqueueリクエストで実行完了まで待ち、そのレスポンスとして直接結果が得られる。(結果を格納していない場合はリクエストしたクライアントのみ結果を取得可能)

また、worker.data.broadcast_resultsを有効にすると:

- 実行結果の即時通知: enqueue後、[job_result](proto/protobuf/jobworkerp/service/job_result.proto)サービスのListenを使って実行終了後すぐに結果を取得できる。(ロングポーリング方式)
  - 複数のクライアントがListenして全クライアントが同じ結果を得ることができます (Redis pubsubでの伝達)
  - 使用例は「クライアントによる実行例」セクションの「リアルタイム結果通知ジョブ」を参照してください
- 特定workerの実行結果をストリームとして取得しつづけられます (JobResultService.ListenByWorker)

### MCPプロキシ機能

Model Context Protocol (MCP) は、LLMアプリケーションとツール間の標準通信プロトコルです。jobworkerp-rsのMCPプロキシ機能を使用することで、以下のことが可能になります：

- 各種MCPサーバーが提供する機能（LLM、時間情報取得、Webページ取得など）をRunnerとして実行
- 非同期ジョブとしてMCPツールを実行し、結果を取得
- 複数のMCPサーバーを設定し、異なるツールをそれぞれ利用

#### MCPサーバー設定

MCPサーバーの設定はTOMLファイルで行います。以下は設定例です：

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

# SSEプロトコルの例
#[[server]]
#name = "test-server"
#protocol = "sse"
#url = "http://localhost:8080"
```

設定ファイルは環境変数 `MCP_CONFIG` に指定したパスに配置します。環境変数を設定していない場合は、デフォルトで `mcp-settings.toml` が使用されます。(無い場合は無視されます)

#### MCPプロキシの使用例

1. MCPサーバー設定ファイルを準備する
2. worker作成時にrunner_idに特定のMCPサーバーの数値IDを指定（`jobworkerp-client runner list` コマンドで利用可能なMCPサーバーを確認できます）
3. ジョブ実行時に`--using`（gRPCでは`JobRequest.using`。ツールが1つだけのサーバーでは省略可）でツール名を指定し、ツールの引数をそのままJSONで渡す

```shell
# まず利用可能なrunner-idを確認する
$ ./target/release/jobworkerp-client runner list
# ここで特定のMCPサーバーのIDを確認（例: 3 が "time" サーバー）

# MCPサーバーを使用するワーカーを作成（例：時間情報取得）
# runner-idには上記で確認したMCPサーバーのID番号を指定
$ ./target/release/jobworkerp-client worker create --name "TimeInfo" --description "" --runner-id <runner id> --response-type DIRECT --settings '' --use-static

# ジョブを実行して現在の時間情報を取得
$ ./target/release/jobworkerp-client job enqueue --worker "TimeInfo" --using get_current_time --args '{"timezone":"Asia/Tokyo"}'

# Webページ取得の例
$ ./target/release/jobworkerp-client worker create --name "WebFetch" --description "" --response-type DIRECT --settings '' --runner-id <runner id>
$ ./target/release/jobworkerp-client job enqueue --worker "WebFetch" --using fetch --args '{"url":"https://example.com"}'
```

MCPサーバーからの応答はジョブ結果として取得でき、response_typeの設定に従って直接または非同期に処理できます。

> **注意**: PYTHON_COMMANDやMCPサーバプロキシによるMCPサーバツールの実行(stdio)など初期化に時間がかかるRunnerは、worker作成時に`use_static`オプションを`true`に設定することで、ツール実行ごとにMCPサーバプロセスを初期化することなく再利用できます。これによりメモリ使用量は増加しますが、実行速度が向上します。

詳細なMCPプロトコル仕様については、[公式ドキュメント](https://modelcontextprotocol.io/)を参照してください。
上記で利用しているMCPサーバサンプルに関しては [公式ドキュメント](https://github.com/modelcontextprotocol/servers)を参照してください。

## 設定と環境変数

- 特に単位を明記していない時間項目の単位はミリ秒

### worker設定パラメータ

- **run_after_time**: ジョブの実行時刻 (epoch time)
- **timeout**：タイムアウト時間
- **worker.periodic_interval**: 繰り返しジョブ実行 (1以上の指定)
- **worker.retry_policy**: job実行失敗時のリトライ方式(RetryType: CONSTANT、LINEAR、EXPONENTIAL)、最大回数(max_retry)、最大時間間隔(max_interval)などを指定
- **worker.next_workers**: ジョブの実行完了後にその結果を引数として別のworkerを実行 (worker.idをカンマ区切りで指定)
  - 結果の値をそのままjob_argとして指定して処理可能なworkerを指定する必要がある
- **worker.use_static**: runnerプロセスを並列度の分だけstaticに確保することが可能 (実行runerをpoolingして初期化を都度行わない)
- **worker.broadcast_results**: ジョブ実行結果をリアルタイムに通知する機能を有効化 (true/false)
  - 複数のクライアントが同時に結果を取得可能になる (Redis pubsubを使用)

### RDB設定

データベーススキーマ：
- [MySQL schema（適用済み完成形の参照）](infra/sql/mysql/schema.sql)
- [SQLite schema（参照用）](infra/sql/sqlite/schema.sql)

SQLite は起動時に `infra/sql/migrations/sqlite` の正規 migration を自動適用します。
参照用の完成スキーマである `schema.sql` を手動適用しないでください。既存 DB の更新前に
[migration 手順](infra/sql/migrations/README.md)を確認してください。MySQL は手動適用で、
復旧用スキーマ追加前の既存 MySQL に対しては
`infra/sql/migrations/mysql` の差分を番号順に適用します。

(runnerテーブルには組み込み機能としての固定レコードが存在します)

### 環境変数一覧

(具体例は[dot.env](dot.env)ファイルを参照)

| カテゴリ | 環境変数名 | 説明 | デフォルト値 |
|---------|------------|------|-------------|
| **実行runner設定** | PLUGINS_RUNNER_DIR | プラグイン格納ディレクトリ | ./ |
| | DOCKER_GID | DockerグループID (DockerRunner用) | - |
| **ジョブキュー設定** | WORKER_DEFAULT_CONCURRENCY | デフォルトチャンネルの並列度（`0`で無効化） | CPU コア数 |
| | WORKER_DEFAULT_CHANNEL_DISABLED | デフォルトチャンネルを明示的に無効化（並列度より優先） | false |
| | WORKER_CHANNELS | 追加ジョブキューチャンネルの名称(カンマ区切り) | - |
| | WORKER_CHANNEL_CONCURRENCIES | 追加ジョブキューチャンネルの並列度(カンマ区切り) | - |
| **ログ設定** | LOG_LEVEL | ログレベル(trace, debug, info, warn, error) | info |
| | LOG_FILE_DIR | ログ出力ディレクトリ | - |
| | LOG_USE_JSON | ログ出力をJSON形式で実施するか(boolean) | false |
| | LOG_USE_STDOUT | ログ出力を標準出力するか(boolean) | true |
| | OTLP_ADDR | otlpによるリクエストメトリクスの取得 | - |
| **ストレージ設定** | STORAGE_TYPE | Standalone: 単一インスタンス、Scalable: 複数インスタンス | Standalone |
| | JOB_QUEUE_EXPIRE_JOB_RESULT_SECONDS | worker.broadcast_results=trueの場合の最大待ち時間 | 3600 |
| | JOB_QUEUE_FETCH_INTERVAL | rdbに格納されたjobの定期fetch間隔 | 1000 |
| | STORAGE_RESTORE_AT_STARTUP | クラッシュ後のジョブ復旧フラグ | false |
| **GRPC設定** | GRPC_ADDR | grpcサーバアドレス:ポート | 0.0.0.0:9000 |
| | USE_GRPC_WEB | grpcサーバでgRPC webを利用するか(boolean) | false |
| | GRPC_WEB_ALLOWED_ORIGINS | ブラウザからgRPC-Webを呼び出せるオリジン(CORS)のカンマ区切りリスト。`*`で全オリジン許可(開発用のみ)。未設定の場合は他オリジンからのアクセスを許可しない。USE_GRPC_WEBがtrueのときのみ有効 | (未設定) |
| | AUTH_TOKEN | 設定時、health / reflection を除くすべての gRPC サービスで `jobworkerp-auth` metadata として要求されるトークン | - |
| **MCP設定** | MCP_CONFIG | MCPサーバー設定ファイルパス | mcp-settings.toml |
| **ワーカーインスタンス設定** | WORKER_INSTANCE_ENABLED | ワーカーインスタンス登録の有効/無効 | true |
| | WORKER_INSTANCE_HEARTBEAT_INTERVAL_SEC | ハートビート間隔 | 30 |
| | WORKER_INSTANCE_TIMEOUT_SEC | 非アクティブタイムアウト (Scalableモードのみ) | 90 |

## 拡張と開発

### プラグイン開発

- [Runner trait](infra/src/infra/runner/plugins.rs) をdylibとして実装する
  - 環境変数 `PLUGINS_RUNNER_DIR` に指定したディレクトリ内に配置することでrunnerとして登録される
  - または、V2 のプラグインを `PluginService`（オプトイン）で動いているサーバーに送る：[gRPC によるプラグインのインストール](manual/ja/src/plugin-install.md)を参照
  - 実装例：[HelloPlugin](plugins/hello_runner/src/lib.rs)

### エラーコード

TBD

## 運用上の注意点

- 定期実行ジョブのperiodic(繰り返しの時間(ミリ秒))の指定として.env のJOB_QUEUE_FETCH_INTERVAL(rdbへの定期ジョブ取得クエリ間隔)より短かい指定はできません
  - 時刻指定ジョブについてはrdbからプリフェッチをするためfetchと実行時間にずれがある場合にでも時間通りの実行になります
- workerはSIGINT (Ctrl + c) シグナルにより実行中のjobの実行終了を待って終了します
- id (job idなど)にはsnowflakeを利用、マシンidとして10bit各ホストのIPv4アドレスのホスト部を利用しているため、10bitを越えるホスト部を持つサブネットでの運用あるいは異なるサブネットで同一ホスト部を持つようなインスタンスを利用するような運用は避けてください。(重複したjob idを払いだす可能性があります)
- worker.type = DOCKER をk8s環境上のworkerで実行する場合にはDocker Outside Of Dockerの設定あるいはDocker in Dockerの設定が必要になります (未テストです)
- runner plugin内の処理でpanicを起こすとworkerプロセス自体が落ちます。そのためworkerはsupervisordやkubernetes deploymentなどの耐障害性のある運用をすることが推奨されます。(C-unwind の適用検討は今後の課題です)

## ライセンス

以下のいずれかを選択して利用できます。

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

明示的に別段の意思表示をしない限り、本プロジェクトに取り込むことを意図して提出された寄稿 (Apache-2.0 ライセンスの定義による) は、追加の条件なしに上記の dual license で提供されるものとします。
