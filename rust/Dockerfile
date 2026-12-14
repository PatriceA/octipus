# Octipus with the Rust backend (plan §5 Phase 5). Node is used only to build
# the web bundle; the runtime image has no node, npm or node_modules
# (rust/scripts/install-fresh.sh checks that).
#
# Build from the repository root:
#   docker build -f rust/Dockerfile -t octipus-rust:local .
# With BuildKit, rust/Dockerfile.dockerignore keeps rust/target and the
# node_modules trees out of the context. The classic builder only reads the
# root .dockerignore, so rust/scripts/install-lib.sh streams the tracked files
# as the context instead.

# ---- Web bundle (Node, build only) ----
FROM node:24.22.1-bookworm AS web
WORKDIR /app
# web/ imports shared modules from src/ (gateway protocol, companion frames),
# which resolve their packages from the root node_modules.
COPY package.json package-lock.json ./
# ponytail: no install scripts — they patch backend packages the web bundle
# never loads. Run them if a web import ever needs a patched package.
RUN npm ci --include=dev --ignore-scripts
COPY tsconfig.json ./
COPY src/ src/
COPY web/ web/
# NEXT_PUBLIC_API_PORT is baked into the client JS (WebSocket port).
ARG NEXT_PUBLIC_API_PORT=3005
ENV NEXT_PUBLIC_API_PORT=${NEXT_PUBLIC_API_PORT}
RUN cd web && npm ci --include=dev && npm run build

# ---- Backend (Rust) ----
FROM rust:1.96-bookworm AS build
WORKDIR /src
# The crates include files from contract/ and src/core/agent/ at compile time.
COPY contract/ contract/
COPY src/ src/
# The workspace only: edits to rust/scripts or rust/docker keep this layer.
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY rust/crates/ rust/crates/
COPY rust/bin/ rust/bin/
COPY rust/plugins/ rust/plugins/
# build.rs downloads and pins the Postgres + pgvector bundle of
# STORAGE_MODE=embedded (decision D1); curl and xz come with this image.
RUN cd rust && cargo build --release --locked --bin octipus \
    && cp target/release/octipus /usr/local/bin/octipus

# ---- Runtime ----
FROM debian:bookworm-slim
WORKDIR /app

# The agent tools' system programs, as in the Node image (Dockerfile), plus
# postgresql-client-18 for `octipus backup` (pg_dump must match the pg18
# server, decision D12; bookworm itself only ships 15).
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /usr/share/keyrings/pgdg.asc \
    && echo "deb [signed-by=/usr/share/keyrings/pgdg.asc] http://apt.postgresql.org/pub/repos/apt bookworm-pgdg main" \
       > /etc/apt/sources.list.d/pgdg.list \
    && apt-get update && apt-get install -y --no-install-recommends \
    bubblewrap \
    ffmpeg \
    git \
    jq \
    make \
    wget \
    tree \
    less \
    file \
    procps \
    rsync \
    ripgrep \
    fd-find \
    zip \
    unzip \
    openssh-client \
    python3 \
    libgomp1 \
    postgresql-client-18 \
    && rm -rf /var/lib/apt/lists/*

# uv runs the local speech engines (docs/VOICE.md) in their own Python.
COPY --from=ghcr.io/astral-sh/uv:0.11 /uv /uvx /usr/local/bin/

COPY --from=build /usr/local/bin/octipus /usr/local/bin/octipus
COPY --from=web /app/web/dist ./web/dist
# `octipus migrate` reads the SQL files and the Drizzle journal from here.
COPY src/db/migrations/ src/db/migrations/
COPY personas/ personas/
COPY docs/ docs/
COPY rust/docker/entrypoint.sh /app/entrypoint.sh

ENV UV_CACHE_DIR=/data/models/uv/cache \
    UV_PYTHON_INSTALL_DIR=/data/models/uv/python \
    HF_HOME=/data/models/huggingface \
    KOKORO_MODEL_DIR=/data/models/kokoro \
    OCTIPUS_VOICES_DIR=/data/voices \
    OCTIPUS_MODELS_DIR=/data/models

# OCTIPUS_UPSTREAM_URL: until the cutover removes the proxy (plan Phase 6),
# `octipus serve` forwards every route group that is not native yet to a Node
# backend here. Nothing listens on the default, so those routes answer 502;
# point it at a Node backend to keep them.
ENV NODE_ENV=production \
    API_HOST=0.0.0.0 \
    API_PORT=3005 \
    STORAGE_MODE=external \
    WEB_DIST_DIR=/app/web/dist \
    WORKSPACE_PATH=/data/workspace \
    DOCUMENTS_PATH=/data/documents \
    LOG_FORMAT=json \
    OCTIPUS_UPSTREAM_URL=http://127.0.0.1:9

# Same uid as the Node image's `node` user, so volumes written by a Node
# install stay writable after the upgrade.
RUN useradd --uid 1000 --create-home octipus \
    && mkdir -p /data/workspace /data/documents /data/extensions /data/models /data/voices \
       /home/octipus/.octipus \
    && ln -s /data/extensions /home/octipus/.octipus/extensions \
    && chmod +x /app/entrypoint.sh \
    && chown -R octipus:octipus /app /data /home/octipus/.octipus
USER octipus

HEALTHCHECK --interval=10s --timeout=5s --start-period=30s --retries=6 \
    CMD curl -fsS http://localhost:3005/health || exit 1

# The web app is served on the API port.
EXPOSE 3005
ENTRYPOINT ["/app/entrypoint.sh"]
