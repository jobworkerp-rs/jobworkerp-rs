# 設定と環境変数

- 特に単位を明記していない時間項目の単位はミリ秒

## worker/job設定パラメータ

- **job.run_after_time**: ジョブの実行時刻 (epoch time)
- **job.timeout**：タイムアウト時間
- **worker.periodic_interval**: 繰り返しジョブ実行 (1以上の指定)
- **worker.retry_policy**: job実行失敗時のリトライ方式(RetryType: CONSTANT、LINEAR、EXPONENTIAL)、最大回数(max_retry)、最大時間間隔(max_interval)などを指定
- **worker.use_static**: runnerプロセスを並列度の分だけstaticに確保することが可能 (実行runerをpoolingして初期化を都度行わない)
- **worker.broadcast_results**: ジョブ実行結果をリアルタイムに通知する機能を有効化 (true/false)
  - 複数のクライアントが同時に結果を取得可能になる (Redis pubsubを使用)

## RDB設定

データベーススキーマ：
- [MySQL schema（適用済み完成形の参照）](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/mysql/schema.sql)
- [SQLite schema（参照用）](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/sqlite/schema.sql)

SQLite は起動時に `infra/sql/migrations/sqlite` の正規 migration を自動適用します。
リンク先の `schema.sql` は適用済みの完成形を示す参照用ファイルであり、手動適用しないでください。
MySQL は手動適用です。復旧用スキーマ追加前の既存 MySQL に対しては
`infra/sql/migrations/mysql` の差分を番号順に適用します。既存 DB を更新する場合は
[migration 手順](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/infra/sql/migrations/README.md)に従ってください。

(runnerテーブルには組み込み機能としての固定レコードが存在します)

## 環境変数一覧

(具体例は [dot.env](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/dot.env) ファイルを参照)

| カテゴリ | 環境変数名 | 説明 | デフォルト値 |
|---------|------------|------|-------------|
| **実行runner設定** | PLUGINS_RUNNER_DIR | プラグイン格納ディレクトリ | ./ |
| | DOCKER_GID | DockerグループID (DockerRunner用) | - |
| **ジョブキュー設定** | WORKER_DEFAULT_CONCURRENCY | デフォルトチャンネルの並列度。`0`で無効化 | CPUコア数（`num_cpus::get()`）。dot.envでは8を設定例として記載 |
| | WORKER_DEFAULT_CHANNEL_DISABLED | デフォルトチャンネルを明示的に無効化。`true`は並列度より優先され、追加チャンネルには影響しない | false |
| | WORKER_CHANNELS | 追加ジョブキューチャンネルの名称(カンマ区切り) | - |
| | WORKER_CHANNEL_CONCURRENCIES | 追加ジョブキューチャンネルの並列度(カンマ区切り) | - |
| **ログ設定** | LOG_LEVEL | ログレベル(trace, debug, info, warn, error) | info |
| | LOG_FILE_DIR | ログ出力ディレクトリ | - |
| | LOG_USE_JSON | ログ出力をJSON形式で実施するか(boolean) | false |
| | LOG_USE_STDOUT | ログ出力を標準出力するか(boolean) | true |
| | OTLP_ADDR | OpenTelemetry gRPCエンドポイント（分散トレーシング・メトリクス） | - (未設定で無効) |
| **ストレージ設定** | STORAGE_TYPE | Standalone: 単一インスタンス、Scalable: 複数インスタンス | Standalone |
| | JOB_QUEUE_EXPIRE_JOB_RESULT_SECONDS | worker.broadcast_results=trueの場合の完了済み結果の保持期間。アクティブな結果ストリームおよびDirect応答の待機上限には使用しない | 86400（dot.envでは3600を推奨） |
| | JOB_QUEUE_FETCH_INTERVAL | rdbに格納されたjobの定期fetch間隔 | 1000 |
| | JOB_QUEUE_FEED_RETENTION_SECONDS | client streaming の入力の保持期間（秒）。0 は既定値、上限は 31536000（1 年）。詳しくは[ストリーミング](streaming.md)の client streaming の節を参照 | 3600 |
| | STORAGE_RESTORE_AT_STARTUP | クラッシュ後のジョブ復旧フラグ | false |
| **GRPC設定** | GRPC_ADDR | grpcサーバアドレス:ポート | 0.0.0.0:9000 |
| | USE_GRPC_WEB | grpcサーバでgRPC webを利用するか(boolean)。`PluginService` は gRPC-Web では提供しない | false |
| | GRPC_WEB_ALLOWED_ORIGINS | ブラウザからgRPC-Webを呼び出せるオリジン(CORS)のカンマ区切りリスト。`*`で全オリジン許可(開発用のみ)。未設定の場合は他オリジンからのアクセスを許可しない。USE_GRPC_WEBがtrueのときのみ有効 | (未設定) |
| | AUTH_TOKEN | 設定時、health / reflection を除くすべての gRPC サービスで `jobworkerp-auth` metadata として要求されるトークン。`PLUGIN_INSTALL_ENABLED` を true にするなら設定する | - |
| **機能有効化** | MCP_ENABLED | MCPサーバーモードの有効化 (all-in-oneモード時) | false |
| | MCP_ADDR | MCPサーバーバインドアドレス | 127.0.0.1:8000 |
| | AG_UI_ENABLED | AG-UIサーバーの有効化 (all-in-oneモード時) | false |
| | AG_UI_ADDR | AG-UIサーバーバインドアドレス | 127.0.0.1:8001 |
| | AGENT_SERVER_ENABLED | Agent Server を all-in-one のプロセスの中で起動する (all-in-oneモード時。`true`/`1` か `false`/`0`、それ以外の値は起動を止める)。設定は `agent-server/README.md` の `AGENT_SERVER_*` を読む。`AGENT_SERVER_GRPC_ENDPOINT` がなければこのプロセスの gRPC サーバーに接続し、そのとき `AGENT_SERVER_GRPC_AUTH_TOKEN` がなければ `AUTH_TOKEN` を送る（`AGENT_SERVER_GRPC_ENDPOINT` を書いたときは `AUTH_TOKEN` を送らない）。ほかのサービスが失敗したときも、Agent Server が失敗したときも、プロセス全体が止まる | false |
| **ジョブステータス** | JOB_STATUS_RDB_INDEXING | ジョブステータスのRDBインデックス有効化（検索可能にする） | false |
| | JOB_STATUS_CLEANUP_INTERVAL_HOURS | クリーンアップ間隔（時間） | 1 |
| | JOB_STATUS_RETENTION_HOURS | 削除済みレコード保持期間（時間） | 24 |
| **MCP設定** | MCP_CONFIG | MCPサーバー設定ファイルパス | mcp-settings.toml |
| **ワーカーインスタンス設定** | WORKER_INSTANCE_ENABLED | ワーカーインスタンス登録の有効/無効 | true |
| | WORKER_INSTANCE_HEARTBEAT_INTERVAL_SEC | ハートビート間隔 | 30 |
| | WORKER_INSTANCE_TIMEOUT_SEC | 非アクティブタイムアウト (Scalableモードのみ) | 90 |
| | WORKER_INSTANCE_CLEANUP_INTERVAL_SEC | クリーンアップ間隔（秒） | 300 |
| | WORKER_INSTANCE_LABELS | ホスト情報に付けるラベル（`key=value` をカンマで区切る）。ホスト情報（OS、CPU、メモリ、`nvidia-smi` で取る GPU、ディスク、実行ユーザー）は登録時に、ホスト状況（空きメモリ、負荷、ディスクの空き容量、実行中のジョブ数）は生存通知のたびに集め、`WorkerInstanceService` が両方を返す。GPU ごとに、モデル名、VRAM、compute capability、ドライバの版を返す | （なし） |
| **conductor への登録** | CONDUCTOR_URL | このノードを登録する jobworkerp-conductor の gRPC URL（grpc-front と all-in-one）。未設定なら登録しない。起動時に登録し、生存通知を送り、終了時に登録を解除する。conductor が止まっている間は再試行を続け、参加用トークンが拒否されたら止める。平文なので信頼できるネットワークの中で使う | （なし） |
| | CONDUCTOR_JOIN_TOKEN / CONDUCTOR_JOIN_TOKEN_FILE | conductor と共有する参加用トークン（値か、値を書いたファイル）。CONDUCTOR_URL を設定したら必須。両方の設定はエラー | （なし） |
| | CONDUCTOR_NODE_NAME | conductor でのノード名。scalable では必須 | hostname |
| | CONDUCTOR_NODE_URL | conductor からこのノードに届く gRPC URL。scalable では必須 | `http://` + GRPC_ADDR（0.0.0.0 で待ち受けるときは検出した LAN の IPv4） |
| | CONDUCTOR_NODE_DESCRIPTION | 登録で送る説明 | （なし） |
| **一時ワーカー設定** | TEMP_WORKER_REAP_INTERVAL_SEC | 正常に終わらなかったジョブ（enqueue の失敗、ワーカープロセスの異常終了など）が残した一時ワーカーを削除する間隔（秒）。0 で無効。grpc-front、all-in-one、MCP サーバー、AG-UI サーバーで動く。ジョブがもう存在しないときは max(間隔, 300) 秒後に、ジョブの実行が timeout を過ぎたときは max(間隔, 300, WORKER_INSTANCE_TIMEOUT_SEC + 2 × WORKER_INSTANCE_CLEANUP_INTERVAL_SEC + 5) 秒後に削除する。後者は timeout 0 のジョブとストリーミングのジョブには適用しない | 600 |
| **ワークフロー設定** | WORKFLOW_TASK_DEFAULT_TIMEOUT_SEC | `timeout` 未指定の run/call タスクに適用するデフォルトタイムアウト（秒）。タスクの期限と子ジョブの job timeout の両方に使われる。他の種類のタスクには適用されない | None（制限なし）。0 も制限なし |
| | WORKFLOW_CHECKPOINT_EXPIRE_SEC | チェックポイント有効期限（秒） | None（制限なし）。dot.envでは86400を設定例として記載 |
| | WORKFLOW_CHECKPOINT_MAX_COUNT | チェックポイント最大保持数 | None（制限なし）。dot.envでは100000を設定例として記載 |
| | WORKFLOW_SKIP_SCHEMA_VALIDATION | スキーマバリデーションスキップ | false |
| | WORKFLOW_JQ_CACHE_MAX_BYTES | compile 済み jq 式のキャッシュが保持する推定メモリ量の上限（バイト）。0 でキャッシュ無効 | 利用可能メモリ（cgroup の上限または物理メモリの小さい方）の 1/64 を 16〜256 MiB に収めた値。取得できない場合は 32 MiB |
| | WORKFLOW_LIQUID_CACHE_MAX_BYTES | parse 済み Liquid テンプレートのキャッシュが保持する推定メモリ量の上限（バイト）。0 でキャッシュ無効 | 利用可能メモリの 1/512 を 4〜32 MiB に収めた値。取得できない場合は 8 MiB |
| | WORKFLOW_EXPRESSION_CACHE_TTI_SEC | 上記キャッシュで、最後に使われてからこの秒数が経過した式を破棄する。0 で無効 | 1800 |
| **Runner/Plugin設定** | PLUGIN_LOAD_TIMEOUT_SECS | プラグインロードタイムアウト（秒） | 10 |
| | MCP_CONNECTION_TIMEOUT_SECS | MCP接続タイムアウト（秒） | 15 |
| **プラグインのインストール設定** | PLUGIN_INSTALL_ENABLED | gRPC によるプラグインのインストール（`PluginService`。grpc-front と all-in-one、Standalone のみ）を有効にする。有効にする前に[gRPC によるプラグインのインストール](plugin-install.md)を読むこと | false |
| | PLUGIN_INSTALL_DIR | インストールしたプラグインを置く、新しく作った空のディレクトリの絶対パス。1 つのデータベースと組にして使う。設定したプロセスは、インストールが無効でも、その中のプラグインの runner の作成を断り、`PLUGINS_RUNNER_DIR` の走査から除く | (なし) |
| | PLUGIN_INSTALL_MAX_BYTES | 受け付けるプラグインのファイルの最大サイズ（バイト） | 1073741824 (1 GiB) |

## Scalableモードのステータス形式更新

Redis の `JOB_STATUS` に保存するジョブステータスは、リトライ回数を含む `status:retried` 形式です。旧バージョンが保存した整数形式とは互換性がないため、同じ Redis を旧バージョンと新バージョンで併用してはいけません。

Scalableモードをこの形式へ更新する場合は、次の順序で実施してください。

1. 新規ジョブの受付を停止し、通常キューと遅延実行キューをdrainします。実行中ジョブは完了またはキャンセルまで待機します。
2. 旧バージョンの worker をすべて停止します。`STORAGE_RESTORE_AT_STARTUP` を有効にしている場合も、未完了ジョブを残したまま更新しません。
3. すべてのジョブが完了またはキャンセル済みであることを確認してから、Redis の `JOB_STATUS` ハッシュを削除します。この操作は保存済みのステータスを復元できないため、drain 完了前には実行しないでください。
4. 新バージョンを一斉にデプロイし、ジョブ受付と worker を再開します。

その他の詳細な環境変数（データベース接続、Redis、キャッシュ、LLM APIキー等）については[詳細設定](./configuration-advanced.md)を参照してください。
