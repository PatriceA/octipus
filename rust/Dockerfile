# Octipus with the Rust backend. Node is used only to build the web bundle; the runtime image has no node, npm or node_modules
# (rust/scripts/install-fresh.sh checks that).
#
# Build from the repository root:
#   docker build -f rust/Dockerfile -t octipus-rust:local .
# With BuildKit, rust/Dockerfile.dockerignore keeps rust/target and the
# node_modules trees out of the context. The classic builder only reads the
# root .dockerignore, so rust/scripts/install-lib.sh streams the tracked files
# as the context instead.

# ---- Web bundle (Node, build only) ----
FROM node:24.24.0-trixie AS web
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
# The base provides rustup and build tools. The workspace toolchain file
# selects the exact compiler, even before a matching Docker tag is published.
FROM rust:trixie AS build
WORKDIR /src
# Cache the pinned compiler independently of changes to the backend source.
COPY rust/rust-toolchain.toml rust/
RUN cd rust && rustc --version
# The crates include files from contract/ at compile time.
COPY contract/ contract/
# The version.
COPY package.json ./
# The workspace only: edits to rust/scripts or rust/docker keep this layer.
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY rust/crates/ rust/crates/
COPY rust/bin/ rust/bin/
COPY rust/plugins/ rust/plugins/
# build.rs downloads and pins the Postgres + pgvector bundle of
# STORAGE_MODE=embedded (decision D1); curl and xz come with this image.
# CI sets `smoke` (rust/Cargo.toml): same code, no optimiser. The nightly run
# checks the image as shipped.
ARG CARGO_PROFILE=release
RUN cd rust && cargo build --profile "$CARGO_PROFILE" --locked --bin octipus --bin octipus-mcp \
    && cp "target/$CARGO_PROFILE/octipus" "target/$CARGO_PROFILE/octipus-mcp" /usr/local/bin/

# ---- Hosted relay (docs/RELAY.md), only with --target relay ----
#   docker build -f rust/Dockerfile --target relay -t octipus-relay:local .
# The default target stays the server image below; BuildKit skips these
# stages for it.
FROM rust:trixie AS relay-build
WORKDIR /src
COPY rust/rust-toolchain.toml rust/
RUN cd rust && rustc --version
COPY rust/Cargo.toml rust/Cargo.lock rust/
COPY rust/crates/ rust/crates/
COPY rust/bin/ rust/bin/
COPY rust/plugins/ rust/plugins/
RUN cd rust && cargo build --release --locked -p octipus-relay \
    && cp target/release/octipus-relay /usr/local/bin/

# CA certificates included (later phases call vendor APIs); runs as uid 65532.
FROM gcr.io/distroless/cc-debian13:nonroot AS relay
COPY --from=relay-build /usr/local/bin/octipus-relay /usr/local/bin/octipus-relay
ENV RELAY_LISTEN=0.0.0.0:8100
EXPOSE 8100
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/octipus-relay", "health"]
ENTRYPOINT ["/usr/local/bin/octipus-relay"]

# ---- Runtime ----
FROM debian:trixie-slim
WORKDIR /app

# The agent tools' system programs, as in the Node image (Dockerfile), plus
# postgresql-client-18 for `octipus backup` (pg_dump must match the pg18
# server, decision D12; trixie itself only ships 17).
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && curl -fsSL https://www.postgresql.org/media/keys/ACCC4CF8.asc -o /usr/share/keyrings/pgdg.asc \
    && echo "deb [signed-by=/usr/share/keyrings/pgdg.asc] http://apt.postgresql.org/pub/repos/apt trixie-pgdg main" \
       > /etc/apt/sources.list.d/pgdg.list \
    && apt-get update \
    # The slim base lags behind Debian's security updates (the image scan
    # flagged glibc, zstd and passwd fixes it did not have yet).
    && apt-get upgrade -y \
    && apt-get install -y --no-install-recommends \
    bubblewrap \
    chromium \
    chromium-sandbox \
    fonts-liberation \
    ffmpeg \
    git \
    jq \
    make \
    util-linux \
    poppler-utils \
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
COPY --from=build /usr/local/bin/octipus-mcp /usr/local/bin/octipus-mcp
COPY --from=web /app/web/dist ./web/dist
# `octipus migrate` reads the SQL files and the Drizzle journal from here.
COPY rust/crates/octipus-db/migrations/ rust/crates/octipus-db/migrations/
COPY personas/ personas/
COPY docs/ docs/
COPY rust/docker/entrypoint.sh /app/entrypoint.sh

ENV UV_CACHE_DIR=/data/models/uv/cache \
    UV_PYTHON_INSTALL_DIR=/data/models/uv/python \
    HF_HOME=/data/models/huggingface \
    KOKORO_MODEL_DIR=/data/models/kokoro \
    OCTIPUS_VOICES_DIR=/data/voices \
    OCTIPUS_MODELS_DIR=/data/models

ENV NODE_ENV=production \
    API_HOST=0.0.0.0 \
    API_PORT=3005 \
    STORAGE_MODE=external \
    WEB_DIST_DIR=/app/web/dist \
    WORKSPACE_PATH=/data/workspace \
    DOCUMENTS_PATH=/data/documents \
    LOG_FORMAT=json \
    MALLOC_ARENA_MAX=2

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
