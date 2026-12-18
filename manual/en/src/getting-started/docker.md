# Docker

## Launch Example Using Docker Image

```shell
# Launch with docker-compose
$ docker-compose up

# Launch with scalable configuration (for production)
$ docker-compose -f docker-compose-scalable.yml up --scale jobworkerp-worker=3

# Add Agent Server in its own container (see agent-server/README.md for the tokens)
$ docker-compose -f docker-compose-scalable.yml --profile agent up
```

## Building Docker Image Locally

There are two Dockerfiles available for the all-in-one image:

| Dockerfile | Purpose | Description |
|------------|---------|-------------|
| `Dockerfile` | CI / Demo distribution | Requires a pre-built `./target/release/all-in-one` binary. For publishing images via GitHub Actions or environments with pre-built binaries. |
| `Dockerfile.full` | Local development / testing | Full multi-stage build. Builds both Rust binary and admin-ui inside Docker. No pre-built binary required. |

```shell
# Option 1: Using pre-built binary (Dockerfile)
# First build the Rust binary locally
$ cargo build --release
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

### Docker socket permissions for worker deployments

`worker-main/Dockerfile` runs the worker as the non-root `jobworkerp` user. The
scalable Compose configuration adds the host Docker socket's numeric GID as a
supplementary group for the worker. Run the following before starting it:

```shell
export DOCKER_SOCKET_GID="$(stat -c '%g' /var/run/docker.sock)"
docker-compose -f docker-compose-scalable.yml up --scale jobworkerp-worker=3
```

Set `DOCKER_SOCKET_GID` in the shell that starts Compose, not in
`compose-scalable.env`. Do not make the socket world-writable.

Set `AUTH_TOKEN` for deployments that expose gRPC. When `AUTH_TOKEN` is set, every business gRPC service (read-only RPCs included) requires the metadata header `jobworkerp-auth: <AUTH_TOKEN>`; only the gRPC health check and server reflection are exempt. **Do not set `AUTH_TOKEN` when using the Admin UI**: the bundled Admin UI client does not yet send this header, so every call from it would fail with `Unauthenticated`. Leave `AUTH_TOKEN` unset until Admin UI support for the auth header is added. Without `AUTH_TOKEN`, do not enable [installing plugins over gRPC](../plugin-install.md) (`PLUGIN_INSTALL_ENABLED`): anyone who can reach the gRPC port could run code on the host.

## Accessing After Launch

Once the container is running, open [http://localhost:8080](http://localhost:8080) in your browser to access the Admin UI. The Admin UI provides a GUI for creating and managing Workers, submitting and monitoring jobs, and other operations.

### Port Configuration

| Port | Service | Access URL |
|------|---------|------------|
| 8080 | Admin UI (nginx) | `http://localhost:8080` |
| 9000 | gRPC / gRPC-Web | `localhost:9000` |
| 8000 | MCP Server | `http://localhost:8000/mcp` |
| 8001 | AG-UI Server | `http://localhost:8001/ag-ui/run` |

Proxy access via nginx is also available: `http://localhost:8080/mcp`, `http://localhost:8080/ag-ui/`

> **Note**: `Dockerfile.full` takes longer to build but is convenient for local development and testing as it doesn't require a local Rust toolchain.
