#!/usr/bin/env bash
# Upgrade of a running Node installation with embedded (PGlite) storage to the
# Rust backend, on a disposable data directory. The frozen Node reference
# (conformance/node-reference) is the legacy backend, tracked the way the Node
# CLI tracked it (~/.octipus/backend.pid, its own session). The Rust binary
# then runs the steps of scripts/update.sh: stop, migrate (native PGlite
# import), seed, start. Checks that the Node backend is gone, that the account
# registered under Node logs in under Rust, and that the PGlite original is
# kept as <DATA_DIR>.pglite-backup-*. Removes everything it started on exit.
#
#   rust/scripts/upgrade-embedded-from-node.sh   exit 0 = upgrade works
#
# rust/scripts/upgrade-from-node.sh covers an external-database install.
#
# OCTIPUS_BIN (default rust/target/release/octipus) is the Rust binary;
# OCTIPUS_NODE_REFERENCE the Node checkout (conformance/scripts/node-reference.sh).
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
ref=${OCTIPUS_NODE_REFERENCE:-$repo/conformance/node-reference}
bin=${OCTIPUS_BIN:-$repo/rust/target/release/octipus}
log() { echo "[upgrade-embedded] $*"; }
fail() { echo "[upgrade-embedded] FAIL: $*" >&2; exit 1; }
[ -x "$ref/node_modules/.bin/tsx" ] || fail "no Node reference at $ref (run conformance/scripts/node-reference.sh)"
[ -x "$bin" ] || fail "no Rust binary at $bin"

work=$(mktemp -d "${TMPDIR:-/tmp}/octipus-upgrade.XXXXXX")
node_pid=
cleanup() {
  set +e
  (cd "$repo" && "$bin" stop >/dev/null 2>&1)
  [ -z "$node_pid" ] || kill -9 -- "-$node_pid" 2>/dev/null
  rm -rf "$work"
}
trap cleanup EXIT

free_port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
secret() { printf '%s' "upgrade-$1" | sha256sum | cut -c1-64; }
# A caller that runs inside Octipus (an agent) would make stop hand off.
unset OCTIPUS_INSIDE_PID
export HOME="$work/home" DATA_DIR="$work/data" STORAGE_MODE=embedded
export API_HOST=127.0.0.1 API_PORT=$(free_port) EMBEDDED_DB_PORT=$(free_port)
export MASTER_KEY=$(secret master) JWT_SECRET=$(secret jwt) SESSION_SECRET=$(secret session)
export WORKSPACE_PATH="$work/workspace" DOCUMENTS_PATH="$work/documents" ENV_FILE="$work/empty.env"
export TZ=UTC LOG_LEVEL=warn NODE_ENV=production
mkdir -p "$HOME/.octipus"
: > "$ENV_FILE"
api="http://127.0.0.1:$API_PORT"
wait_healthy() {
  for _ in $(seq 1 240); do
    curl -sf "$api/api/health" >/dev/null 2>&1 && return 0
    sleep 0.5
  done
  return 1
}
user='{"username":"upgrade_user","password":"UpgradeFixture123!"}'

log "starting the Node backend (PGlite in $DATA_DIR)"
(cd "$ref" && exec setsid "$ref/node_modules/.bin/tsx" --import "$ref/scripts/md-loader.mjs" "$ref/src/index.ts") \
  > "$work/node.log" 2>&1 &
node_pid=$!
echo "$node_pid" > "$HOME/.octipus/backend.pid"
wait_healthy || { tail -30 "$work/node.log" >&2; fail "Node backend not healthy"; }
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' -d "$user" "$api/api/auth/register")
[[ "$code" == 2* ]] || fail "register under Node: HTTP $code"
log "ok: Node backend up, account registered"

cd "$repo"
# The import must refuse while Node still holds the PGlite directory.
if out=$("$bin" migrate 2>&1); then fail "migrate ran under a live Node backend"; fi
[[ "$out" == *"stop the old Octipus process first"* ]] || fail "migrate under live Node: $out"
compgen -G "$DATA_DIR.pglite-backup-*" >/dev/null && fail "import touched the data under a live Node backend"
log "ok: import refused while Node runs"
log "octipus stop"
"$bin" stop
kill -0 "$node_pid" 2>/dev/null && fail "Node backend still running after octipus stop"
# The differential control can run the same reference entry point concurrently.
pgrep -g "$node_pid" -f "$ref/src/index.ts" >/dev/null \
  && fail "a Node backend process survived octipus stop"
log "ok: Node backend and its children stopped"

log "octipus migrate (PGlite import)"
"$bin" migrate
compgen -G "$DATA_DIR.pglite-backup-*" >/dev/null || fail "no PGlite backup next to $DATA_DIR"
"$bin" seed
log "octipus start"
"$bin" start
wait_healthy || fail "Rust backend not healthy"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' -d "$user" "$api/api/auth/login")
[ "$code" = 200 ] || fail "login under Rust with the Node account: HTTP $code"
log "ok: the Node account logs in under Rust"
"$bin" stop
log "PASS"
