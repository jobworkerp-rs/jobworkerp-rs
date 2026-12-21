# 組み込みRunner機能

worker_runnerに組み込み定義されている機能を以下に記載します。
各機能のworker.runner_settings、job.argsにはprotobufでそれぞれの機能に必要な値を設定します。[protobuf定義](https://github.com/jobworkerp-rs/jobworkerp-rs/tree/main/runner/protobuf/jobworkerp/runner)は[RunnerService](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/proto/protobuf/jobworkerp/service/runner.proto)によりrunner.data.runner_settings_protoとして取得可能です。メソッドごとの引数・結果スキーマはrunner.data.method_proto_mapから取得できます。

| Runner ID | 名称 | 説明 | 設定項目 |
|----------|------|------|---------|
| COMMAND | コマンド実行（マルチメソッド） | Worker ホスト上で実行ファイルを直接起動（シェル構文は自動解釈しない）。`run_with_client` で対話端末として実行 | worker.runner_settings: `default_stream_timeout_ms`、`env_options`（どちらも任意）, job.args: コマンド名・引数配列。worker.using: "run"（既定）、"run_with_client"（[COMMAND runner のメソッド](#command-runner-のメソッド)） |
| PYTHON_COMMAND | pythonコマンド実行 | uvを利用したpython script実行 | worker.runner_settings: uv環境設定, job.args: python script、入力など |
| HTTP_REQUEST | HTTPリクエスト | reqwestによるHTTP通信 | worker.runner_settings: base URL, job.args: headers, method, body, path など |
| GRPC | gRPC通信（マルチメソッド） | gRPC unaryおよびサーバストリーミングリクエスト | worker.runner_settings: host, port, TLS設定, デフォルトmethod/metadata/timeout/as_json/proto（すべて任意）等, job.args: method, request, metadata, timeout, as_json, proto（settings側で設定時はすべて省略可）。proto指定時はリフレクション無しでJSON/protobuf変換可能。worker.using: "unary" or "streaming" |
| DOCKER | Dockerコンテナ実行（マルチメソッド） | docker run相当。`run_stream` で出力を逐次取得、`run_with_client` で対話端末として実行 | worker.runner_settings: FromImage/Tag など, job.args: Image/Cmd など。worker.using: "run"（既定）、"run_stream"、"run_with_client"（[DOCKER runner のメソッド](#docker-runner-のメソッド)） |
| SANDBOX | microVM コマンド実行 | microsandbox による隔離 VM 内での一回実行・対話実行 | 詳細は [SANDBOX Runner](sandbox.md) を参照 |
| LLM | LLM実行（マルチメソッド） | 各種LLMを外部サーバ経由で利用 | 詳細は[LLM](../llm.md)を参照 |
| WORKFLOW | ワークフロー実行（マルチメソッド） | 複数のジョブを定義された順序で実行 | 詳細は[ワークフロー](../workflow.md)を参照 |
| MCP_SERVER | MCPサーバーツール実行 | MCPサーバーのツールを実行 | 詳細は[MCPプロキシ](mcp-proxy.md)を参照 |
| FUNCTION_SET_SELECTOR | FunctionSet一覧 | LLMのツール選択支援のために利用可能なFunctionSetをツール概要付きで一覧表示 | - |

## ストリーミング実行時の失敗

ストリーミング実行の失敗は End の `Trailer.error` で返します。判定規則と code の一覧は[ストリーミング — ストリームエラー契約](../streaming.md#ストリームエラー契約)を参照してください。主な Runner の扱いは次のとおりです。

| Runner | End に `error` を設定する失敗 | 結果データとして返す（`error` なし） |
|---|---|---|
| COMMAND | 起動失敗、stdout/stderr を取得できない、stdin 書き込み失敗（`EXECUTION_FAILED`）。`treat_nonzero_as_error=true` での非 0 終了（`EXECUTION_FAILED`）。キャンセル（`CANCELLED`）。`run_with_client` の `stream_timeout_ms` の超過（`TIMEOUT`） | `treat_nonzero_as_error=false` での非 0 終了 |
| HTTP_REQUEST | 接続失敗や本文受信の途中失敗（`TRANSPORT_FAILED`）。不正な method / URL（`INVALID_ARGUMENT`）。キャンセル（`CANCELLED`） | HTTP の 4xx/5xx 応答 |
| GRPC | キャンセル（`CANCELLED`。End の `grpc-status` metadata も維持） | 下流サービスの非 OK status（`grpc-status` / `grpc-message` metadata） |
| LLM | プロバイダのストリームの中断、終端の結果が届く前の終了（`PROVIDER_STREAM_FAILED`）。キャンセル（`CANCELLED`） | — |
| WORKFLOW | workflow の実行エラー（`EXECUTION_FAILED`。Faulted の `WorkflowResult` Data の後に送る） | Faulted / Cancelled の結果 |
| MCP_SERVER | ツール呼び出しの失敗（`EXECUTION_FAILED`）。キャンセル（`CANCELLED`） | ツールの `is_error` |
| Plugin | plugin の `run_stream` のエラー（`EXECUTION_FAILED`）。キャンセル（`CANCELLED`） | — |
| DOCKER（`run_stream` / `run_with_client`） | `treat_nonzero_as_error=true` での非 0 終了（`EXECUTION_FAILED`。exit の Data の後に送る）。終了後のコンテナ削除の失敗（`EXECUTION_FAILED`）。キャンセル（`CANCELLED`）。`stream_timeout_ms` の超過（`TIMEOUT`） | `treat_nonzero_as_error=false` での非 0 終了 |

Worker の `JobData.timeout` による stream の idle timeout は、どの Runner でも `TIMEOUT` になります。ただし、クライアントの入力を待つ `run_with_client`（SANDBOX、DOCKER、COMMAND）には idle timeout がかかりません。

## COMMAND runner のメソッド

| メソッド（`using`） | 出力 | 引数 | 結果 |
|---|---|---|---|
| `run`（既定） | 非ストリーミング・ストリーミングの両方 | `CommandArgs` | `CommandResult`。ストリーミングでは行ごとに届きます |
| `run_with_client` | ストリーミングのみ。`EnqueueWithClientStream` でだけ実行できます | `CommandSessionArgs` | `CommandStreamResult`。出力は `output`（`stream` は常に `stdout`、`data` は生のバイト列）として届いた時点で返り、最後に `exit`（`exitCode`、`executionTimeMs`、`startedAt`、`maxMemoryUsageKb`）と End が届きます |

`using` を指定しない場合と空文字列の場合は `run` として実行します。存在しないメソッド名を指定したジョブは、入力パラメータのエラーで失敗します（以前は `run` として実行していました）。

`run` で `stdin` を指定しない場合、コマンドの標準入力は `/dev/null` になります。標準入力を読むコマンドはすぐに入力の終わりを受け取ります（以前は Worker の標準入力を引き継いでいました）。入力をファイルの引数で受け取る PYTHON_COMMAND のスクリプトも同じです。

`run` はコマンドを新しいセッションで起動します。ジョブの取り消しや timeout では、コマンドが起動したプロセス（孫以下を含む）も止めます。セッションの全プロセスに SIGTERM を送り、猶予の後に残っているものに SIGKILL を送ります（猶予は非ストリーミングの取り消しで 5 秒、ストリーミングを外から取り消したときは 500ms）。stdin を書いている間の取り消しと、ジョブの処理が途中で破棄されたとき（ストリームを途中で手放したときなど）は、猶予なしで止めます。コマンドが正常に終わったときは何も止めないので、デーモンを起動して終わるコマンドも使えます。

- コマンドには制御端末がありません。`/dev/tty` を開くコマンド（ssh や git の認証の入力など）は、止まったまま timeout を待つのではなく、すぐに失敗します。
- 自分で `setsid` などを使ってセッションを抜けたプロセスは止められません。
- 孫が標準出力を開いたままだと、コマンドが終わっても出力の読み取りは終わりません（これまでと同じ）。
- 端末の前面で Worker を動かしているとき、Ctrl-C はコマンドに届きません（以前は届いていました）。Worker は新しいジョブの取得をやめ、実行中のコマンドが終わるのを待ちます。k8s や systemd の下での停止の挙動は変わりません。

### 起動したプロセスの環境変数

COMMAND が起動するプロセスは、Worker の環境変数のうち次の基本の集合だけを引き継ぎます（`run` と `run_with_client` の両方。以前はすべて引き継いでいました）。

`PATH`、`HOME`、`USER`、`LOGNAME`、`SHELL`、`LANG`、`LANGUAGE`、`LC_*`、`TZ`、`TMPDIR`、`TERM`、`XDG_RUNTIME_DIR`、`XDG_CONFIG_HOME`、`XDG_CACHE_HOME`、`XDG_DATA_HOME`、`SSL_CERT_FILE`、`SSL_CERT_DIR`

ほかの変数は `worker.runner_settings`（`CommandRunnerSettings`）の `env_options` で指定します。job の args では指定できません。PYTHON_COMMAND も同じ `env_options` を使います（[スクリプトと uv の環境変数](#スクリプトと-uv-の環境変数)）。

| 項目 | 意味 |
|---|---|
| `env_options.inherit_names` | 基本の集合に加えて引き継ぐ変数の名前。末尾の `*` は前方一致です（例: `DOCKER_*`）。`*` はほかの位置には書けません |
| `env_options.vars` | 設定する変数。引き継いだ値より優先します。ここで `PATH` を設定すると、コマンドもその `PATH` から探します |
| `env_options.inherit_all` | `true` なら Worker の環境変数をすべて引き継ぎます（以前の挙動） |

```json
{
  "env_options": {
    "inherit_names": ["HTTP_PROXY", "DOCKER_*"],
    "vars": { "LANG": "C.UTF-8" }
  }
}
```

- proxy の変数（`HTTP_PROXY` など）、`SSH_AUTH_SOCK`、`GIT_CONFIG_*` は認証情報を含むことがあるので、基本の集合に入れていません。必要なコマンドでは `inherit_names` に書いてください。
- `vars` は Worker の settings として保存されます。秘密は Worker の環境変数に置き、`inherit_names` で名前だけを指定してください。
- 空の名前、`*` だけの名前、`=` や NUL を含む名前、NUL を含む値を書いた settings は、Worker の作成・更新（一時 Worker を含む）が入力パラメータのエラーになります。すでに保存されている Worker では、ジョブが同じエラーで失敗します。
- `run_with_client` は自分の端末でプロセスを起動するので、基本の集合の `TERM` は引き継ぎません。`TERM` は、`vars`、`inherit_names`、`inherit_all` で与えない限り `xterm` です。
- workflow の `run.runner` では、`settings` に同じ `env_options` を書けます。`run.shell` では `environment` と `inheritEnvironmentNames` で指定します（[公式Open Workflow仕様との違い](../workflow.md#公式open-workflow仕様との違い)の「`run.shell` / `run.script` の環境変数」）。
- これは起動したプロセスから Worker の環境変数を隠す機能で、信頼しない呼び出し側から Worker を守るものではありません。実行するコマンドは呼び出し側が決めますし、runner を直接実行する経路（FunctionService の `runner_name` など）では settings も呼び出し側が決めます。また、Worker の実行ユーザーが読めるファイル（トークンのファイル、`~/.docker/config.json`、`~/.git-credentials`、`XDG_RUNTIME_DIR` の下のソケットなど）は隠せません。

### run_with_client（Worker ホストの対話端末）

`run_with_client` は、Worker ホスト上でプロセスを疑似端末（pty）に接続して起動し、`EnqueueWithClientStream` で送られた入力（feed）をその stdin へ書き込み、出力を逐次返します。シェルや REPL を対話的に操作できます。DOCKER と SANDBOX の `run_with_client` と同じ手順で使えます。

- 引数は `CommandSessionArgs` です。`command`、`args`、`working_dir`、`treat_nonzero_as_error`、`success_exit_codes`、`with_memory_monitoring` は `CommandArgs` と同じ意味です。`stdin` はありません（入力は feed で送ります）。`with_memory_monitoring` が測るのは起動したプロセスだけで、そこから起動されたプロセスのメモリは含みません。
- 端末で実行するので、stdout と stderr は併合され、入力のエコーが出力に含まれ、改行は `\r\n` になります。端末を検出したプログラムは行ごとに出力するので、プロンプトなども入力を待つ間に届きます。`TERM` は、settings で与えない限り `xterm` です（[起動したプロセスの環境変数](#起動したプロセスの環境変数)）。
- final の feed を受けると、その内容を書き込んだ後に EOT（`0x04`）を二回送ります。行の先頭の EOT は、シェルや `cat` などの行単位で読むプログラムには入力の終わりになります。端末自体は閉じません。raw mode のプログラムは EOT では終わらないので、プログラム自身で終了させるか、キャンセルか `stream_timeout_ms` で止めてください。
- 入力は端末の行規則（line discipline）を通ります。行単位の入力（canonical mode）では、改行のない一行は 4095 バイトまでで、超えた分は捨てられます。`0x03` は SIGINT、`0x1a` は SIGTSTP、`0x1c` は SIGQUIT になり、`0x7f` などは行の編集として扱われます。バイト列をそのまま渡すには、プロセスの側で `stty raw` などにしてください。
- 端末の初期サイズは `tty_rows` と `tty_cols`（両方を指定、1〜65535）で指定します。端末を作るときに設定するので、プロセスの最初の出力から反映されます。セッション中のサイズ変更には対応していません。
- 入力を待つ間は出力が止まるので、`JobData.timeout` による出力の間隔の上限はかかりません。セッション全体の上限は `stream_timeout_ms`、未指定なら `worker.runner_settings.default_stream_timeout_ms` で指定します（ミリ秒、正の値。両方とも未指定なら上限なし）。超えるとプロセスを止めて `TIMEOUT` で終わります。放置されたセッションが残らないよう、上限を決めておくことを勧めます。
- 起動したプロセスが終わると、端末に残った出力を読み切ってから（出力が続く場合も最大 2 秒で）セッションを終えます。このとき、同じ端末のセッションに残っているプロセス（シェルのバックグラウンドジョブなど）も止めます。キャンセル、時間上限の超過、stream の切断でも、セッションのすべてのプロセスを止めます（SIGTERM を送り、短い猶予の後に SIGKILL）。ただし、`setsid` などで別のセッションに移ったプロセスは止まりません。止めたプロセスのうち親が先に終わったものは PID 1 が回収するので、コンテナで Worker を PID 1 として動かす場合は、init（`docker run --init` や tini など）の下で動かしてください。そうしないと、止めたプロセスが zombie として残ります。
- static の Worker（`use_static=true`）では、セッションの間 pool の枠を一つ占有するので、同時セッション数は channel concurrency までです。
- `run_with_client` のジョブは retry されません。また、workflow、function（LLM のツール呼び出し、MCP サーバーのツール）など `EnqueueWithClientStream` 以外の経路からは実行できず、ツールの一覧にも現れません（[ストリーミング](../streaming.md)を参照）。
- Worker の停止は、開いているセッションの終了を待ちません。Worker のプロセスが強制終了（SIGKILL など）された場合は、セッションのプロセスが残ることがあります。

`worker.runner_settings` は `CommandRunnerSettings` です。項目は `default_stream_timeout_ms`（`run_with_client` だけが使います）と、環境変数の `env_options`（[起動したプロセスの環境変数](#起動したプロセスの環境変数)）で、すべて省略できます。settings を持たない既存の Worker も動きますが、起動したプロセスが引き継ぐ環境変数は基本の集合だけになります。`CommandRunnerSettings` として読めない settings を持つ Worker は、作成・更新が入力パラメータのエラーになり、ジョブの実行も失敗します。`default_stream_timeout_ms` に 0 を書いた settings も、作成・更新が入力パラメータのエラーになります。古い形式の settings が残っている場合は、settings を空にしてください。

セキュリティ上の注意: `run_with_client` では、Worker の実行ユーザーの権限を持ち、settings で引き継いだ環境変数を持つ、Worker ホストの対話シェルが得られます。権限は `run` と同じですが、任意のコマンドを対話的に続けて実行できます。COMMAND の Worker は専用のユーザーやホストで動かし、Worker を使える利用者を運用で制限してください。

## DOCKER runner のメソッド

| メソッド（`using`） | 出力 | 結果 |
|---|---|---|
| `run`（既定） | 非ストリーミング | `DockerResult`（stdout / stderr をまとめて返す） |
| `run_stream` | ストリーミングのみ（`EnqueueForStream` など） | `DockerStreamResult`。出力は `output`（`stream` が `stdout` / `stderr`、`data` は生のバイト列）として書き込まれた時点で届き、最後に `exit`（`exitCode`、`executionTimeMs`、`containerId`、`startedAt`）と End が届きます |
| `run_with_client` | ストリーミングのみ。`EnqueueWithClientStream` でだけ実行できます | `DockerStreamResult`（`run_stream` と同じ形）。端末で実行するため、stdout と stderr は併合され、すべて `stdout` の `output` として届きます |

`run_stream` の出力は行単位に区切らず、UTF-8 である必要もありません。ワークフローの `useStreaming: true`、LLM のツール呼び出し、MCP サーバーのツールなど一つの結果が必要な呼び出しでは、stream 全体が `exit.stdout` / `exit.stderr` に全出力を入れた一つの `DockerStreamResult` にまとめられます。

時間の上限:

- `run_stream` では、`JobRequest.timeout`（`JobData.timeout`）は他のストリーミング実行と同じく出力の間隔の上限です。出力のないまま長く動くコマンドでは、0（上限なし）か十分な値を指定してください。
- 実行全体の上限（`run_stream`、`run_with_client`）は `job.args.stream_timeout_ms`、未指定なら `worker.runner_settings.default_stream_timeout_ms` で指定します（ミリ秒、正の値。両方とも未指定なら上限なし）。超えるとプロセスを止めて `TIMEOUT` で終わります。`stream_timeout_ms` は `run` では指定できません。`default_stream_timeout_ms` に 0 を書いた settings は、Worker の作成・更新が入力パラメータのエラーになります。
- `timeout_sec` は Docker API の呼び出しのタイムアウトで、実行時間の上限ではありません。

停止の動作:

- run モード（`use_static=false`）では、キャンセル、時間上限の超過、stream の切断のいずれでも、そのジョブ専用のコンテナを削除します。
- exec モード（`use_static=true`）では、Docker API に exec プロセスを止める手段がないため、常駐コンテナを kill し、次のジョブの前に再起動します（`run` / `run_stream` 共通）。コンテナ ID とファイルシステムは残りますが、メインプロセスは起動し直し、前のジョブが残したバックグラウンドプロセスも止まります。正常に終了したジョブの後には再起動しません。
- Docker からの出力の受信が途中で失敗した場合（接続の切断など）は、出力が欠けていてプロセスも動き続けている可能性があるため、ジョブを失敗とし、上と同じ方法でプロセスを止めます。

### run_with_client（対話端末）

`run_with_client` は、`EnqueueWithClientStream` で送られた入力（feed）を、TTY 付きで起動したプロセスの stdin へ書き込み、出力を逐次返します。コンテナを対話端末として使えます。run モードは引数の image でジョブ専用のコンテナを起動し、exec モードは常駐コンテナで exec します。

- 端末で実行するので、stdout と stderr は併合され、入力のエコーが出力に含まれ、改行は `\r\n` になります。
- final の feed を受けると、その内容を書き込んだ後に EOT（`0x04`）を二回送ります。行の先頭の EOT は、シェルや `cat` などの行単位で読むプログラムには入力の終わりになります。stdin 自体は閉じません（Docker は stdin が閉じられると、まだ届いていない出力を待たずに出力を打ち切るためです）。エディタなど raw mode のプログラムは EOT では終わらないので、プログラム自身で終了させるか、キャンセルか `stream_timeout_ms` で止めてください。
- 端末の初期サイズは `job.args.tty_rows` と `tty_cols`（両方を指定、1〜65535）で指定し、プロセスの開始直後に一度だけ設定します。設定より前の出力は既定のサイズで表示されます。設定の前にプロセスが終わった場合は設定せず、ジョブはそのまま続きます。セッション中のサイズ変更には対応していません。`run_with_client` 以外のメソッドでは指定できません。
- 入力を待つ間は出力が止まるので、`JobData.timeout` による出力の間隔の上限はかかりません。放置されたセッションが残らないよう、`stream_timeout_ms` か `default_stream_timeout_ms` で全体の上限を決めてください。
- exec モード（`use_static=true`）では、セッションの間 static の pool の枠を一つ占有するので、同時セッション数は channel concurrency までです。それを超えるジョブは枠が空くまで待ちます。
- `run_with_client` のジョブは retry されません。また、workflow、function（LLM のツール呼び出し、MCP サーバーのツール）など `EnqueueWithClientStream` 以外の経路からは実行できません（[ストリーミング](../streaming.md)を参照）。
- 入力は端末の行規則（line discipline）を通ります。行単位の入力では改行のない一行は 4095 バイトまでで、`0x03` などの制御文字は signal や行の編集として扱われます（[COMMAND runner のメソッド](#command-runner-のメソッド)の `run_with_client` と同じです）。
- 制約: 0x00〜0x02 のバイトで始まる出力（一部の制御文字やバイナリ）は、Docker クライアントのライブラリの制約で失われ、ジョブは失敗します。

セキュリティ上の注意: run モードでは、引数で指定した image、bind mount（`volumes`）、`network_mode`、`user` を持つ対話シェルが得られます。exec モードでは image と mount は Worker の settings で決まり、引数で変えられるのは `user`、`env`、`working_dir` です。権限は `run` と同じですが、任意のコマンドを対話的に続けて実行できるので、DOCKER の Worker を使える利用者を運用で制限してください。

DOCKER runner が作るコンテナには、所有者を表す label を付けます: `jobworkerp.runner=DOCKER`、`jobworkerp.mode`（`run` / `exec`）、`jobworkerp.process`（Worker プロセスごとの ID）。run モードのコンテナには、さらに `jobworkerp.worker_id` と `jobworkerp.job_id` を付けます。

## DOCKER runner のマウントとネットワーク

`job.args` のうち、コンテナの接続先を決める主な項目は次のとおりです。いずれも run モード（`use_static=false`）で有効で、exec モードでは無視されます。

| 項目 | 説明 |
|------|------|
| `volumes` | `ホスト側:コンテナ側[:mode]` の形式は bind mount、`:` を含まない値は匿名ボリュームとして扱います。 |
| `network_disabled` | `true` にするとコンテナのネットワークを無効にします。 |
| `network_mode` | `docker run --network` と同じ値で、接続するネットワークを指定します。ユーザー定義ネットワーク名（例: compose プロジェクトの `<project>_default`）、`bridge`、`host`、`none`、`container:<name\|id>` を指定できます。空文字または未指定のときは Docker の既定ネットワークを使います。`network_disabled` が `true` のときは無視されます。 |

`network_mode` にユーザー定義ネットワークを指定すると、同じネットワーク上の他のコンテナにサービス名で接続できます。たとえば、実行ごとに `docker compose -p <project> up -d` で起動したテスト用のサービスに、ジョブのコンテナから接続できます。

## PYTHON_COMMAND runner のプロセス

スクリプトも COMMAND の `run` と同じく新しいセッションで起動し、ジョブの取り消しや timeout ではスクリプトが起動したプロセス（孫以下を含む）も止めます。制御端末が無いこと、セッションを抜けたプロセス、孫が開いたままの標準出力、Ctrl-C の扱いは、[COMMAND runner のメソッド](#command-runner-のメソッド) の説明と同じです。違いは次のとおりです。

- 猶予は、取り消しでも timeout でも 5 秒です（以前は、取り消しでは Python のプロセスにだけ即座に SIGKILL を、timeout では Python のプロセスにだけ SIGTERM を送っていました）。
- Worker が runner を破棄したときは、猶予なしで止めます。

### スクリプトと uv の環境変数

スクリプトと、venv を用意する `uv`（`uv venv` と `uv pip install`）は、Worker の環境変数のうち COMMAND と同じ基本の集合だけを引き継ぎます（以前はすべて引き継いでいました）。ほかの変数は `worker.runner_settings`（`PythonCommandRunnerSettings`）の `env_options` で指定します。基本の集合、`env_options` の項目と注意は、COMMAND の [起動したプロセスの環境変数](#起動したプロセスの環境変数) と同じです。

```json
{
  "python_version": "3.12",
  "env_options": {
    "inherit_names": ["HTTPS_PROXY", "UV_*"],
    "vars": { "PYTHONIOENCODING": "utf-8" }
  }
}
```

- `uv` もスクリプトと同じ環境で動きます。proxy や `UV_*` の変数（private index の認証情報 `UV_INDEX_*` など）が要る環境では、`inherit_names` に足してください。足した変数はスクリプトにも見えます。
- HOME に書き込めない環境では、`uv` のキャッシュの場所（`UV_CACHE_DIR`）も引き継ぐか `vars` で設定してください。
- job の args の `env_vars` は、settings で決まる環境の上に設定します。同じ名前では `env_vars` が優先します。スクリプトを決めるのは呼び出し側なので、`env_vars` は呼び出し側が決める変数です。Worker の秘密は `env_vars` ではなく Worker の環境変数に置いてください。
- workflow の `run.script` も PYTHON_COMMAND で動くので、スクリプトと `uv pip install` の環境が同じく変わります。基本の集合以外の Worker の変数は、`run.script` の `inheritEnvironmentNames` で指定します。

## GRPC runner の proto ソースについて

GRPC runnerは、呼び出し対象のサービス・メソッドのスキーマを次の2つの方法で解決します。

- **サーバリフレクション**（既定）: 接続先サーバが gRPC reflection を有効にしている場合、proto を指定せずにスキーマを取得できます。
- **外部 proto ソース**: `worker.runner_settings.proto`（接続単位）または `job.args.proto`（リクエスト単位）に proto を指定すると、リフレクション無しでスキーマを解決します。`source` には inline 文字列・`file://`・`http(s)://` を指定できます。

### proto ソースに必要な情報

proto ソースは「gRPC サービスの完全な実装情報」までは必要ありませんが、以下を満たす必要があります。

- **構文的に完全な `proto2` または `proto3` の proto であること。** 内部的に単一ファイルとしてコンパイルするため、**`import` で他ファイルを参照する proto は解決できません**。import できるのは well-known types（`google/protobuf/timestamp.proto` などの `google/protobuf/*.proto`）だけで、それ以外は自己完結（self-contained）である必要があります。Protobuf editions（`edition = "2023"`）には対応していません。
- **呼び出すメソッドの `service { rpc ... }` 宣言が含まれていること。** メソッドはサービス定義から解決するため、メッセージ型だけを定義してサービス／RPC 宣言を省いた proto では解決に失敗します。
- **そのメソッドの入力・出力メッセージ型（および依存するメッセージ型）の定義が含まれていること。** これらは JSON ⇔ protobuf 変換に使用されます。他のサービスや未使用メソッドの定義は不要です。

### proto ソースが不要なケース

リクエストとレスポンスを protobuf の生バイトでやり取りする場合、proto ソースもリフレクションも不要です。

- リクエスト: `job.args.request` を `json_body`（JSON 文字列）ではなく `body`（事前シリアライズ済み protobuf バイト）で渡す。
- レスポンス: `as_json` を指定しない（生バイトのまま受け取る）。

`json_body` の送信や `as_json` による応答の JSON 化を行う場合のみ、スキーマ解決（リフレクションまたは proto ソース）が必要です。

### proto ソースのセキュリティ制約

- `http://`（平文）は既定で拒否され、`allow_insecure_http` を明示的に有効化した場合のみ許可されます。
- `file://` は環境変数 `GRPC_PROTO_ALLOWED_DIR` で許可ディレクトリを設定した場合のみ利用でき、許可ディレクトリ外のパスは拒否されます。
- 取得サイズには上限があります。
