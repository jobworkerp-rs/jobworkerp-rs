# gRPC によるプラグインのインストール（PluginService）

`PluginService` を使うと、クライアントから動いているサーバーにプラグインのライブラリを送り、runner として登録できます。インストールしたプラグインの別の版への更新、アンインストール、インストール済みの一覧の取得もできます。`PLUGINS_RUNNER_DIR` にファイルを置いてサーバーを再起動する方法の代わりに使えます。

- 既定では無効です。
- Standalone のストレージ（`STORAGE_TYPE=Standalone`）でだけ使えます。1 つのプロセスでインストールした runner は、Scalable 構成のほかの worker プロセスに伝わらないためです。
- 素の gRPC でだけ使えます。Admin UI を含む gRPC-Web のクライアントからは使えません。
- インストールできるのは [V2 のプラグイン](plugin-development-v2.md) だけです。

## セキュリティ

プラグインのロードは、そのコードをサーバーのプロセスの中で、サーバーの権限で実行することです。`PluginService` を呼べる人は、ホストで任意のコードを実行できます。

- `AUTH_TOKEN` を設定してください。設定せずにインストールを有効にすると、起動時に警告を出すだけです。空の値（`AUTH_TOKEN=`）も、何も守らないのでこの警告の対象になります。ただし認証は有効になり、クライアントは空の `jobworkerp-auth` ヘッダーを送らなければなりません。認証をなくすには、変数そのものを設定しないでください。
- `AUTH_TOKEN` は全サービスで共有する 1 つの token で、インストール用の権限の区別はありません。ジョブを投入できるクライアントは、プラグインもインストールできます。
- サーバーは TLS を持ちません。TLS の proxy を前に置かなければ、token は平文で流れます。`GRPC_ADDR` は既定で `0.0.0.0` で待ち受けるので、ポートには信頼できるネットワークからだけ届くようにしてください。
- `AUTH_TOKEN` なしで動かす Admin UI と同じサーバーでは、インストールを有効にしないでください。どうしても有効にするなら、gRPC のポートに信頼できるホストからだけ届くようにしてください。
- サーバーは `PluginService` を、素の gRPC の content type を持つ HTTP/2 の request にだけ返し、gRPC-Web は断ります。そのためブラウザからは届きません。gRPC-Web を素の gRPC に変換する proxy（Envoy など）を置くと、この守りはなくなります。
- 信頼できる入手元のファイルだけをインストールしてください。SHA-256 の確認が守るのは転送の整合で、中身の安全ではありません。後述のシンボルの検査はファイルを実行せずにヘッダーを読みますが、細工したファイルへの防御にはなりません。

## 有効にする

| 環境変数 | 説明 | 既定値 |
|----------|------|--------|
| `PLUGIN_INSTALL_ENABLED` | `PluginService` を有効にする。`true`、`false`、`1`、`0`（大文字小文字を問わない）。ほかの値は起動時にエラーで止まる | false |
| `PLUGIN_INSTALL_DIR` | インストールしたプラグインを置くディレクトリの絶対パス。有効にするなら必須。[専用ディレクトリ](#専用ディレクトリ)を参照 | (なし) |
| `PLUGIN_INSTALL_MAX_BYTES` | 受け付けるライブラリのファイルの最大のバイト数（単位を付けない正の整数）。有効なときだけ検査し、そのときに不正な値なら起動時にエラーで止まる | 1073741824 (1 GiB) |

grpc-front と all-in-one は、runner をロードする前の起動時にこれらを検査します。次のいずれかで起動が止まります。

- `PLUGIN_INSTALL_DIR` がない、相対パス、または存在するディレクトリでない。
- `PLUGINS_RUNNER_DIR` のどれかの項目が、専用ディレクトリと同じか、その中にある。親のディレクトリは問題ありません。プラグインの走査はサブディレクトリを見ないので、既定の `PLUGINS_RUNNER_DIR=./` の下に専用ディレクトリを置けます。
- 別のプロセスが専用ディレクトリを使っている（後述）。

`STORAGE_TYPE=Scalable` では、サーバーは警告を出し、`PluginService` は `GetCapabilities` 以外の呼び出しを `SCALABLE` で断ります。

`PLUGIN_INSTALL_DIR` は、インストールが無効でも効きます。これを設定したすべてのプロセス（worker、MCP サーバー、AG-UI サーバーを含む）は次のようにします。

- ファイルが専用ディレクトリの中にある（symlink を通じたものを含む）PLUGIN の runner の作成（`RunnerService.Create`）を、`INVALID_ARGUMENT` で断る。
- 専用ディレクトリの中のファイルと、そこを指す symlink を、`PLUGINS_RUNNER_DIR` の走査から除く。

`PluginService` を使わないなら設定しないでください。

## 専用ディレクトリ

サーバーは、インストールしたファイルを `<PLUGIN_INSTALL_DIR>/<plugin_id>/<SHA-256 の先頭 16 桁>/<file_name>` に置き、その横に版の表記を記録した `install.json` を置きます。runner の `definition` はこのパスです。ディレクトリの中は手で変えないでください。

サーバーは、起動時と各インストールの後に、どの runner も指していない版のディレクトリを消します。ディレクトリを決める前に、この節を読んでください。次の使い方をすると、サーバーがインストールしたプラグインを消します。

- **新しく作った空のディレクトリを、専用に使ってください。** ほかのものがあるディレクトリでは、片付けが `.installing-*` という名前の項目と、plugin id になりうる名前のサブディレクトリの中の 16 桁の 16 進の名前のディレクトリも消します。そうしたサブディレクトリは、空になれば消えます。
- **ディレクトリは 1 つのデータベースと組にしてください。** 別のデータベースで起動したサーバーは、ファイルを指す runner を見つけられず、すべて消します。たとえば次の場合です。
  - 既定の `SQLITE_URL`（`sqlite://jobworkerp.sqlite3?mode=rwc`。作業ディレクトリからの相対パス）のまま、別の作業ディレクトリから起動した。空のデータベースが作られます。
  - メモリの SQLite を使っている。起動のたびに消えます。
  - データベースだけをバックアップから戻した。データベースと専用ディレクトリは一緒にバックアップしてください。
- **ディレクトリを移さないでください。** runner は、インストールしたときのディレクトリの絶対パス（symlink を解決したもの）を指します。ディレクトリが移ると（別の `PLUGIN_INSTALL_DIR`、別の symlink の先、コンテナでの別のマウント先）、ファイルを指す runner がなくなり、次の起動でファイルが消えます。古い runner はロードされないままデータベースに残りますが、`FindInstalledList` にも `RunnerService` の一覧にも現れず、`Uninstall` は `PLUGIN_NOT_FOUND` になります。同じ名前での再インストールは `RUNNER_NAME_TAKEN` で失敗します。戻すには、`PLUGIN_INSTALL_DIR` がインストールしたときの絶対パスに解決されるようにしてサーバーを起動し直してください（空のディレクトリでかまいません）。古い runner が `FindInstalledList` に `NOT_LOADED` として現れ、再インストールでも `Uninstall` でも扱えるようになります。
- **`noexec` でマウントしたファイルシステムを使わないでください。** ライブラリをロードできず、インストールが `LOAD_FAILED` で失敗します。

ディレクトリを使うプロセスは一度に 1 つです。サーバーは動いている間 `<PLUGIN_INSTALL_DIR>/.lock` を排他でロックし、同じディレクトリで 2 つ目のサーバーを起動すると起動に失敗します。このロックは advisory で、ホストの中だけで効きます。ホストをまたいで（NFS などで）共有するディレクトリは守れません。`.lock` はサーバーが止まった後も残りますが、正常です。サーバーが動いている間は消さないでください。

後から `PluginService` を無効にしても、何も消えません。インストールした runner は、起動時にデータベースから引き続きロードされます。消したいなら、無効にする前にアンインストールしてください。

## インストールできるプラグイン

サーバーは、ロードする前にファイルのシンボルの表を読み、次のものだけを受け付けます。

- ホストの形式の共有ライブラリ（Linux は ELF、macOS は Mach-O。universal の Mach-O は断るので、単一アーキテクチャのビルドを送る）で、ホストのライブラリの拡張子（`.so`、`.dylib`）を持つ。
- ホストのアーキテクチャ向けにビルドされている（違えば `ARCH_MISMATCH`）。
- V2 のエントリーポイント（`load_multi_method_plugin_v2`）を持ち、V1 と legacy のエントリーポイントを持たない（そうでなければ `NOT_V2_PLUGIN`）。`register_plugin_v2!` でビルドしたプラグインは、これを満たします。

この検査を通っても、ロードの時点で `LOAD_FAILED` になるものがあります。互換性のないプラグイン ABI の版でビルドしたもの（[ABI バージョンポリシー早見表](plugin-development-v2.md#abi-バージョンポリシー早見表)を参照）や、ホストにない共有ライブラリや C ライブラリ（glibc や musl の版）を必要とするものです。

先に `GetCapabilities` を呼んで、サーバーが受け付けるものを確かめてください。target triple（`x86_64-unknown-linux-gnu` など）、プラグイン ABI の版、大きさの上限、専用ディレクトリの空き容量、CPU の x86-64 の level、ロードできる CUDA のライブラリが分かります。

インストールではプラグインをロードするので、そのコンストラクタが動きます。そこで panic やクラッシュをするプラグインは、[運用](operations.md)に書いたとおり、サーバー全体を落とします。版の更新でこうして落ちた場合、サーバーは前の版で戻ります。runner を新しいファイルに切り替える前に、新しいファイルをロードするためです。

## RPC

RPC はすべて `jobworkerp.service.PluginService` にあります。サーバーに `AUTH_TOKEN` があるなら、ほかのサービスと同じく `jobworkerp-auth` metadata を付けてください（[gRPC 直接利用](grpc-direct-api.md)を参照）。

### GetCapabilities

インストールが使えないときも答えます。

| 項目 | 意味 |
|------|------|
| `enabled` | インストールが使えるか |
| `unavailable_reason` | 使えないときの理由。`DISABLED` か `SCALABLE` |
| `target` | サーバーをビルドした Rust の target triple |
| `abi` | プラグイン ABI の版（`major`、`minor`）。major が同じで、minor がこれ以下のプラグインをロードできる |
| `max_file_bytes` | `PLUGIN_INSTALL_MAX_BYTES` |
| `free_bytes` | 専用ディレクトリの空き容量（分かるとき） |
| `x86_64_level` | サーバーの CPU の x86-64 の microarchitecture level。x86-64-v1〜v4 を 1〜4 で表す（`3` なら AVX2、FMA、BMI2 などが使える）。x86_64 以外では設定しない。これより高い level でビルドしたプラグイン（`-Ctarget-cpu=x86-64-v3` など）は、不正な命令でサーバーを落とす |
| `cuda_libraries` | Linux でインストールが使えるときに設定する。`loadable` は、サーバーがロードできる CUDA Toolkit のライブラリの一覧。プラグインと同じ探し方（`LD_LIBRARY_PATH` と loader の cache）で調べる。調べるのは `libcudart`、`libcublas`、`libcublasLt`、`libnvrtc` の `.so.12`〜`.so.15` だけ（例：`libcudart.so.13`）。空の一覧は、1 つも見つからなかったことを表す。結果は 60 秒のあいだ使い回す |

### Install

client streaming です。最初に `header` のメッセージを送り、続けてファイルを `chunk` のメッセージで送ります。chunk は 1 つ 1 MiB 以下にしてください。4 MiB を超えるメッセージは gRPC の層で断られます。

| header の項目 | 規則 |
|---------------|------|
| `plugin_id` | `[a-z0-9._-]` の 1〜64 文字で、`.` で始まらない。版をまたいでプラグインを見分ける |
| `runner_name` | runner の名前。空でない。版をまたいで変えない |
| `description` | runner の説明 |
| `artifact.version`、`artifact.variant` | `1.2.0` や `cuda12` などの表記。`[A-Za-z0-9._+-]` の 1〜64 文字で、`.` と `..` でない |
| `artifact.file_name` | ライブラリのファイル名。ホストの拡張子を持ち、`.` で始まらず、`/` と NUL を含まず、255 バイト以下 |
| `artifact.size` | ファイルのバイト数。1 以上 |
| `artifact.sha256` | ファイルの SHA-256。小文字の 16 進で 64 桁 |

サーバーは chunk を専用ディレクトリの一時ファイルに書き、何かをロードする前に、大きさ、SHA-256、シンボルの表を確かめます。60 秒何も送らないクライアントは `RECEIVE_STALLED` で打ち切ります。

応答は、インストールしたプラグイン（`installed`）、既存の runner を新しいファイルに切り替えたか（`updated`）、その runner が前に使っていた artifact（`previous`）です。

ファイルを受け取った後は、クライアントが切断しても、サーバーはインストールを最後まで行います。インストールとアンインストールは 1 件ずつ行います。クライアントの期限が切れても、インストールが失敗したとは限りません。`FindInstalledList` で確かめるか、同じインストールを送り直してください（送り直しても問題ありません）。

### Uninstall

プラグインの runner とファイルを消します。`removed_runner_id` は消した runner です。ファイルだけが残っていたときは設定されません。

worker や FunctionSet が使っている runner は、`force` を付けない限り消さずに、`IN_USE` で失敗します。`force` を付けると、それらの worker や FunctionSet は、`RunnerService.Delete` の後と同じく、消えた runner を指したまま残ります。runner のインスタンスを保持する worker（`use_static`）は、それを捨てます。

### FindInstalledList

インストールしたプラグインごとに 1 件をストリームで返します。

| 状態 | 意味 |
|------|------|
| `LOADED` | runner がインストールしたファイルからロードされている |
| `NOT_LOADED` | runner はあるがロードされていない（ファイルのロードに失敗したなど） |
| `LOADED_FROM_OTHER_PATH` | runner の名前のプラグインが、別のファイル（`loaded_path`）からロードされている。[運用上の注意](#運用上の注意)を参照 |
| `FILES_ONLY` | runner がなく、ファイルだけが残っている |

### grpcurl の例

```bash
AUTH_HEADER=(-H "jobworkerp-auth: ${AUTH_TOKEN}")  # サーバーに AUTH_TOKEN があるとき
SERVICE=jobworkerp.service.PluginService

grpcurl -plaintext "${AUTH_HEADER[@]}" localhost:9000 "$SERVICE/GetCapabilities"
grpcurl -plaintext "${AUTH_HEADER[@]}" localhost:9000 "$SERVICE/FindInstalledList"
grpcurl -plaintext "${AUTH_HEADER[@]}" -d '{"plugin_id":"my-plugin"}' \
  localhost:9000 "$SERVICE/Uninstall"
```

`Install` は、複数の JSON のメッセージを標準入力（`-d @`）から流します。chunk は base64 にします。GNU coreutils と jq を使う例です。macOS に付属のコマンドには、この例の option がないものがあります。macOS では Homebrew で coreutils を入れ、その GNU のコマンドを `PATH` の先頭に置いてください（`export PATH="$(brew --prefix coreutils)/libexec/gnubin:$PATH"`）。`LIB` には `.dylib` のファイルを指定します。

```bash
LIB=target/release/libmy_plugin.so
{
  jq -nc --arg file "$(basename "$LIB")" \
    --arg size "$(stat -c %s "$LIB")" \
    --arg sha256 "$(sha256sum "$LIB" | cut -d' ' -f1)" \
    '{header: {plugin_id: "my-plugin", runner_name: "MyPlugin",
               description: "My plugin 1.0.0",
               artifact: {version: "1.0.0", variant: "cpu", file_name: $file,
                          size: $size, sha256: $sha256}}}'
  split -b 1048576 --filter='printf "{\"chunk\":\"%s\"}\n" "$(base64 -w0)"' "$LIB"
} | grpcurl -plaintext "${AUTH_HEADER[@]}" -d @ localhost:9000 "$SERVICE/Install"
```

## 新規のインストール、版の更新、送り直し

`plugin_id` ごとに runner は 1 つです。

- **最初のインストール**では、`runner_name` の名前の runner を作ります。その名前を、ほかの runner、`PLUGINS_RUNNER_DIR` からロードしたプラグイン、組み込みの runner が使っていれば、`RUNNER_NAME_TAKEN` で失敗します。
- **インストール済みの `plugin_id` の別の版**では、その runner を新しいファイルに切り替えます。runner の ID は変わらないので、それを使う worker はそのまま動き、runner のインスタンスを保持する worker（`use_static`）も新しい版に切り替わります。別の `runner_name` を送ると `RUNNER_NAME_CHANGED` で失敗します。
- **同じファイルの送り直し**では、runner を変えずに成功し、記録した表記（`version`、`variant`、インストールの時刻）だけを書き換えます。`description` を変えれば、runner の説明も変わります。
- 同じ中身のファイルを別の `file_name` で送ると、`INTERNAL` で失敗します。1 つのビルドのファイル名は変えないでください。

前の版のライブラリは、サーバーを再起動するまでメモリに残ります（ファイルは消えます）。実行中のジョブは前の版のまま終わります。

runner の settings や引数のスキーマを変える版では、既存の worker の設定や、それらのためにキューにあるジョブが合わなくなることがあります。worker を更新するか、そうした版は新しい `plugin_id` でインストールしてください。

## エラー

`PluginService` のエラーは、domain が `jobworkerp.plugin_install` の `google.rpc.ErrorInfo` と、次のいずれかの reason を持ちます。grpcurl は、この `ErrorInfo`（reason、domain、metadata）を `Details` に表示します。

| コード | reason | 意味 |
|--------|--------|------|
| `INVALID_ARGUMENT` | `INVALID_HEADER` | header の項目が上の規則に合わない |
| | `SIZE_MISMATCH` | 受け取ったバイト数が `size` と違う |
| | `SHA256_MISMATCH` | ファイルの SHA-256 が `sha256` と違う |
| | `NOT_V2_PLUGIN` | このホストの形式の V2 プラグインの共有ライブラリでない |
| | `ARCH_MISMATCH` | 別のアーキテクチャ向けにビルドされている |
| | `UNEXPECTED_MESSAGE` | ストリームが header で始まらない、または 2 つ目の header や空のメッセージがある |
| `FAILED_PRECONDITION` | `DISABLED` | インストールが無効 |
| | `SCALABLE` | サーバーが Scalable のストレージを使っている |
| | `RUNNER_NAME_TAKEN` | `runner_name` をほかの runner やロード済みのプラグインが使っている |
| | `RUNNER_NAME_CHANGED` | その `plugin_id` が別の `runner_name` でインストールされている |
| | `AMBIGUOUS_RUNNER` | その `plugin_id` のファイルを複数の runner が使っている。余分な runner を消す |
| | `IN_USE` | worker や FunctionSet が runner を使っている（`force` なしのアンインストール）。metadata の `workers` と `function_sets` に名前の JSON 配列（先頭の 20 件まで）、`worker_count` と `function_set_count` に総数が入る |
| | `LOAD_FAILED` | ライブラリのロードに失敗した。message にロードのエラーが入る |
| `RESOURCE_EXHAUSTED` | `NO_SPACE` | 専用ディレクトリの空き容量が足りない |
| | `TOO_LARGE` | ファイルが `PLUGIN_INSTALL_MAX_BYTES` より大きい |
| `DEADLINE_EXCEEDED` | `RECEIVE_STALLED` | クライアントが 60 秒何も送らなかった |
| `NOT_FOUND` | `PLUGIN_NOT_FOUND` | その `plugin_id` の runner もファイルもない |

この `ErrorInfo` を持たないエラーは、`PluginService` が理由を付けなかったものです。

- `INTERNAL`：サーバーの失敗（ストレージ、データベース）。詳細はサーバーのログにあります。
- 手前の層のエラー：token の検査の `UNAUTHENTICATED`、4 MiB を超えたメッセージに対する gRPC の層のエラー、取り消し、gRPC-Web や HTTP/1.1 の request に対する HTTP 415。

## 運用上の注意

- **ロードの timeout。** ライブラリのロードは `PLUGIN_LOAD_TIMEOUT_SECS`（既定 10 秒）、プラグインのインスタンスの作成は `PLUGIN_INSTANTIATE_TIMEOUT_SECS`（既定 5 秒。[詳細設定](configuration-advanced.md)を参照）で打ち切ります。大きなプラグインでは上げてください。timeout したロードは、終わるまで裏で動き続けます。
- **ロードはほかのプラグインを待たせます。** プラグインのロード（インストールや版の更新）の間は、どのプラグインのジョブの開始も、ロード済みのプラグインを見る呼び出し（`FindInstalledList` など）も待たされます。
- **片付け。** サーバーは、起動時と各インストールの後に、どの runner も指していないファイルを消し、消すたびにログに残します。インストールしたプラグインの runner を `RunnerService.Delete` で消すと、ファイルはそれまで `FILES_ONLY` として残ります。代わりに `Uninstall` を使ってください。
- **プラグインの名前。** プラグインの名前は、ファイル名ではなく、プラグインが名乗る名前です。インストールの後で、インストールした runner の名前を名乗るプラグインのファイルを `PLUGINS_RUNNER_DIR` に足すと、次の起動でそちらが先にロードされます。インストールしたプラグインは `LOADED_FROM_OTHER_PATH` になり、それをアンインストールすると、もう一方のプラグインも次の再起動まで外れます。

## 更新するとき

データベースの移行は要りません。更新の後は、有効かどうかにかかわらず、すべてのサーバーの reflection に `PluginService` が出ます。クライアントは、この版の proto の定義を使ってください。
