# Docker Deployment

## Overview

Octipus runs as a multi-container Docker application with two services:

| Service | Image | Purpose |
|---------|-------|---------|
| `octipus-app` | [Rust runtime image](../rust/Dockerfile) | API backend + web frontend |
| `octipus-db` | pgvector/pgvector:pg18-trixie | PostgreSQL with vector extensions |

## Quick Start

Install Docker Compose v2 and OpenSSL, then run the installer from a checkout.

```bash
bash scripts/install-docker.sh
```

The installer asks for your administrator account and model provider, generates `.env.compose` if needed, builds and starts the stack, and runs native `octipus setup` inside the healthy container. Password and API key prompts hide your input. Docker builds the web bundle with Node.js. The running image and host do not need Node.js or npm. Open **http://localhost:3017** and sign in with your setup account.

For unattended setup, supply `OCTIPUS_SETUP_ADMIN_USER`, `OCTIPUS_SETUP_ADMIN_PASS`, and the provider settings through your shell or a secret manager. The default provider is OpenAI and requires `OCTIPUS_SETUP_API_KEY`. Set `OCTIPUS_SETUP_PROVIDER` to choose another provider. For Ollama or LiteLLM, set `OCTIPUS_SETUP_BASE_URL` to an address reachable from the container. Set `OCTIPUS_SETUP_MODEL` to override the provider's default model. The installer forwards these setup variables only to the setup command.

The checked-in `docker-compose.yml` also declares `.env.docker` as the
container `env_file`. Keep that template present (or copy your deployment
values into a private `.env.docker`) before starting Compose; `.env.compose`
supplies Compose interpolation and the generated secrets used by the installer.
Do not commit either file with real secrets.

Keep `.env.compose` with database backups; it contains the vault encryption key and database password. For subsequent commands use `docker compose --env-file .env.compose logs`, `stop`, or `up -d`. Existing deployments must retain their original secrets/environment file rather than generate replacements. See [INSTALLATION.md](INSTALLATION.md) for native and headless paths.

For manual Docker setup, supply `MASTER_KEY`, `JWT_SECRET`, `SESSION_SECRET` and `POSTGRES_PASSWORD` in a private Compose environment file. Use that same `--env-file` for every command. After startup, run the following for the default OpenAI provider. The subshell keeps the prompted credentials out of the parent shell's environment.

```bash
(
  read -r -p 'Admin username: ' OCTIPUS_SETUP_ADMIN_USER
  read -r -s -p 'Admin password: ' OCTIPUS_SETUP_ADMIN_PASS; printf '\n'
  read -r -s -p 'OpenAI API key: ' OCTIPUS_SETUP_API_KEY; printf '\n'
  export OCTIPUS_SETUP_ADMIN_USER OCTIPUS_SETUP_ADMIN_PASS OCTIPUS_SETUP_API_KEY
  docker compose --env-file .env.compose exec -T \
    -e OCTIPUS_SETUP_ADMIN_USER -e OCTIPUS_SETUP_ADMIN_PASS -e OCTIPUS_SETUP_API_KEY \
    octipus octipus setup --remote http://127.0.0.1:3005
)
```

**Ports** (configurable via env):

| Port | Default | Service | Env Var |
|------|---------|---------|---------|
| Host API alias | 3015 | API and web UI (internal 3005) | `OCTIPUS_API_PORT` |
| Host Web UI | 3017 | Web UI and API (internal 3005) | `OCTIPUS_WEB_PORT` |
| Host PostgreSQL | 5442 | Database | `POSTGRES_PORT` |

Compose publishes these ports on `127.0.0.1` only, so the install is reachable
from this machine and not from the network. To reach it from other machines,
set `OCTIPUS_BIND=0.0.0.0` (or a LAN address) in the shell or a `.env` next to
`docker-compose.yml`, preferably behind a reverse proxy with TLS, and create the
first account before you do. PostgreSQL always stays on `127.0.0.1`.

The installer creates the first account inside the container. If you skip it
and register in the browser instead, the form asks for a setup code: the
browser reaches the container through Docker's network, which the server
counts as another machine. Find the code with
`docker compose logs octipus | grep -i setup_code`; see
[INSTALLATION.md](INSTALLATION.md#the-first-account).

## Volumes

| Volume | Container Path | Purpose |
|--------|---------------|---------|
| `octipus-workspace` | `/data/workspace` | Agent workspace (files created by agents) |
| `octipus-documents` | `/data/documents` | Uploaded documents |
| `octipus-extensions` | `/data/extensions` | Plugins and extensions |
| `octipus-pgdata18` | `/var/lib/postgresql` | Database persistence (PostgreSQL 18 keeps its data in `18/docker` below it) |
| `octipus-models` | `/data/models` | Local embedding and speech model data. |
| `octipus-voices` | `/data/voices` | Voice profile reference clips. |

## Installed CLI Tools

The container includes these tools for agent shell access:

| Category | Tools |
|----------|-------|
| **Core** | bash, curl, wget, git, ca-certificates |
| **Text/Data** | jq, sed, awk, grep, ripgrep, less |
| **Files** | tree, file, zip, unzip, tar, gzip, rsync |
| **Build** | make |
| **Database** | PostgreSQL 18 client tools |
| **Media and sandbox** | ffmpeg, bubblewrap |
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
| **Headless browser** | Browser tools require a Chromium binary available to the backend. The base runtime image does not include Chromium. |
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

## Sharing an SSH agent

The default Compose configuration leaves the host SSH agent private.
For a trusted deployment, the optional overlay mounts a single Unix socket
and sets `SSH_AUTH_SOCK` in the backend. A process with access to that socket
can request signatures even with a read-only mount. Share only an agent you
intend the backend to use.

Set `OCTIPUS_SSH_AGENT_SOCKET` to an absolute socket path accessible to the
Docker daemon and the container user (UID 1000). For example, from a Linux
or WSL2 shell with a working agent accessible to Docker, run the following.

```bash
export OCTIPUS_SSH_AGENT_SOCKET="$SSH_AUTH_SOCK"
docker compose --env-file .env.compose -f docker-compose.yml -f rust/docker/ssh-agent.yml up -d
docker compose --env-file .env.compose -f docker-compose.yml -f rust/docker/ssh-agent.yml exec octipus ssh-add -l
```

The check above verifies access from inside the container. Personal shell
tools also require [SSH agent forwarding](CLI-AGENTS.md) to be enabled
with `security.shellSshAgent` or `SHELL_SSH_AGENT=true`.

Include the overlay when recreating the container. A Windows named pipe
cannot be mounted as a Unix socket. If your Docker Desktop installation
cannot mount a [WSL2 agent bridge](WINDOWS-SANDBOX.md#ssh-agents), run
Octipus directly in WSL2. For Docker Desktop on macOS, use the
[Docker Desktop agent socket](https://docs.docker.com/desktop/features/networking/networking-how-tos/#ssh-agent-forwarding)
at `/run/host-services/ssh-auth.sock` if accessible to the container user.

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

## Moving the database to the Debian 13 image

Earlier versions of this compose file used the tag `pgvector/pgvector:pg18`, built on Debian 12. The tag is now `pgvector/pgvector:pg18-trixie`, built on Debian 13, because the Debian 12 image carried many unfixed security advisories. Both run PostgreSQL 18 on the same volume, so the new image starts on the existing data without a dump and restore.

Debian 13 ships a newer glibc (2.41 instead of 2.36), which can change how text sorts. PostgreSQL notices this and logs "database \"octipus\" has a collation version mismatch". Indexes on text columns that were built under the old sort order must then be rebuilt. Take a backup first (`octipus backup`, or `pg_dump`), start the new image, then run:

```bash
docker compose exec octipus-db psql -U octipus -d octipus -c 'REINDEX DATABASE CONCURRENTLY octipus;' -c 'ALTER DATABASE octipus REFRESH COLLATION VERSION;'
```

Run `ALTER DATABASE … REFRESH COLLATION VERSION` the same way for `postgres` and `template1` if the log names them too.

## Upgrading PostgreSQL 16 to 18

The database image is `pgvector/pgvector:pg18-trixie` with its data in the volume `octipus-pgdata18`. Earlier versions of this compose file ran PostgreSQL 16 with the volume `octipus-pgdata` mounted at `/var/lib/postgresql/data`. PostgreSQL does not upgrade a data directory in place, so the data moves over with a dump and restore. The new stack never mounts the old volume: it stays untouched until you remove it yourself, and is your rollback.

Run the steps in order from the compose directory and stop at the first error (the commands are written for `bash` with `set -euo pipefail`):

```bash
set -euo pipefail
dc() { docker compose --env-file .env.compose "$@"; }
COUNTS="select table_schema||'.'||table_name, (xpath('/row/c/text()', query_to_xml(format('select count(*) as c from %I.%I', table_schema, table_name), false, true, '')))[1]::text from information_schema.tables where table_type='BASE TABLE' and table_schema not in ('pg_catalog','information_schema') order by 1"

# 1. Old checkout (pg16): stop every writer, keep only the database running
dc stop octipus
dc ps --status running --services          # must list octipus-db only

# 2. Dump the octipus database (custom format) and record row counts
dc exec -T octipus-db pg_dump -U octipus -d octipus -Fc > octipus-pg16.dump
dc exec -T octipus-db pg_restore --list < octipus-pg16.dump > /dev/null   # dump is readable
dc exec -T octipus-db psql -U octipus -d octipus -AtX -c "$COUNTS" > counts-pg16.txt

# 3. Stop the old stack. No -v: the pg16 volume <project>_octipus-pgdata is kept
dc down

# 4. Update the checkout, then start only the new database (empty octipus-pgdata18)
git pull
dc up -d --wait octipus-db

# 5. Restore in one transaction; any error rolls it back and stops here
dc exec -T octipus-db pg_restore -U octipus -d octipus --exit-on-error --single-transaction --no-owner < octipus-pg16.dump

# 6. Validate before the app starts: row counts must match exactly
dc exec -T octipus-db psql -U octipus -d octipus -AtX -c "$COUNTS" > counts-pg18.txt
diff counts-pg16.txt counts-pg18.txt

# 7. Start the rest
dc up -d
```

If any step fails, do not start the app on the new database. Roll back with `dc down`, check out the previous version and `dc up -d`: it mounts the untouched pg16 volume. To retry, remove only the new volume (`docker volume rm <project>_octipus-pgdata18`) and start again at step 4.

Once Octipus runs correctly on PostgreSQL 18, retire the old volume and keep `octipus-pg16.dump` as a backup:

```bash
docker volume rm <project>_octipus-pgdata   # see `docker volume ls` for <project>
```

Step 2 dumps only the `octipus` database. If you created other databases in the same server, dump and restore each the same way (`createdb` it first). `pg_upgrade` (for example the `tianon/postgres-upgrade` images) is the alternative for large databases. There is no automatic upgrade on start.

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

**Last updated 2026-12-21.** Checked Compose, the Dockerfile and setup code. No containers were started.
