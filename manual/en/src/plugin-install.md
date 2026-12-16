# Installing Plugins over gRPC (PluginService)

`PluginService` lets a client send a plugin library to a running server, which registers it as a runner. A client can also update an installed plugin to another version, uninstall it, and list what is installed. It is an alternative to copying files into `PLUGINS_RUNNER_DIR` and restarting.

- Disabled by default.
- Standalone storage only (`STORAGE_TYPE=Standalone`): a runner installed in one process would not reach the other worker processes of a Scalable deployment.
- Plain gRPC only. gRPC-Web clients, including the Admin UI, cannot use it.
- Only [V2 plugins](plugin-development-v2.md) can be installed.

## Security

Loading a plugin runs its code inside the server process with the server's privileges. Anyone who can call `PluginService` can run arbitrary code on the host.

- Set `AUTH_TOKEN`. When installing is enabled without it, the server only logs a warning at startup. An empty value (`AUTH_TOKEN=`) guards nothing and gets the same warning, but it still turns authentication on: clients must send an empty `jobworkerp-auth` header. To turn authentication off, leave the variable unset.
- `AUTH_TOKEN` is a single token shared by every service. There is no separate permission for installing: any client that can enqueue jobs can install plugins.
- The server has no TLS. Without a TLS proxy in front of it, the token travels in plain text. `GRPC_ADDR` listens on `0.0.0.0` by default; restrict the port to a trusted network.
- Do not enable installing on a server used with the Admin UI, which is run without `AUTH_TOKEN`. If you must, make sure only trusted hosts can reach the gRPC port.
- The server serves `PluginService` only to HTTP/2 requests with a plain gRPC content type, and refuses gRPC-Web, so browsers cannot reach it. A proxy that converts gRPC-Web to plain gRPC (such as Envoy) removes that protection.
- Install only files from a source you trust. The SHA-256 check guards the transfer, not the content. The symbol check described below reads the file's headers without running it, but it is not a defense against a crafted file.

## Enabling

| Environment Variable | Description | Default |
|----------------------|-------------|---------|
| `PLUGIN_INSTALL_ENABLED` | Enables `PluginService`. Accepts `true`, `false`, `1` and `0` (case-insensitive). Any other value stops the server at startup | false |
| `PLUGIN_INSTALL_DIR` | Absolute path of the directory the installed plugins are kept in. Required when enabled. See [The install directory](#the-install-directory) | (none) |
| `PLUGIN_INSTALL_MAX_BYTES` | Largest library file accepted, in bytes (a positive integer without a unit). Checked only when enabled; an invalid value then stops the server | 1073741824 (1 GiB) |

grpc-front and all-in-one check these at startup, before they load any runner. Each of the following stops the server:

- `PLUGIN_INSTALL_DIR` is missing, relative, or not an existing directory.
- An entry of `PLUGINS_RUNNER_DIR` is the install directory or inside it. A parent directory is fine, because the plugin scan does not look into subdirectories, so the default `PLUGINS_RUNNER_DIR=./` can contain the install directory.
- Another process holds the install directory (see below).

With `STORAGE_TYPE=Scalable`, the server logs a warning and `PluginService` refuses every call except `GetCapabilities` with `SCALABLE`.

`PLUGIN_INSTALL_DIR` has an effect even when installing is disabled. Every process that sets it, including the worker and the MCP and AG-UI servers:

- refuses to create a PLUGIN runner (`RunnerService.Create`) whose file is in the directory, including through a symlink, with `INVALID_ARGUMENT`;
- leaves the files of the directory, and symlinks to them, out of its `PLUGINS_RUNNER_DIR` scan.

Do not set it unless you use `PluginService`.

## The install directory

The server keeps each installed file at `<PLUGIN_INSTALL_DIR>/<plugin_id>/<first 16 hex digits of the SHA-256>/<file_name>`, with an `install.json` beside it that records the version labels. The runner's `definition` is that path. Do not change anything in the directory by hand.

At startup and after each install, the server removes the version directories that no runner points to. Read this section before choosing the directory: the following setups make the server delete installed plugins.

- **Use a new, empty directory dedicated to this.** The cleanup also removes, in a directory that held other things, any entry named `.installing-*`, and in each subdirectory whose name could be a plugin id, any directory named with 16 hex digits; such a subdirectory left empty is removed too.
- **Pair the directory with one database.** A server started on another database finds no runner pointing to the files and removes them all. This happens, for example:
  - when the server starts from another working directory with the default `SQLITE_URL` (`sqlite://jobworkerp.sqlite3?mode=rwc`, relative to the working directory), which creates an empty database;
  - with an in-memory SQLite database, at every start;
  - when only the database is restored from a backup. Back up the database and the install directory together.
- **Do not move the directory.** The runners point to the absolute path, with symlinks resolved, that the directory had at install time. After the directory moves (another `PLUGIN_INSTALL_DIR`, another symlink target, another mount path in a container), no runner points to the files, and the next start removes them. The old runners stay in the database unloaded, but neither `FindInstalledList` nor the `RunnerService` lists show them, `Uninstall` fails with `PLUGIN_NOT_FOUND`, and installing under the same names fails with `RUNNER_NAME_TAKEN`. To recover, make `PLUGIN_INSTALL_DIR` resolve to the install-time absolute path again (an empty directory will do) and restart the server: the old runners then show up in `FindInstalledList` as `NOT_LOADED`, and installing again or `Uninstall` handles them.
- **Do not use a file system mounted `noexec`.** The library cannot be loaded, and installs fail with `LOAD_FAILED`.

One process uses the directory at a time: the server holds an exclusive lock on `<PLUGIN_INSTALL_DIR>/.lock` for as long as it runs, and a second server on the same directory fails to start. The lock is advisory and local to the host; it does not protect a directory shared between hosts (for example over NFS). The `.lock` file stays after the server stops, which is normal; do not delete it while a server runs.

Disabling `PluginService` later does not remove anything: the installed runners keep loading from the database at startup. Uninstall them first if you want them gone.

## Which plugins can be installed

The server reads the file's symbol table before loading it and accepts it only if:

- it is a shared library in the host's format (ELF on Linux, Mach-O on macOS; universal Mach-O files are refused, so send a single-architecture build) with the host's library extension (`.so`, `.dylib`);
- it is built for the host's architecture (otherwise `ARCH_MISMATCH`);
- it exports the V2 entry point (`load_multi_method_plugin_v2`) and none of the V1 or legacy ones (otherwise `NOT_V2_PLUGIN`). Plugins built with `register_plugin_v2!` meet this.

Some mismatches pass this check and fail only when the library is loaded, with `LOAD_FAILED`: a plugin built against an incompatible plugin ABI version (see the [ABI version policy](plugin-development-v2.md#abi-version-policy-quick-reference)), or one that needs shared libraries or a C library (glibc or musl version) the host does not have.

Call `GetCapabilities` first to find what the server accepts: its target triple (such as `x86_64-unknown-linux-gnu`), its plugin ABI version, the size limit, the free space in the install directory, the x86-64 level of its CPU, and the CUDA libraries it can load.

Installing loads the plugin, which runs its constructor. A plugin that panics or crashes there takes the whole server down, as described in [Operations](operations.md). When an update crashes this way, the server comes back with the previous version, because the new file is loaded before the runner is switched to it.

## RPCs

All RPCs are in `jobworkerp.service.PluginService`. When the server has `AUTH_TOKEN`, send the `jobworkerp-auth` metadata as for the other services (see [Direct gRPC Usage](grpc-direct-api.md)).

### GetCapabilities

Answers even when installing is unavailable.

| Field | Meaning |
|-------|---------|
| `enabled` | Whether installing is available |
| `unavailable_reason` | `DISABLED` or `SCALABLE`, when it is not |
| `target` | The Rust target triple the server was built for |
| `abi` | The plugin ABI version (`major`, `minor`): plugins of the same major version and a minor version not above this one can be loaded |
| `max_file_bytes` | `PLUGIN_INSTALL_MAX_BYTES` |
| `free_bytes` | Free space in the install directory, when available |
| `x86_64_level` | The x86-64 microarchitecture level of the server's CPU, 1 to 4 for x86-64-v1 to v4 (`3` means AVX2, FMA, BMI2 and the like are available); unset on other architectures. A plugin built for a higher level (`-Ctarget-cpu=x86-64-v3`) crashes the server with an illegal instruction |
| `cuda_libraries` | When installing is available on Linux: `loadable` lists the CUDA Toolkit libraries the server can load, probed the way plugins are loaded (`LD_LIBRARY_PATH` and the loader cache). Only `libcudart`, `libcublas`, `libcublasLt` and `libnvrtc` with `.so.12` to `.so.15` are tried, for example `libcudart.so.13`; an empty list means none was found. The result is kept for 60 seconds |

### Install

A client stream: first a message with `header`, then the file in messages with `chunk`, each at most 1 MiB. A single message over 4 MiB is refused by the gRPC layer.

| Header field | Rule |
|--------------|------|
| `plugin_id` | 1 to 64 characters of `[a-z0-9._-]`, not starting with `.`. Identifies the plugin across versions |
| `runner_name` | The runner's name. Not empty. Keep it the same across versions |
| `description` | The runner's description |
| `artifact.version`, `artifact.variant` | Labels such as `1.2.0` and `cuda12`: 1 to 64 characters of `[A-Za-z0-9._+-]`, not `.` or `..` |
| `artifact.file_name` | The library's file name, with the host's extension; not starting with `.`, no `/` or NUL, at most 255 bytes |
| `artifact.size` | The file's size in bytes, at least 1 |
| `artifact.sha256` | The file's SHA-256, 64 lowercase hex digits |

The server writes the chunks to a temporary file in the install directory, then checks the size, the SHA-256 and the symbol table before anything is loaded. A client that sends nothing for 60 seconds is cut off with `RECEIVE_STALLED`.

The response has the installed plugin (`installed`), whether an existing runner was switched to the new file (`updated`), and the artifact that runner used before (`previous`).

Once the file is received, the server finishes the install even if the client disconnects, and it handles installs and uninstalls one at a time. A client deadline that expires does not mean the install failed: check with `FindInstalledList`, or send the same install again, which is safe.

### Uninstall

Removes the plugin's runner and its files. `removed_runner_id` is the removed runner, unset when only files were left.

A runner that workers or function sets use is kept, and the call fails with `IN_USE`, unless `force` is set. With `force`, those workers and function sets keep pointing to a runner that is gone, as after `RunnerService.Delete`. Workers that keep runner instances (`use_static`) drop them.

### FindInstalledList

Streams one entry per installed plugin:

| State | Meaning |
|-------|---------|
| `LOADED` | The runner is loaded from its installed file |
| `NOT_LOADED` | The runner exists but is not loaded, e.g. its file failed to load |
| `LOADED_FROM_OTHER_PATH` | A plugin of the runner's name is loaded from another file (`loaded_path`); see [Operations notes](#operations-notes) |
| `FILES_ONLY` | Only files remain, without a runner |

### Examples with grpcurl

```bash
AUTH_HEADER=(-H "jobworkerp-auth: ${AUTH_TOKEN}")  # when the server has AUTH_TOKEN
SERVICE=jobworkerp.service.PluginService

grpcurl -plaintext "${AUTH_HEADER[@]}" localhost:9000 "$SERVICE/GetCapabilities"
grpcurl -plaintext "${AUTH_HEADER[@]}" localhost:9000 "$SERVICE/FindInstalledList"
grpcurl -plaintext "${AUTH_HEADER[@]}" -d '{"plugin_id":"my-plugin"}' \
  localhost:9000 "$SERVICE/Uninstall"
```

`Install` streams several JSON messages through standard input (`-d @`), the chunks in base64. This example uses GNU coreutils and jq; the tools shipped with macOS lack some of its options. On macOS, install coreutils with Homebrew and put its GNU tools first in `PATH` (`export PATH="$(brew --prefix coreutils)/libexec/gnubin:$PATH"`), and set `LIB` to the `.dylib` file.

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

## Installing, updating and retrying

Each `plugin_id` has one runner.

- **The first install** of a `plugin_id` creates a runner named `runner_name`. It fails with `RUNNER_NAME_TAKEN` if that name is already used by another runner, by a plugin loaded from `PLUGINS_RUNNER_DIR`, or by a built-in runner.
- **Another version** of an installed `plugin_id` switches its runner to the new file. The runner keeps its ID, so the workers that use it keep working, and those that keep runner instances (`use_static`) switch to the new version. Sending another `runner_name` fails with `RUNNER_NAME_CHANGED`.
- **The same file again** changes nothing in the runner and succeeds; only the recorded labels (`version`, `variant`, the install time) are replaced. A changed `description` updates the runner's description.
- The same file content under another `file_name` fails with `INTERNAL`: keep the file name of a build.

The previous version's library stays in the server's memory until the server restarts; its files are removed. Jobs already running finish with it.

A version that changes the runner's settings or argument schema can break the existing workers' settings and the jobs already queued for them. Update the workers, or install such a version under a new `plugin_id`.

## Errors

Errors of `PluginService` carry a `google.rpc.ErrorInfo` with the domain `jobworkerp.plugin_install` and one of these reasons. grpcurl shows the `ErrorInfo` (its reason, domain and metadata) under `Details`.

| Code | Reason | Meaning |
|------|--------|---------|
| `INVALID_ARGUMENT` | `INVALID_HEADER` | A header field breaks the rules above |
| | `SIZE_MISMATCH` | The bytes received differ from `size` |
| | `SHA256_MISMATCH` | The file's SHA-256 differs from `sha256` |
| | `NOT_V2_PLUGIN` | Not a V2 plugin shared library for this host's format |
| | `ARCH_MISMATCH` | Built for another architecture |
| | `UNEXPECTED_MESSAGE` | The stream did not start with a header, or had another header or an empty message |
| `FAILED_PRECONDITION` | `DISABLED` | Installing is disabled |
| | `SCALABLE` | The server uses Scalable storage |
| | `RUNNER_NAME_TAKEN` | `runner_name` is used by another runner or loaded plugin |
| | `RUNNER_NAME_CHANGED` | The `plugin_id` is installed under another `runner_name` |
| | `AMBIGUOUS_RUNNER` | Several runners use files of the `plugin_id`; delete the extra ones |
| | `IN_USE` | Workers or function sets use the runner (Uninstall without `force`). The metadata has `workers` and `function_sets`, JSON arrays of up to 20 names, and `worker_count` and `function_set_count`, the totals |
| | `LOAD_FAILED` | The library failed to load; the message has the loader's error |
| `RESOURCE_EXHAUSTED` | `NO_SPACE` | Not enough free space in the install directory |
| | `TOO_LARGE` | The file is larger than `PLUGIN_INSTALL_MAX_BYTES` |
| `DEADLINE_EXCEEDED` | `RECEIVE_STALLED` | The client sent nothing for 60 seconds |
| `NOT_FOUND` | `PLUGIN_NOT_FOUND` | No runner or files of the `plugin_id` |

An error without that `ErrorInfo` did not come with a reason from `PluginService`:

- `INTERNAL`: a failure of the server (storage, database); the details are in the server log.
- Errors of the layers in front of it: `UNAUTHENTICATED` from the token check, the gRPC layer's error for a message over 4 MiB, a cancellation, or HTTP 415 for gRPC-Web and HTTP/1.1 requests.

## Operations notes

- **Load timeouts.** Loading a library is limited by `PLUGIN_LOAD_TIMEOUT_SECS` (default 10 seconds) and creating its plugin instance by `PLUGIN_INSTANTIATE_TIMEOUT_SECS` (default 5 seconds; see [Advanced Configuration](configuration-advanced.md)). Raise them for large plugins. A load that times out keeps running in the background until it finishes.
- **Loading blocks other plugins.** While a plugin loads (an install or an update), starting jobs of any plugin, and calls that look at the loaded plugins such as `FindInstalledList`, wait.
- **Cleanup.** The server removes the files no runner points to at startup and after each install, and logs each removal. Deleting an installed plugin's runner with `RunnerService.Delete` leaves its files, listed as `FILES_ONLY`, until then; use `Uninstall` instead.
- **Plugin names.** A plugin's name is the name it reports, not its file name. If, after an install, you add a file to `PLUGINS_RUNNER_DIR` whose plugin reports the installed runner's name, it is loaded first at the next start: the installed plugin is listed as `LOADED_FROM_OTHER_PATH`, and uninstalling it also unloads the other plugin until the next restart.

## Upgrading

No database migration is needed. After the upgrade, `PluginService` appears in the reflection of every server, enabled or not. Clients need the proto definitions of this version.
