#!/usr/bin/env bash
# Upgrade of a running Node installation with embedded (PGlite) storage to the
# Rust backend, on a disposable data directory. The frozen Node reference
# (conformance/node-reference) is the legacy backend, tracked the way the Node
# CLI tracked it (~/.octipus/backend.pid, its own session). The install is a
# Git checkout of that legacy commit at ~/.octipus/app, as the Node installer
# left it (no scripts/update.sh, octi linked to dist/octi), whose upstream
# then moves to OCTIPUS_UPDATE_REV (default HEAD). The exact command of
# docs/INSTALLATION.md "Upgrading from the Node backend" runs from there:
#   git -C ~/.octipus/app pull --ff-only && bash ~/.octipus/app/scripts/update.sh
# including the updater's own `cargo build --release --locked` of the new
# checkout (into OCTIPUS_BIN's target directory, so dependencies are reused),
# with `node`, `npm`, `npx` and `tsx` on PATH replaced by shims that record a
# call. Checks that the build ran and replaced OCTIPUS_BIN, that no Node tool
# was called, that the Node backend is gone, that octi is relinked, that the
# backend runs the Rust binary, that the account registered under Node logs
# in under Rust, and that the PGlite original is kept as
# <DATA_DIR>.pglite-backup-*. Removes everything it started on exit.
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
[ "$(basename "$(dirname "$bin")")" = release ] || fail "OCTIPUS_BIN must be <target>/release/octipus"
legacy=$(git -C "$ref" rev-parse HEAD)
target=$(git -C "$repo" rev-parse "${OCTIPUS_UPDATE_REV:-HEAD}")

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
# Toolchain and Postgres-bundle caches stay in the real HOME.
real_home=$HOME
export RUSTUP_HOME=${RUSTUP_HOME:-$real_home/.rustup} CARGO_HOME=${CARGO_HOME:-$real_home/.cargo}
export OCTIPUS_PG_BUNDLE_CACHE=${OCTIPUS_PG_BUNDLE_CACHE:-$real_home/.cache/octipus/pg-bundle}
export HOME="$work/home" DATA_DIR="$work/data" STORAGE_MODE=embedded
export API_HOST=127.0.0.1 API_PORT=$(free_port) EMBEDDED_DB_PORT=$(free_port)
export MASTER_KEY=$(secret master) JWT_SECRET=$(secret jwt) SESSION_SECRET=$(secret session)
export WORKSPACE_PATH="$work/workspace" DOCUMENTS_PATH="$work/documents" ENV_FILE="$work/empty.env"
export TZ=UTC LOG_LEVEL=warn NODE_ENV=production
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
mkdir -p "$HOME/.octipus" "$HOME/.local/bin"
: > "$ENV_FILE"
# The legacy install: a checkout of the Node reference commit tracking main of
# a scratch origin that shares this repository's objects.
origin="$work/origin.git" app="$HOME/.octipus/app"
git init -q --bare "$origin"
echo "$(git -C "$repo" rev-parse --path-format=absolute --git-common-dir)/objects" > "$origin/objects/info/alternates"
git -C "$origin" update-ref refs/heads/main "$legacy"
git -C "$origin" symbolic-ref HEAD refs/heads/main
git clone -q --shared --branch main "$origin" "$app"
[ ! -e "$app/scripts/update.sh" ] || fail "legacy checkout already has scripts/update.sh"
ln -s "$app/dist/octi" "$HOME/.local/bin/octi"
git -C "$origin" update-ref refs/heads/main "$target"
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
log "documented upgrade: git pull --ff-only && scripts/update.sh (with its cargo build)"
shims="$work/no-node" called="$work/node-called"
mkdir -p "$shims"
for tool in node npm npx tsx; do
  printf '#!/bin/sh\necho "%s $*" >> "%s"\nexit 97\n' "$tool" "$called" > "$shims/$tool"
  chmod +x "$shims/$tool"
done
built_before=$(stat -c %Y "$bin")
sleep 1
PATH="$shims:$CARGO_HOME/bin:$PATH" CARGO_TARGET_DIR=$(dirname "$(dirname "$bin")") \
  bash -c 'git -C ~/.octipus/app pull --ff-only && bash ~/.octipus/app/scripts/update.sh' \
  > "$work/update.log" 2>&1 || { cat "$work/update.log" >&2; fail "documented upgrade command"; }
[ "$(git -C "$app" rev-parse HEAD)" = "$target" ] || fail "checkout not at $target"
kill -0 "$node_pid" 2>/dev/null && fail "Node backend still running after the update"
# The differential control can run the same reference entry point concurrently.
pgrep -g "$node_pid" -f "$ref/src/index.ts" >/dev/null \
  && fail "a Node backend process survived the update"
log "ok: Node backend and its children stopped"
grep -q '^> cargo build --release --locked --bin octipus --bin octipus-mcp' "$work/update.log" \
  || fail "update did not run its cargo build: $(cat "$work/update.log")"
grep -q 'Finished `release` profile' "$work/update.log" || fail "cargo build did not finish"
[ "$(stat -c %Y "$bin")" -gt "$built_before" ] || fail "the updater's build did not replace $bin"
[ ! -e "$called" ] || fail "the update called a Node tool: $(cat "$called")"
log "ok: the updater built the backend with cargo and called no Node tool"
[ "$(readlink "$HOME/.local/bin/octi")" = "$app/bin/octi" ] || fail "octi not relinked to bin/octi"
compgen -G "$DATA_DIR.pglite-backup-*" >/dev/null || fail "no PGlite backup next to $DATA_DIR"
grep -q 'backend was restarted' "$work/update.log" || fail "update did not restart the backend: $(cat "$work/update.log")"
wait_healthy || fail "Rust backend not healthy"
exe=$(readlink "/proc/$(cat "$HOME/.octipus/backend.pid")/exe")
[ "$exe" = "$(readlink -f "$bin")" ] || fail "the backend runs $exe, not the Rust binary"
code=$(curl -s -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' -d "$user" "$api/api/auth/login")
[ "$code" = 200 ] || fail "login under Rust with the Node account: HTTP $code"
log "ok: the Node account logs in under Rust"
"$bin" stop
log "PASS"
