# Workflow Runner

## 概要

Workflow Runnerは、定義された順序で複数のジョブを実行したり、再利用可能なワークフローを実行したりするための機能です。[Open Workflow](https://open-workflow-specification.org/) ([DSL仕様 v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl.md))のワークフローロジック構築方法（タスクの順序実行、分岐、ループ、エラーハンドリング等のフロー制御とランタイム式）に準拠しつつ、jobworkerp-rs独自のジョブ実行基盤に統合した拡張DSLです。([jobworkerp-rs拡張スキーマ](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/runner/schema/workflow.yaml))

## WORKFLOW ランナー（統合版）

`WORKFLOW`ランナーはマルチメソッドランナーとして、jobworkerp-rsを通じてワークフロー機能を提供します。`using`パラメータで実行メソッドを指定します。

### メソッド

#### run（デフォルト）

ワークフロー定義を実行します。(`using`が指定されない場合のデフォルトメソッドです)

- ワークフローは`worker.runner_settings`に事前設定するか、ジョブ引数で実行時に指定可能
- 設定でワークフローを固定した場合、ジョブ引数でもワークフローを指定するとエラーになる（[実行時にワークフローを差し替える](#実行時にワークフローを差し替える)を参照）
- jq構文（`${}`）とLiquidテンプレート構文（`$${}`）の両方を使用した動的変数展開をサポート
- リアルタイム監視のためのストリーミング実行をサポート
- チェックポイントベースの再開をサポート

#### create

ワークフロー定義から新しいWORKFLOWランナーワーカーを作成します。

- 内部的には`WorkerService/Create`をRunner=WORKFLOWで呼び出すヘルパーメソッドです。ワークフロー定義のバリデーションと`WorkerData`の構築を自動化しますが、作成されるWorkerは通常のWorkerと同じストレージに保存されます（特別な保存先はありません）。
- `WorkerService/Create`で`runner_id`にWORKFLOW、`runner_settings`にワークフロー定義を設定して手動でWorkerを作成するのと同等です。
- 作成されたワーカーは`run`メソッドで異なる入力で繰り返し実行可能
- 設定でワークフローを固定したワーカー（`allow_workflow_source_override`が無効）では、不正なパラメータのエラーになります。ワーカーを作るには、設定にワークフローが無いワーカーか、ランナーの直接実行を使います

### ランナー設定（WorkflowRunnerSettings）

`run`メソッド用に`worker.runner_settings`で設定するフィールド：

| フィールド | 型 | 説明 |
|-----------|------|------|
| `workflow_url` | string (oneof) | ワークフロー定義ファイルへのパスまたはURL（JSON/YAML） |
| `workflow_data` | string (oneof) | インラインのワークフロー定義（JSON/YAML文字列） |
| `workflow_context` | string (省略可) | コンテキスト変数（JSONオブジェクト文字列）。実行時引数の`workflow_context`とマージされ、キーが重複した場合は設定側が優先される |
| `allow_workflow_source_override` | bool (省略可、既定は`false`) | ジョブ引数で、この設定のワークフローを差し替えることを許可する。有効にする前に[実行時にワークフローを差し替える](#実行時にワークフローを差し替える)を読むこと |

> `workflow_url`と`workflow_data`は排他的です（`oneof workflow_source`）。ジョブ引数でワークフローソースを指定する場合、設定は省略可能です。

`FunctionService.CreateWorker` / `UpsertWorker`でWORKFLOWワーカーを作る場合、`settings_json`のキーはsnake_caseとcamelCase（`workflowUrl`など）のどちらでも書けます。知らないキーや型の誤り（オブジェクトの`workflow_context`など）は、不正なパラメータのエラーになります。空文字列とnullの`workflow_url` / `workflow_data`は、未指定とみなします。

### ジョブ引数

#### `run`メソッド用（WorkflowRunArgs）

| フィールド | 型 | 説明 |
|-----------|------|------|
| `workflow_url` | string (oneof, 省略可) | URL/パスで指定するワークフローソース。設定にワークフローが無い場合は必須。設定にワークフローがある場合は、`allow_workflow_source_override`が有効でない限りエラーになる |
| `workflow_data` | string (oneof, 省略可) | インライン定義で指定するワークフローソース。扱いは`workflow_url`と同じ |
| `input` | string | ワークフローコンテキストへの入力（JSONまたはプレーン文字列） |
| `workflow_context` | string (省略可) | 追加のコンテキスト情報（JSONオブジェクト）。ランナー設定側の`workflow_context`とマージされ、キーが重複した場合は設定側が優先される。設定でワークフローを固定したワーカーでは指定できない（[コンテキスト変数](#コンテキスト変数)を参照） |
| `execution_id` | string (省略可) | ワークフロー実行インスタンスの一意識別子。[チェックポイントを保存する場合](#待機とチェックポイントからの再開)は指定が必要です（自動生成されません） |
| `from_checkpoint` | Checkpoint (省略可) | チェックポイントから再開する（[再開する](#再開する)を参照） |

#### 実行時にワークフローを差し替える

設定で`workflow_url`または`workflow_data`を指定したワーカーは、そのワークフローだけを実行します。ジョブ引数でも`workflow_url`または`workflow_data`を指定すると、ジョブは不正なパラメータのエラーで失敗し、リトライされません。ワーカーにジョブを投入できる者が、ワーカーの設定を使って任意のワークフローを実行できないようにするためです。このようなワーカーでは、ジョブ引数の`workflow_context`も指定できません（[コンテキスト変数](#コンテキスト変数)を参照）。

ジョブ引数でワークフローを差し替えたい場合は、設定の`allow_workflow_source_override`を`true`にします。差し替えたワークフローにも、設定の`workflow_context`（`_secrets`を含む）が渡ります。ワーカーにジョブを投入できる全員が、そのコンテキストで任意のワークフローを実行してよい場合にだけ有効にしてください。LLM のツールやトリガーの自由入力など、信頼できない呼び出し元に公開するワーカーでは有効にしてはいけません。

この制限の対象は、設定でワークフローを指定したワーカーだけです。次の点にも注意してください。

- WORKFLOW ランナーを直接使う場合（設定が空のワーカー、`run.workflow`、ランナーの直接実行）は、引数で渡した任意のワークフローを実行できます。
- 設定にワークフローが無く`workflow_context`だけがあるワーカーは、ジョブ引数のワークフローにそのコンテキスト（`_secrets`を含む）を渡します。このようなワーカーに`_secrets`を置かないでください。
- `run.workflow`は親のコンテキストをすべて子ワークフローに引き継ぎます。入力から`workflowData`を組み立てて`run.workflow`で実行するワークフローは、設定の`_secrets`をそのワークフローに渡します。

#### `create`メソッド用（CreateWorkflowArgs）

| フィールド | 型 | 説明 |
|-----------|------|------|
| `workflow_url` | string (oneof) | ワークフローソースのURL/パス |
| `workflow_data` | string (oneof) | インラインのワークフロー定義 |
| `name` | string | 作成するワーカーの名前 |
| `worker_options` | WorkerOptions (省略可) | ワーカー設定（リトライポリシー、チャネル、レスポンスタイプなど） |

### 結果タイプ

#### WorkflowResult（`run`メソッド用）

| フィールド | 型 | 説明 |
|-----------|------|------|
| `id` | string | ワークフロー実行の一意識別子（UUID v7） |
| `output` | string | ワークフロー実行の結果（JSONまたはプレーン文字列） |
| `position` | string | JSON Pointer形式の実行位置。`status` が `Waiting` のときは待機したタスクの位置（再開位置）を返し、`from_checkpoint` の `position` に指定できます。この値だけではチェックポイントの保存成功を示しません |
| `status` | WorkflowStatus | 実行ステータス: `Completed`, `Faulted`, `Cancelled`, `Running`, `Waiting`, `Pending`（通常は最終結果に出現しない内部ステータス） |
| `error_message` | string (省略可) | ワークフローが失敗した場合のエラー詳細 |

#### CreateWorkflowResult（`create`メソッド用）

| フィールド | 型 | 説明 |
|-----------|------|------|
| `worker_id` | WorkerId (省略可) | 作成されたワーカーの識別子 |

### 待機とチェックポイントからの再開

タスクの `then: wait` は `do` 専用ではなく、`set`、`run`、`call` などのタスクにも指定できます。時間を指定する `wait` タスクとは別の機能で、`then: wait` は実行を中断して再開を待ちます。

| 配置 | 動作 |
|---|---|
| トップレベルを含む `do` 内のタスク | タスクが完了した後に待機します。再開位置はそのタスク自身です。後続のタスクが無くても待機します |
| `for` 本体内のタスク | `then: wait` は実行時の `configuration` エラーになります。入れ子の `do` 内に置いてもこの制限は適用されます |
| `do`、`for`、`try` のタスク自身 | これらのタスク自身の `then` は適用されないため、待機しません。中のタスクに `then: wait` を指定してください |
| `fork` 分岐内のタスク、`try` の `catch` 内のタスク | 待機と再開は動作保証の対象外です。待機点はその外側に置いてください。入れ子の `do` を使ってもこの扱いは変わりません |

スキーマ検証に成功しても、その配置で待機と再開がサポートされるとは限りません。

再開すると、待機したタスクは、保存した出力（`resume_output` を指定した場合はその値）で完了したものとして扱い、続きを実行します。待機しなかった場合と同じ流れです。

- 次のタスクの入力（`.`）は、その値になります。
- 入れ子の `do` の末尾で待機した場合は、その `do` がその値で終わり、外側の次のタスクに進みます。
- 後続のタスクが無ければ、その値を出力としてワークフローが完了します。
- 待機したタスクの `output.as` と `export.as` は待機する前に適用済みで、再開しても適用し直しません。このため、`export` した context の値は待機前の値のままです。

再開位置まで進む途中では、次の制限があります。

- 再開位置を含む `do` などの祖先のタスクの `if` と `input.from` は、前のタスクの出力ではない値で評価されます。再開位置の祖先には `if` と `input.from` を置かないでください。
- 再開した後に、`then` で再開位置より前のタスクへ戻ることはできません。

チェックポイントを保存するには、ワークフロー定義で `checkpointing.enabled: true` とし、実行時に `execution_id` を指定してください。`execution_id` は自動生成されません。`Waiting` の結果にある `position` は再開位置を示しますが、チェックポイントが保存されたことまでは保証しません。再開には保存済みのチェックポイントが必要です。

#### 再開する

ジョブ引数の`from_checkpoint`で再開します。再開するときはジョブ引数の`input`を使わず、チェックポイントに保存した入力で続けます。

| フィールド | 説明 |
|---|---|
| `position` | 再開位置。`Waiting`の結果の`position`を指定する |
| `resume_output` (省略可) | 再開時の値。待機したタスクの出力になり、次のタスクの入力（`.`）になる。ワークフローからは`$user_input`でも読める。`input`と同じく、JSONとして読めればその値、読めなければ文字列のまま使う（`123`を文字列として渡すには`"123"`と引用符を付ける） |
| `data` (省略可) | チェックポイントの内容。指定すると、保存済みのチェックポイントの代わりに使う。この実行でだけ使い、保存はしない。`position`のタスクを`data`の状態から実行する |

`data`を指定するときの`position`は「実行するタスクの位置」で、`Waiting`の結果の`position`（待機したタスクの位置）とは意味が違います。待機の後のタスクから続けるには、そのタスクの位置を指定します。

`data`を指定しない場合は、`execution_id`で保存済みのチェックポイントを読みます。`execution_id`が無い、ワークフローのcheckpointingが無効、または指定した位置にチェックポイントが無い場合は、不正なパラメータのエラーになり、ワークフローは始まりません。

待機したタスクの位置で保存するようになる前の版が保存した待機のチェックポイント（位置が次のタスク）からは、以前と同じく、その位置のタスクを保存した状態から実行して再開します。逆に、以前の版のワーカーが新しい版の保存した待機を再開すると、待機したタスクを実行し直して、もう一度待機します。ワーカーの版を上げるときは、すべてのワーカーを上げてから待機中の実行を再開してください。版を戻すときも同じです。

再開のジョブを受けたワーカーから、保存済みのチェックポイントが読める必要があります。チェックポイントは、`checkpointing.storage: redis`でストレージがScalableのときだけRedisに保存し、それ以外はプロセスのメモリに保存します。ワーカーが複数のプロセスに分かれる構成では、`storage: redis`とScalableが必要です。

設定でワークフローを固定したワーカー（`allow_workflow_source_override`が無効）には、次の制限があります。ジョブを投入できる者が、固定したワークフローの流れや状態を変えられないようにするためです。

- `data`は指定できません。待機からの再開には`resume_output`を使います。
- 再開できるのは、そのワーカーと同じ設定の実行が`then: wait`で保存したチェックポイントだけです。ほかのワーカーやランナーの直接実行が保存したもの、`checkpoint: true`のタスクが保存したもの、この制限が入る前の版で保存したものからは再開できません。
- ワーカーの設定を更新すると、更新前から待機している実行は再開できなくなります。待機中の実行を終えてから設定を更新してください。この制限が入る版に上げるときも、上げる前から待機している実行は再開できないため、先に終えておいてください。

信頼しない呼び出し元がジョブを投入できるワーカーで待機する場合、`resume_output`はジョブの入力と同じく信頼しない値として扱い、待機したタスクの次のタスクの`input.schema`で検査してください。待機したタスクの`output.as`と`export.as`は再開時に適用されないため、そこでは検査できません。ワークフローの末尾で待機した場合は、その値がそのままワークフローの出力になります。

逆に、固定したワーカーが保存したチェックポイントには、そのワーカーの設定の`workflow_context`が入っているため、ワークフローを固定していないワーカーやランナーの直接実行からは再開できません。

`WorkflowRunArgs.Checkpoint`のスキーマに`resume_output`があるホストには、この制限と、固定したワーカーでのジョブ引数の`workflow_context`と`create`メソッドの拒否が入っています。呼び出し側は、これでホストを判別できます。

## ワークフロー例

以下は、ファイルをリストアップし、ディレクトリをさらに処理するワークフローの例です：
(`$${...}`: Liquid テンプレート、`${...}`: jq)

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

root の `input` セクションは任意です。省略した場合、jobworkerp-rs は入力
schema 検証と `input.from` 変換を行わず、実行時に渡された input をそのまま
ワークフロータスクへ渡します。

## ワークフローランナーの利用方法

### gRPC APIを使用する場合

WORKFLOWランナーはgRPCの`JobService.Enqueue`（ストリーミングの場合は`EnqueueForStream`）で利用します：

- `worker_name`: WORKFLOWランナーで作成したワーカーの名前
- `args`: シリアライズされた`WorkflowRunArgs`または`CreateWorkflowArgs`（protobuf）
- `using`: `"run"`（デフォルト、省略可）または`"create"`

### jobworkerp-client CLIを使用する場合

上記のworkflow定義をワーカープロセスと同一ディレクトリに`ls.yaml`として保存した場合：

```shell
# ワークフローを事前設定したWORKFLOWワーカーの作成（runメソッド）
$ ./target/release/jobworkerp-client worker create \
    --name "MyWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./ls.yaml"}'

# 入力を指定してワークフローを実行
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyWorkflow" \
    --args '{"input":"/home"}'

# 実行時にワークフローを差し替えて実行（許可したワーカーだけ。「実行時にワークフローを差し替える」を参照）
$ ./target/release/jobworkerp-client worker create \
    --name "MyOverridableWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./ls.yaml", "allow_workflow_source_override":true}'
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyOverridableWorkflow" \
    --args '{"workflow_url":"./another.yaml", "input":"/tmp"}'

# 再利用可能なワークフローワーカーの作成（createメソッド）
$ ./target/release/jobworkerp-client job enqueue \
    --worker "MyWorkflow" \
    --using create \
    --args '{"workflow_data":"<YAMLまたはJSONワークフロー定義>", "name":"new-workflow-worker"}'

# ワーカーを作成せずに直接ワークフローを実行する方法（ショートカット）
$ ./target/release/jobworkerp-client job enqueue-workflow -i '/path/to/list' -w ./ls.yaml
# このコマンドは内部的に一時的なワーカーを自動的に作成し、ワークフローを実行し、workerを削除します
```

> **注意**: `workflow_url`には`https://` などのURL以外にもローカルファイルシステム上のファイルの絶対/相対パスも指定できます。相対パスの場合はjobworkerp-workerの実行ディレクトリからの相対パスを指定する必要があります。

## 変数展開

ワークフローでは2種類の変数展開をサポートしています：

- **jq構文** (`${...}`): JSONデータ操作のための標準的なjq式
- **Liquidテンプレート構文** (`$${...}`): 文字列操作や制御フローのための[Liquid](https://shopify.github.io/liquid/)テンプレート式

> **注意**: `fromjson` は JSON 値のストリームをパースします。空入力と JSON の空白（スペース、タブ、CR、LF）だけの入力は、式の実行時エラーになります。Markdown フェンス（`` ```json ... ``` ``）などの無効トークンもエラーになるため、LLM 出力をパースする前にフェンスを取り除いてください。複数の JSON 値をパースする動作は維持されます。

#### 任意の JSON 入力・空入力の扱い

空の応答が想定される場合は、`fromjson` の前に空文字列または空白だけかを判定します。後続処理に合わせて、任意のコレクションには `[]`、任意のオブジェクトには `{}`、任意の値には `null` を返します。例：

```yaml
classifyResult: ${(.content.text | if test("^[ \\t\\r\\n]*$") then {} else fromjson end)}
```

パース結果が必須なら、`error(...)` で明示的に失敗させます。`//` のfallbackは `null` と `false` に対して働き、空文字列は置き換えません。状態ファイルが存在しない場合と、存在するファイルが空の場合は区別し、意図がない限り空の状態ファイルを初期化・上書きしないでください。

エンジンのバージョンを切り替える場合、空の `fromjson` がエラーになるバージョンをデプロイする前に、workflow に判定とfallbackを追加して検証します。空応答時に対象項目だけをスキップする既存の `catch` / `continue` は維持します。空でない不正な JSON は、従来のエラー経路に従います。

### Raise タスクのエラー

`raise.error` は文字列または Error オブジェクトを受け取ります。文字列は jq/Liquid 式として評価され、評価結果が文字列なら既定の runtime error（status `500`）の `detail` として送出されます。評価結果が Error オブジェクトなら、その Error をそのまま送出できます。これにより `try.catch.as` で捕捉したエラーを再送出できます。

```yaml
catch:
  as: error
  do:
    - rethrow:
        raise:
          error: "${ $error }"
```

インライン Error の `title` と `detail` もランタイム式を評価します。いずれも評価結果は文字列でなければなりません。

```yaml
raise:
  error:
    type: https://example.invalid/errors/upstream
    status: 502
    title: '$${{{ input.service }}}'
    detail: '${ "requestId=" + $error.detail.requestId }'
```

### エラーの種類

ワークフローエンジンが送出するエラーは、Open Workflow Specification の標準エラータイプ `https://open-workflow-specification.org/spec/1.0.0/errors/<type>` を使います。

| type | status | 送出される場面 |
|---|---|---|
| `configuration` | 400 | 定義や配備がそのままでは実行できない場合（解決できない timeout 参照、call の設定の不備、未対応の script 言語やオプション、`run.script` に必要な runner がない、[`for` 内の `then: wait`](#待機とチェックポイントからの再開)、子ジョブの runner・worker・メソッドが存在しないなど） |
| `validation` | 400 | ワークフローやタスクの入力が `input.schema` の検証に失敗した場合、`run.script` の引数名が識別子として不正な場合、または子ジョブの引数が runner の引数スキーマに合わない場合 |
| `expression` | 400 | jq / Liquid の式の評価に失敗した場合、または `raise.error` の評価結果の型が違う場合 |
| `authorization` | 403 | call が、`use.secrets` に宣言されていない secret、または値が設定されていない secret を参照した場合 |
| `timeout` | 408 | タスクまたはワークフローが `timeout` を超えた場合（[タスクのタイムアウト](#タスクのタイムアウト)を参照）、子ジョブが runner 内部の時間制限を超えた場合、または `call: grpc` の応答が `DEADLINE_EXCEEDED` の場合 |
| `communication` | 500（call の応答 status による場合はその値） | `call: http` / `call: grpc` の呼び出しに失敗した場合、`call: http` の応答 status が受け付ける範囲外の場合、`call: grpc` の応答が非 OK status の場合、`run.script` の外部ソースを取得できない場合、または子ジョブが下流サービスとの通信に失敗した場合 |
| `runtime` | 500 | run タスクが起動した子ジョブが、ほかの種類に当たらない理由で失敗した場合、その他ワークフローの実行中に失敗した場合 |

`authentication`（401）も標準エラータイプですが、エンジンは送出しません。`raise` タスクで投げたエラーは、定義した `type` と `status` のままです。`call: http` は、`redirect` が false（デフォルト）なら 200–299、true なら 200–399 の範囲外の status の応答で `communication` エラーになります。リダイレクトは自動で追従し、最後の応答の status で判定します。エラーの `status` は応答の status、`title` は `HTTP 404 Not Found` の形式、`detail` は応答本文（64 KiB まで。`$secrets` で参照した secret の値、`authentication` で使った認証情報、endpoint のユーザー情報はマスクされます）です。`call: grpc` は非 OK status の応答で `communication` エラーになり、`status` は gRPC の code に対応する HTTP status（grpc-gateway と同じ対応。例: `NOT_FOUND`→404、`UNAVAILABLE`→503）、`title` は `gRPC NOT_FOUND` の形式、`detail` は status message（同様に secret と認証情報はマスクされます）です。接続失敗など、call の実行自体が失敗したときのエラーの `title` / `detail` でも同じ値がマスクされます。ジョブの結果やストリームでクライアントに返るエラーの `detail` は 4096 バイトまでに切り詰められます。HTTP_REQUEST / GRPC runner を `run.runner` で直接使う場合は、従来どおり応答を結果データとして返します。

#### 子ジョブの失敗

run タスクと call タスクは、処理を子ジョブとして worker で実行します。子ジョブの失敗は、失敗した段階と原因から次の type になります。

| 失敗 | type |
|---|---|
| runner・worker・`using` のメソッドが存在しない、runner settings がスキーマに合わない、ストリーミングの可否が worker の定義と合わない | `configuration` |
| 引数が runner の引数スキーマに合わない、runner が実行時に引数を拒否した | `validation` |
| runner 内部の時間制限（GRPC runner の `timeout` など）を超えた、ストリーミングの run で結果を待つ間に時間切れになった | `timeout` |
| 下流サービスとの通信に失敗した、LLM プロバイダのストリームが中断した | `communication` |
| 子ワークフロー（`run.workflow`、WORKFLOW runner）が失敗した | 子ワークフローで発生したエラーの type と status |
| それ以外（コマンドの失敗、ジョブの取り消し、投入や結果の取得の失敗など） | run タスクは `runtime`、call タスクは `communication` |

子ワークフローが失敗したときは、子で発生したエラー（タスクの timeout、入力の検証の失敗、`raise` したユーザー定義のエラーなど）の type、status、title をそのまま親のエラーにします。`instance` は親のタスクの位置になり、子の中の位置は `detail` に入ります。孫ワークフローのエラーも同じように伝わります。

古い worker が実行した子ジョブなど、原因が記録されていない失敗は、表の最後の行と同じ扱いになります。

`catch.errors.with.type` は、URI テンプレートとしてエラーの `type` と照合します。

- `{...}` を含まない値は、type と完全に一致する必要があります。大文字と小文字は区別します。
- `{name}` は任意の文字列に一致します。`https://open-workflow-specification.org/spec/1.0.0/errors/{kind}` と書くと、すべての標準エラーを捕捉できます。
- `https://serverlessworkflow.io/spec/`（仕様の 1.0.0 版が公開されたドメイン）と `https://open-workflow-specification.org/spec/` は同じものとして照合します。
- スキームのない値（例: `badargument`）は単なる文字列として照合し、warn ログを出します。リテラルのエラー type は絶対 URI でなければならないためです。

以前の版は `http-error://...` 形式の type（例: `http-error://serviceunavailable`）を送出し、スキームのないフィルタに `http-error://` を補っていました。どちらも廃止したので、このようなフィルタは標準エラータイプに書き換えてください。一部の status も変わっています（例: run タスクの失敗は `503` ではなく `500`）。

また以前の版では、子ジョブの失敗は原因にかかわらず run タスクで `runtime`、call タスクで `communication` でした。子ジョブの失敗をまとめて捕捉するには、`.../errors/{kind}` のようなテンプレートを使うか、type のフィルタを外してください。

### タスクのタイムアウト

タスクの `timeout`（およびワークフロー全体の `timeout`）は任意指定です。指定しないタスクにタイムアウトはありません。ただし `WORKFLOW_TASK_DEFAULT_TIMEOUT_SEC` を設定した場合は、`timeout` 未指定の run/call タスクだけにその値が適用されます。do/try/for/fork などのタスクには適用されないため、外側のタスクの `timeout` を内側より長く調整する必要はありません。ワークフロー文書直下の `timeout` は暗黙のルートタスクにだけ適用され、内側のタスクの既定値にはなりません（期限に達するとワークフロー全体が中断されます）。

タイムアウトしたタスクの内側で実行中の子ジョブは取り消されます。発生するエラーは、`status` が `408` の標準エラー `timeout` です（[エラーの種類](#エラーの種類)を参照）。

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

### 子ジョブの取り消し

ワークフローが実行中の子ジョブ（run/call タスクが発行したジョブ）を取り消すのは、次のように処理を打ち切ると決めた時点だけです。

- ワークフロージョブの明示的な取り消し（JobService の Delete など）
- ワークフロージョブ自体の job timeout
- タスクのタイムアウト（タイムアウトしたタスクの内側の子ジョブだけが対象。fork の他の枝や並列 for の他の item は対象外）
- `inParallel: true` の for で、ある item が失敗して `onError: break` により打ち切られたとき（他の item の子ジョブ）。`onError: continue` では他の item に影響しません
- `fork` の `compete: true` で勝者が決まったとき（負けた枝の子ジョブ）

ストリームの受信側が切断されただけでは子ジョブは取り消されません。結果は後から ListenStream などで受け取り直せます。

### 環境変数の参照

jq構文では、jaqクレートの組み込み `env` 関数を通じてプロセスの環境変数を参照できます：

```yaml
# jq構文での環境変数参照
apiKey: ${env.API_KEY}
```

> **注意**: 環境変数の参照はjq構文（`${...}`）でのみ利用可能です。Liquidテンプレート構文（`$${...}`）では環境変数を直接参照できません。

### コンテキスト変数

ワークフロー実行時に `input` とは別に、`workflow_context` パラメータでグローバル変数を渡すことができます。渡されたJSONオブジェクトの各キーがワークフロー全体でトップレベル変数として参照可能になります。

#### 入力方法

**ランナー設定（WorkflowRunnerSettings）で指定する場合：**

ワーカー作成時に `runner_settings` の `workflow_context` にJSON文字列を設定します。実行時引数の `workflow_context` とマージされ、キーが重複した場合は設定側の値が優先されます。

```shell
# ワーカー作成時にコンテキスト変数を固定設定
$ ./target/release/jobworkerp-client worker create \
    --name "MyWorkflow" \
    --runner-name WORKFLOW \
    --response-type DIRECT \
    --settings '{"workflow_url":"./my-workflow.yaml", "workflow_context":"{\"api_url\":\"https://api.example.com\",\"tenant\":\"example\"}"}'
```

**ジョブ引数（WorkflowRunArgs）で指定する場合：**

ランナー設定の `workflow_context` とマージされます。両方に同じキーがある場合は設定側の値が使われます。

設定でワークフローを固定したワーカー（`allow_workflow_source_override`が無効）では、ジョブ引数の`workflow_context`は不正なパラメータのエラーになり、ワークフローは始まりません（未指定と`{}`は受け付けます）。ジョブを投入できる者が、固定したワークフローが読む変数を変えられないようにするためです。

```shell
# 実行時にコンテキスト変数を渡す（設定にワークフローを持たないワーカー、またはランナーの直接実行）
$ ./target/release/jobworkerp-client job enqueue \
    --worker "AnyWorkflow" \
    --args '{"workflow_url":"./my-workflow.yaml", "input":"/home", "workflow_context":"{\"api_url\":\"https://api.example.com\",\"max_retries\":3}"}'
```

#### 参照方法

jq構文では `$変数名`、Liquidテンプレート構文では `{{ 変数名 }}` で参照できます：

```yaml
do:
  - callApi:
      run:
        function:
          runnerName: HTTP_REQUEST
          arguments:
            # jq構文: $変数名 で参照
            url: ${"$api_url" + "/data"}
            maxRetries: ${$max_retries}
  - notify:
      run:
        function:
          runnerName: COMMAND
          arguments:
            # Liquidテンプレート構文: {{ 変数名 }} で参照
            command: "echo"
            args: ["$${API URL is {{ api_url }}}"]
```

#### 同じ名前の変数の優先順位

jq構文（`${}`）では、組み込みの名前（`$input`、`$output`、`$context`、`$runtime`、`$workflow`、`$task`）が、同じ名前のコンテキスト変数より優先されます。タスクの入力のキーは変数になりません（`.name` で読みます）。

Liquidテンプレート構文（`$${}`）では、タスクの入力がJSONオブジェクトのとき、そのトップレベルのキーも変数として読めます。同じ名前があるときは、上にあるものが優先されます。

1. 組み込みの名前（`input`、`output`、`context`、`runtime`、`workflow`、`task`、`secrets`）と、ランナー設定の`workflow_context`のキー
2. タスクの入力のキー
3. ジョブ引数の`workflow_context`のキーと、`set`や`export.as`で実行中に足した変数

1の保護は名前で決まります。`set`や`export.as`でランナー設定の`workflow_context`と同じ名前の変数を上書きすると、上書きした値が入力のキーより優先されます。`run.workflow`で実行する子ワークフローでは、親から受け継いだコンテキストのキーは3になります。

信頼しない入力を受けるワーカー（LLMのツールなど）では、安全に関わる値（宛先、権限、プロンプトの固定部分など）は、ランナー設定の`workflow_context`か、jqの式で読んでください。`set`した変数をLiquidで読んではいけません。入力のスキーマで`additionalProperties: false`にして、知らないキーを断る方法もあります。

#### export.asによるコンテキスト変数の追加

タスクの `export.as` を使うと、タスクの出力をコンテキスト変数として保存し、後続タスクで参照できます：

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

## スキーマ定義

- [Open Workflow DSL仕様 v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl.md) - ベースとなる公式DSL仕様
- [Open Workflow DSLリファレンス v1.0.0](https://github.com/open-workflow-specification/specification/blob/v1.0.0/dsl-reference.md) - 公式DSLの各タスク・プロパティの詳細リファレンス
- [Open Workflow Schema v1.0.0](https://open-workflow-specification.org/schemas/1.0.0/workflow.json) - 公式JSON Schema
- [jobworkerp-rs拡張スキーマ (runner/schema/workflow.yaml)](https://github.com/jobworkerp-rs/jobworkerp-rs/blob/main/runner/schema/workflow.yaml) - jobworkerp-rs固有の拡張を含むスキーマ定義

## エージェントSkillによるワークフロー作成

[Claude Code](https://docs.anthropic.com/en/docs/claude-code)に[jobworkerp-workflow-plugin](https://github.com/jobworkerp-rs/jobworkerp-workflow-plugin)をインストールすると、`/jobworkerp-workflow` Skillが利用可能になります。このSkillを使うことで、自然言語でワークフローの要件を記述するだけで、jobworkerp-rs Custom Open Workflow DSL v1.0.0に準拠したYAML定義を自動生成できます。

Skillはfunction/runner/workerタスク定義、各ランナーの設定・引数スキーマ、jq/Liquid変数展開、フロー制御（for, switch, fork）、エラーハンドリング（try-catch）等のDSL仕様を参照して正確なワークフローを生成します。

セットアップ手順は [jobworkerp-workflow-plugin リポジトリ](https://github.com/jobworkerp-rs/jobworkerp-workflow-plugin) を参照してください。

## 公式Open Workflow仕様との違い

jobworkerp-rsのワークフローDSLは、公式仕様のロジック構築部分を採用していますが、エコシステムや運用機能には準拠していません。

**採用している部分（フロー制御・ロジック構築）:**
- タスク定義: `do`, `for`, `fork`, `switch`, `try`, `set`, `raise`, `wait`, `run`（拡張あり）
- `run`タスク: 公式仕様の`run.script`（language, code/source, arguments, environment）と同様の構造、および`run.shell` / `run.container` / jobworkerp独自のsource指定形式を持つ`run.workflow`を採用
- `call`タスク: `call: http` の基本的なHTTP呼び出し（method, endpoint, headers, query, body, output）を採用。endpoint の `authentication`（bearer / basic）にも対応。`call: grpc` の unary 呼び出し（service の name/host/port、method、arguments）にも対応（サーバーリフレクション利用、service の `authentication` は bearer のみ）
- ランタイム式: jq構文（`${}`）によるデータ変換（加えてLiquidテンプレート構文（`$${}`）を独自拡張）
- フロー制御: `then`プロパティによるフロー制御（`continue`, `exit`, `end`, `wait` ディレクティブ。`then: wait` の配置と再開条件は[待機とチェックポイントからの再開](#待機とチェックポイントからの再開)を参照）
- 入出力変換: `input.from`, `output.as`, `export.as`

`run.shell` / `run.container` / `run.workflow` は、公式タスク定義そのものではありません：

- `run.shell`: `withMemoryMonitoring`、`treatNonzeroAsError`、`successExitCodes`、`inheritEnvironmentNames` は jobworkerp 拡張です。前の 3 つは、監視と、終了コードをタスク失敗として扱う条件に影響します。
- `run.shell` / `run.script` の環境変数: 起動するプロセスは、Worker の環境変数のうち基本の集合（[起動したプロセスの環境変数](runners/builtin.md#起動したプロセスの環境変数)）だけを引き継ぎます。`run.script` では `uv pip install` も同じです（[スクリプトと uv の環境変数](runners/builtin.md#スクリプトと-uv-の環境変数)）。
  - `environment`（変数名と値の map）: 設定する変数です。`run.shell` では値をランタイム式として評価し、文字列にならなければ `configuration` エラーになります。名前は評価しません。`run.script` では値も評価しません。
  - `inheritEnvironmentNames`（名前のリスト）: 基本の集合に加えて引き継ぐ Worker の変数の名前です。末尾の `*` は前方一致です。ランタイム式として評価しないので、名前はワークフローに書いた値だけで決まります。
  - `run.shell` の 2 つは、COMMAND を実行する一時 Worker の settings（`env_options`）として保存されます。`run.script` の `environment` は job の args（`env_vars`）に、`inheritEnvironmentNames` は PYTHON_COMMAND の settings（`env_options.inherit_names`）になります。どちらも保存されるので、秘密を `environment` の値に入れないでください（`run.shell` では、`$_secrets` や jq の `env` で入れた値も評価後の値で保存されます）。秘密は Worker の環境変数に置き、`inheritEnvironmentNames` で名前を指定してください。
- `run.container`: `timeoutSec`、`treatNonzeroAsError`、`successExitCodes` は jobworkerp 拡張です。ジョブタイムアウトと、終了コードをタスク失敗として扱う条件に影響します。
- `await` は **すべての** `run.*` インスタンス（`run.runner` / `run.function` / `run.worker` / `run.script` / `run.workflow` / `run.shell` / `run.container`）で利用できる共通オプションです。`await: false` は完了を待たずジョブを fire-and-forget で投入し、現在のタスク入力をタスク出力にして続行します。デフォルトは `await: true` です。（`useStreaming: true` の場合、ストリーミングは runner result の収集を前提とするため `await: false` は拒否されます。）
- `return` は process result `{code, stdout, stderr}` を生成する process タスク（`run.script` / `run.shell` / `run.container`）で利用できます。runner / function / worker / workflow は runner 定義の出力型を持つため `return` を拒否します。`return` は `stdout`、`stderr`、`code`、`all`、`none` を受け付け、デフォルトは `stdout`（**stdout の生文字列**）、`return: all` は `{code, stdout, stderr}` を出力します。`run.script` のデフォルト `stdout` は stdout のテキストをそのまま返します。Open Workflow v1.0.0 の process result 契約に合わせ、**JSON への自動パースは行いません**。構造化出力を扱うには、スクリプトで JSON を出力して返り値の文字列をパースするか、`return: all` を使用してください。
  - 終了コードの扱いは process タスク間で異なります。`run.shell` / `run.container` は `treatNonzeroAsError` / `successExitCodes` 拡張を受け付け、デフォルトでは非ゼロ終了をタスク失敗にしません。そのため `return: code` や `return: all` の `code` フィールドで非ゼロの終了コードを取得できます。`run.script` にはこの手段がなく、非ゼロ終了は `return` 適用前に必ずタスク失敗となるため、script の `return: code` / `return: all` で観測できる `code` は成功時（`0`）のみです。
- `run.container`: `useStreaming: true` では DOCKER の `run_stream` メソッドで実行し、コンテナの出力を書き込まれた時点で受け取ります（`StreamingData` イベント）。後段に渡す結果と `return` は、stream 全体をまとめた結果から作るので、`useStreaming` の有無で変わりません。`useStreaming: true` では `timeoutSec` 以外の時間の上限の扱いが変わります（[DOCKER runner のメソッド](runners/builtin.md#docker-runner-のメソッド)）。
- `run.script`: streaming は未対応です（PYTHON_COMMAND runner にストリーミング出力がないため）。script タスクは `useStreaming: false`（デフォルト）で実行する必要があります。タスク自身の `useStreaming` が false であれば、streaming 実行中のワークフロー内でも実行できます。
- `run.workflow`: `workflowData` / `workflowUrl` はネストしたワークフローの source を指定する jobworkerp 拡張です。公式の workflow process 参照形式はここでは未実装です。親 workflow context は暗黙的に引き継がれ、`workflowContext` は DSL field として定義しません。
- `call: http`: `output: response` は公式仕様の HTTP Response の形 `{ request: { method, uri, headers }, statusCode, headers, content }` を出力します。`request` は実際に送ったリクエストで、`Authorization` / `Proxy-Authorization` / `Cookie` ヘッダーの値、URI のユーザー情報（`user:password@`）、`$secrets` で参照した secret の値（URI 内でパーセントエンコード・フォームエンコードされたものを含む）は `***` に置き換えられます。ワークフロー変数など `$secrets` 以外から渡した値はマスクされないため、認証情報は `use.secrets` で宣言して `$secrets` から参照してください。また、secret を式で加工した値（例: `${ $secrets.KEY | ascii_upcase }`）は元の secret と一致しないためマスクされません。ただし `authentication` で送る認証情報は、加工後の実際に送る値でマスクされます。応答の `headers` は同名のヘッダーを `, ` で連結した文字列になります（`Set-Cookie` は連結すると値の区切りが曖昧になる点に注意してください）。
- `call: grpc`: 公式の `service`（name / host / port / authentication）、`method`、`arguments` を採用した unary 呼び出しです。jobworkerp の GRPC runner へアダプター変換され、`arguments` は JSON ボディとしてサーバーリフレクション経由で protobuf に変換されます（`use_reflection` 有効が前提）。成功時の出力は `{ code, body, metadata, message? }` に整形され、`body` はレスポンスを JSON パースした構造です。非 OK status はエラーになります（[エラーの種類](#エラーの種類)を参照）。GRPC runner 自体は proto descriptor 指定に対応していますが、workflow executor の公式 `proto`（externalResource）受け入れ解除は後続作業のため、現時点の `call: grpc` では実行時に拒否されます。service の `authentication` は bearer のみ対応で、basic は拒否されます（GRPC runner の単一 `auth_token` フィールドでは表現できないため）。server streaming は未対応です。

例：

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

**採用していない部分:**
- **スケジュール・イベント駆動**: 公式仕様の`schedule`（cron, interval）、`listen`/`emit`（CloudEventsベースのイベント待機・発行）は未対応。ジョブのスケジューリングはjobworkerp-rsの[定期実行ジョブ機能](operations.md)で実現します
- **外部サービス呼び出し（call task）**: `call: http`（endpoint の `authentication` は `bearer` / `basic` scheme に対応）と `call: grpc` の unary 呼び出し（service の `authentication` は `bearer` のみ）に対応しています。`call: grpc` の `proto`（externalResource、リフレクションを使うため）・basic 認証・server streaming、AsyncAPI、OpenAPI、named function call、HTTP の `digest` / `oauth2` / `oidc` / `certificate` scheme、HTTP `output: raw` は未対応です
- **await / return の適用範囲**: `await` はすべての `run.*` インスタンスで利用できます（`await: false` = fire-and-forget）。`return` は process タスク（script / shell / container）で利用でき、runner / function / worker / workflow は拒否します。`useStreaming: true` の場合、すべてのインスタンスで `await: false` は拒否されます（`run.script` は `useStreaming: true` 自体が未対応）
- **認証・シークレット管理**: `call: http` の endpoint 認証向けに `use.authentications`（`authentication: { use: <name> }` で参照する bearer/basic の名前付きポリシー）、`use.secrets`（secret 名の宣言）、公式の `secretBasedAuthenticationPolicy`（`bearer: { use: <name> }` / `basic: { use: <name> }`）、`$secrets` 変数に対応しています。secret 値は workflow 定義に平文で書きません。名前を `use.secrets` で宣言し、各値は環境変数 `WORKFLOW_SECRET_<大文字スネーク名>` で供給します（例 `github-token` → `WORKFLOW_SECRET_GITHUB_TOKEN`）。bearer の env 値は token 文字列（または `{"token": "..."}` JSON）、basic は `{"username": "...", "password": "..."}` JSON です。scheme 値への secret バインドは3通り: (1) 公式の `bearer: { use: <name> }` / `basic: { use: <name> }` 参照、(2) ランタイム式 `bearer: { token: "${ $secrets.<name> }" }`、(3) リテラルのインライン値（認証情報では非推奨）。`{ use }` と `$secrets` のどちらも宣言済みの名前のみ解決し、未宣言の参照は `authorization` エラーで環境変数を読みません（jq の `null`・Liquid の空文字へ静かに展開されることはありません）。`$secrets` は `call` タスクの評価時にのみ注入され、workflow context へは書き戻されません。`secrets` は予約名であり、ワークフロー入力に `{"secrets": {...}}` が含まれていても式評価時の `$secrets`（認証情報）を上書きできません。secret 由来の `Authorization` ヘッダー値は debug ログでマスクされます。`digest` / `oauth2` / `oidc` / `certificate` scheme は未対応です。（LLM の API キーなどその他の認証情報は引き続き Runner 設定や環境変数で管理します。）
- **実行時に渡す secret（`_secrets`）**: `$secrets` を使えるのは `call` タスクだけです。CI の job token を COMMAND の `stdin` に渡す場合など、ほかのタスクに secret を渡すには、workflow context の予約キー `_secrets` に入れます（ジョブ引数またはランナー設定の `workflow_context`。例 `{"_secrets": {"token": "..."}}`）。タスクからは `${ $_secrets.token }` で参照します。`_secrets` の中の文字列はすべて、ログでマスクされます。対象は、エンジンが出すタスクの入力・出力・引数の debug ログ、エンジンが投入するジョブの引数とランナー設定の debug ログ、WORKFLOW ジョブの `workflow_context` の `_secrets` です。4 文字未満の値は、ログの文字列全体と一致するときだけマスクします（部分一致で置き換えると、ほとんどの文字列が崩れて読めなくなるため）。数値や真偽値はマスクしません。また、実行開始時（チェックポイントから再開する場合はその時点）の `_secrets` が対象で、実行中に `set` や `export` で書き換えた値は対象になりません。保存される場所や返される値ではマスクされません。ジョブの結果に残るジョブ引数、context の checkpoint、タスクの出力（OpenTelemetry の span の属性を含む）、コマンドが出力した内容がこれにあたります。式で加工した値も、元の値と一致しないためマスクされません。コマンドに secret を渡すときは、COMMAND ランナーが info レベルでログに出す `args` ではなく、`stdin` を使ってください。
- **出力のスキーマ検証**: `output.schema`（タスクとワークフロー）はスキーマ上は受け付けますが、検証しません。値を検査するには、次のタスクの`input.schema`を使ってください
- **カタログ・拡張**: `use.catalogs`（再利用可能コンポーネントの外部コレクション）、`use.extensions`（タスク前後の処理注入）、`use.functions`（外部関数定義）は未対応
- **ライフサイクルイベント**: CloudEventsによるワークフロー/タスクの状態変更通知は未対応。代わりにgRPCストリーミングでリアルタイム監視が可能です

**jobworkerp-rs独自の拡張:**
- `run.function` / `run.runner` / `run.worker`: jobworkerp-rsのジョブ実行基盤をワークフローから統一的に利用（組み込みRunner, MCPサーバー, プラグイン等）
  - `run.runner` と `run.function` の `options.channel` は実行時の式として評価されるので、channel をワークフローの入力から指定できます（例 `channel: '${ $workflow.input.docker_channel }'`）。結果が `null` か空文字なら、デフォルトの channel を使います。`useStatic: true` の worker は、作成時の channel を使い続けます。runner pool の大きさがその channel で決まるためで、別の channel を指定しても無視し、ログに warn を出します。
- `useStreaming`によるストリーミング実行（LLM等の長時間タスクの進捗監視）
- `checkpoint`によるチェックポイント・リスタート機能（[待機とチェックポイントからの再開](#待機とチェックポイントからの再開)を参照）
- Liquidテンプレート構文（`$${}`）による文字列テンプレート
- `catch.errors.with.type` の URI テンプレート照合（`{name}` のプレースホルダー）

## 関連ドキュメント

- [ストリーミング](streaming.md) - ワークフローステップのストリーミング実行
