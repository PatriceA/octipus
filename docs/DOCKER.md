# Docker Deployment

## Overview

Octipus runs as a multi-container Docker application with two services:

| Service | Image | Purpose |
|---------|-------|---------|
| `octipus-app` | Custom (Node + Vite) | API backend + web frontend |
| `octipus-db` | pgvector/pgvector:pg18 | PostgreSQL with vector extensions |

## Quick Start

From a fresh checkout, with Docker Compose v2 and OpenSSL installed:

```bash
bash scripts/install-docker.sh
```

The installer generates `.env.compose`, builds and starts the stack, waits for health, and runs the setup wizard inside the container. No host Node or `octi` installation is needed. Open **http://localhost:3017** and log in with your setup account.

The checked-in `docker-compose.yml` also declares `.env.docker` as the
container `env_file`. Keep that template present (or copy your deployment
values into a private `.env.docker`) before starting Compose; `.env.compose`
supplies Compose interpolation and the generated secrets used by the installer.
Do not commit either file with real secrets.

Keep `.env.compose` with database backups; it contains the vault encryption key and database password. For subsequent commands use `docker compose --env-file .env.compose logs`, `stop`, or `up -d`. Existing deployments must retain their original secrets/environment file rather than generate replacements. See [INSTALLATION.md](INSTALLATION.md) for native and headless paths.

For manual Docker setup, supply MASTER_KEY, JWT_SECRET, SESSION_SECRET and POSTGRES_PASSWORD in a private Compose environment file, then use that same `--env-file` for every command. After startup run:

```bash
docker compose --env-file .env.compose exec octipus npm run setup -- --remote http://127.0.0.1:3005
```

**Ports** (configurable via env):

| Port | Default | Service | Env Var |
|------|---------|---------|---------|
| Host API | 3015 | Backend (internal 3005) | `OCTIPUS_API_PORT` |
| Host Web UI | 3017 | Web UI (internal 3007) | `OCTIPUS_WEB_PORT` |
| Host PostgreSQL | 5442 | Database | `POSTGRES_PORT` |

## Volumes

| Volume | Container Path | Purpose |
|--------|---------------|---------|
| `octipus-workspace` | `/data/workspace` | Agent workspace (files created by agents) |
| `octipus-documents` | `/data/documents` | Uploaded documents |
| `octipus-extensions` | `/data/extensions` | Plugins and extensions |
| `octipus-pgdata` | `/var/lib/postgresql` | Database persistence (PostgreSQL 18 keeps its data in `18/docker` below it) |
| `octipus-models` | `/data/models` | Optional local embedding engine and model ([RAG.md → Local embeddings](RAG.md#local-embeddings)). Empty unless chosen; `--build-arg OCTIPUS_BAKE_EMBEDDING=1` puts them in the image (offline installs). `scripts/install-docker.sh` asks. Docker copies baked files into the volume only when the volume is created: on an existing `octipus-models` volume, install from the Topics page or `octi capabilities install local-embedding` instead. |

## Installed CLI Tools

The container includes these tools for agent shell access:

| Category | Tools |
|----------|-------|
| **Core** | bash, curl, wget, git, ca-certificates |
| **Text/Data** | jq, sed, awk, grep, ripgrep, less |
| **Files** | tree, file, zip, unzip, tar, gzip, rsync |
| **Build** | make, node, npm |
| **Scripting** | python3 (minimal) |
| **Remote** | openssh-client (ssh, scp, sftp) |
| **System** | procps (ps, top), coreutils, findutils, diffutils |

## Capabilities & Limitations

Docker containers are isolated from the host system. This affects what Octipus can and cannot access.

### What works

| Capability | Details |
|-----------|---------|
| **Filesystem** | Full access within mounted volumes (`/data/workspace`, `/data/documents`, `/data/extensions`). Agents can read, write, and manage files within these boundaries. |
| **Shell** | Agents can execute commands using any tool installed in the container image (see list above). Commands run inside the container, not on the host. |
| **Git** | Fully functional. Git is installed in the container. Works on any repository within the workspace volume. Clone, commit, push, pull all work (SSH keys need to be mounted or configured). |
| **Browser Extension** | Works. The browser extension runs in the **user's real browser** on the host and connects to the container's WebSocket endpoint (`ws://localhost:{API_PORT}/ws/browser-bridge`). No special Docker configuration needed. |
| **Playwright** | Headless browser runs inside the container. Useful for web scraping and automation that doesn't need user sessions. Requires chromium installation (`npx playwright install chromium --with-deps`). |
| **Database** | Full PostgreSQL with pgvector. Accessible from the container and optionally from the host via the exposed port. |
| **Cache / queue / pub-sub** | Served by the same PostgreSQL instance — key expiry, a queue table, and `LISTEN`/`NOTIFY`. There is no second data service. |
| **MCP Servers** | MCP servers using SSE transport work (network-accessible). Stdio-based MCP servers must be installed inside the container. |
| **Network** | Full outbound network access. Can reach external APIs, webhooks, etc. |

### What does NOT work

| Capability | Reason | Workaround |
|-----------|--------|------------|
| **Host CLI tools** | Container isolation — Octipus cannot see or execute binaries installed on the host OS. | Install tools in the Dockerfile, or use Docker socket to run sibling containers. |
| **Host filesystem** | Only mounted volumes are accessible. The host's home directory, system files, etc. are not visible. | Add additional bind mounts in `docker-compose.yml` for specific host directories you need. |
| **Host processes** | Cannot inspect or manage processes running on the host. | Use the Docker socket to manage other containers. |
| **GUI applications** | No display server in the container. | Use the browser extension (runs on host) for browser-based tasks. |
| **USB/hardware** | No access to host hardware devices. | Not applicable for most Octipus tasks. |

## Docker Socket (Sibling Containers)

The Docker socket mount is disabled by default. Enabling it allows Octipus to spawn **sibling containers** on the host's Docker engine and grants access beyond the main application container.

```yaml
# Optional volume under services.octipus (Linux/macOS)
volumes:
  - /var/run/docker.sock:/var/run/docker.sock
```

### Use cases

- Running language-specific tools (e.g., a Ruby container for Ruby tasks)
- Building and testing Docker images
- Managing other containers in the compose stack

### Security note

Docker socket access is powerful — a container with socket access can manage all containers on the host, including creating privileged containers. The Octipus shell tool requires permission for `docker` commands (elevated command list). Only enable this in trusted environments.

Keep the socket mount commented out unless you explicitly need it. Container filesystem/process restrictions described above do not constitute host isolation once the Docker socket is available.

## Adding Host Directory Access

To give Octipus access to specific host directories, add bind mounts:

```yaml
# docker-compose.yml
services:
  octipus:
    volumes:
      # ... existing volumes ...
      - /path/on/host:/data/workspace/host-files:ro  # read-only
      - ~/projects:/data/workspace/projects           # read-write
```

Mount into subdirectories of `/data/workspace` so agents can access them via the filesystem tool.

## Upgrading PostgreSQL 16 to 18

The database image is `pgvector/pgvector:pg18`. Earlier versions of this compose file ran `pgvector/pgvector:pg16` and mounted `octipus-pgdata` at `/var/lib/postgresql/data`. PostgreSQL does not upgrade a data directory in place, and the PostgreSQL 18 image keeps its data in `/var/lib/postgresql/18/docker`, so it does not read a PostgreSQL 16 volume. Move the data over with a dump and restore before you start the new stack:

```bash
# 1. With the old (pg16) stack still running, dump everything
docker compose --env-file .env.compose exec -T octipus-db pg_dumpall -U octipus > octipus-pg16.sql

# 2. Stop the stack and keep the old volume until the restore is checked
docker compose --env-file .env.compose down
docker volume ls   # note the <project>_octipus-pgdata name, then rename or back it up

# 3. Remove the old volume, update the checkout, start only the database
docker volume rm <project>_octipus-pgdata
docker compose --env-file .env.compose up -d octipus-db

# 4. Restore, then start the rest
docker compose --env-file .env.compose exec -T octipus-db psql -U octipus -d octipus < octipus-pg16.sql
docker compose --env-file .env.compose up -d
```

`pg_upgrade` (for example the `tianon/postgres-upgrade` images) is the alternative for large databases. There is no automatic upgrade on start.

## Rebuilding

```bash
# Rebuild and restart (preserves data volumes)
docker compose --env-file .env.compose down && docker compose --env-file .env.compose up --build -d

# Full reset (deletes all data)
docker compose --env-file .env.compose down -v && docker compose --env-file .env.compose up --build -d
```

## Troubleshooting

### Container won't start
```bash
docker compose --env-file .env.compose logs octipus    # Check for startup errors
docker compose --env-file .env.compose ps                # Check container status
```

### Browser extension can't connect
- Ensure the API port is exposed and accessible from the host
- The WebSocket URL should be `ws://localhost:{OCTIPUS_API_PORT}/ws/browser-bridge`
- Use a user session token or personal access token in the browser extension; `MASTER_KEY` is not an API credential

### SSH from container
To use SSH from within the container, mount your SSH keys:
```yaml
volumes:
  - ~/.ssh:/root/.ssh:ro
```

### Git push/pull requires authentication
For HTTPS: configure a credential helper or use a personal access token.
For SSH: mount SSH keys as above and use SSH remote URLs.
