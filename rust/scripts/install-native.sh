#!/usr/bin/env bash
# Native (non-Docker) install check: run scripts/install.sh from this
# checkout's committed HEAD into a temporary prefix and HOME, with the
# embedded Postgres (decision D1), then check /health, setup status, the web
# app (when OCTIPUS_WEB_DIST names one) and that no Node process runs; stops
# the backend and removes the prefix on exit.
#
#   rust/scripts/install-native.sh        exit 0 = install works
#
# The first run compiles the backend (minutes). CARGO_TARGET_DIR (default
# this checkout's rust/target) is shared to reuse built dependencies.
set -euo pipefail
# The caller's Octipus settings must not leak into the test install.
unset API_PORT WEB_PORT API_HOST STORAGE_MODE DATABASE_URL DATA_DIR ENV_FILE OCTIPUS_STATE_DIR OCTIPUS_BIN
repo=$(cd "$(dirname "$0")/../.." && pwd)
T=$(mktemp -d)
log() { printf '[install-native.sh] %s\n' "$*" >&2; }
fail() { log "FAIL: $*"; exit 1; }
cleanup() {
  local status=$?
  [ -x "$T/bin/octi" ] && OCTIPUS_BIN="$T/bin/octipus" "$T/bin/octi" stop >/dev/null 2>&1 || true
  pkill -f "$T/" 2>/dev/null || true
  rm -rf "$T"
  exit "$status"
}
trap cleanup EXIT
port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
# Toolchain and Postgres-bundle caches stay in the real HOME.
real_home=$HOME
export RUSTUP_HOME=${RUSTUP_HOME:-$real_home/.rustup} CARGO_HOME=${CARGO_HOME:-$real_home/.cargo}
export OCTIPUS_PG_BUNDLE_CACHE=${OCTIPUS_PG_BUNDLE_CACHE:-$real_home/.cache/octipus/pg-bundle}
export PATH=$CARGO_HOME/bin:$PATH
export HOME=$T/home OCTIPUS_INSTALL_DIR=$T/app OCTIPUS_BIN_DIR=$T/bin OCTIPUS_REPO=$repo
OCTIPUS_BRANCH=$(git -C "$repo" symbolic-ref --short HEAD) || fail "detached HEAD"
export OCTIPUS_BRANCH CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$repo/rust/target}
export OCTIPUS_SETUP_STORAGE=embedded OCTIPUS_SETUP_API_PORT=$port OCTIPUS_SETUP_PROVIDER=ollama \
  OCTIPUS_SETUP_MODEL=llama3.2:3b OCTIPUS_SETUP_ADMIN_USER=admin OCTIPUS_SETUP_ADMIN_PASS="Install-$RANDOM-Check9"
mkdir -p "$HOME"

log "installing $OCTIPUS_BRANCH into $T (port $port)"
bash "$repo/scripts/install.sh" --non-interactive --start >"$T/install.log" 2>&1 \
  || { tail -60 "$T/install.log" >&2; fail "install.sh"; }
api="http://127.0.0.1:$port"
[ "$(curl -fsS "$api/health")" = '{"status":"ok"}' ] || fail "/health"
log "ok: /health"
curl -fsS "$api/api/settings/setup-status" | grep -q '"setupComplete":true' || fail "setup not complete"
log "ok: setup complete"
if [ -n "${OCTIPUS_WEB_DIST:-}" ]; then
  curl -fsS "$api/" | grep -qi '<html' || fail "web app not served"
  log "ok: web app served"
fi
! pgrep -af node | grep -q "$T/" || fail "a Node process runs under the install"
log "ok: no Node process"
log "PASS"
