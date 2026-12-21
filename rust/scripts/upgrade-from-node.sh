#!/usr/bin/env bash
# Upgrade a Node install to the Rust backend (plan §5 Phase 5 gate).
#
# 1. Start the compose database alone and run the frozen Node reference
#    (conformance/scripts/node-reference.sh) against it: it migrates and seeds as on every boot; register a
#    user, save a note and write a workspace file through it. Stop Node and
#    copy its workspace into the compose workspace volume as uid 1000.
# 2. Snapshot every table (row count and a digest of all rows).
# 3. Run the Rust image's `octipus migrate` and `octipus seed` on the same
#    database, snapshot again: migrate applies only the Rust-owned migrations
#    (journal suffix past Node's) and every row is kept (`check_migrate_snapshot`
#    in install-lib.sh). Then boot it, stop it: against that post-migration
#    snapshot every table must be unchanged except the six that boot
#    writes runtime state into, as Node's boot does on every start (capability
#    probes, the mcp-bootstrap token and its audit row, the scheduled cleanup
#    run, the artifact cleanup job and scheduler heartbeat in
#    kv_queue/kv_store; `boot_tables` in install-lib.sh), which may only grow.
# 4. Start it again and read the note and the workspace file back natively
#    with the token Node issued (same JWT_SECRET); recreate the container and
#    read the file again (it lives on the volume, not in the container).
#
# This covers an external-database install. A Node embedded (PGlite)
# DATA_DIR is converted natively by `octipus import-pglite`, tested by
# rust/bin/octipus/tests/embedded.rs; Node runs here only as the old install
# being upgraded, from the frozen reference, never from the Rust side.
#
# Containers, networks and volumes are removed on exit.
#
#   rust/scripts/upgrade-from-node.sh     exit 0 = upgrade keeps the data
#
# Prepares the frozen Node reference. OCTIPUS_RUST_IMAGE and
# OCTIPUS_SKIP_BUILD as in install-fresh.sh.
#
# ponytail: Node runs from the reference worktree on the host instead of from the Node
# image (Dockerfile, a 4 GB build): both write the same database volume. The
# workspace Node wrote on the host is copied into the volume as uid 1000, the
# Node image's `node` user; the other file volumes are not exercised. Use the
# Node image here if a volume-level difference ever matters.
set -euo pipefail
# shellcheck source=install-lib.sh
source "$(dirname "$0")/install-lib.sh" octipus-upgrade

build_image
check_no_node

log "starting the database of $project"
compose_up octipus-db
db_url=$(host_db_url)

# ---- 1. Node install ----
node_port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
node_api="http://127.0.0.1:$node_port"
mkdir -p "$work"/{home,data}
# No WORKSPACE_PATH/DOCUMENTS_PATH for Node: its first boot would persist them
# into the settings table (migrateEnvToDb), and that row outranks the Rust
# image's WORKSPACE_PATH. The Node image sets WORKSPACE_ROOT, which Node does
# not read, so a real Node install has no such row and uses
# ~/.octipus/workspace; the same happens here.
node_ws="$work/home/.octipus/workspace"
: >"$work/empty.env"
node_ref="$("$repo/conformance/scripts/node-reference.sh")"
log "starting Node on $node_api"
(
  cd "$node_ref"
  exec env -i PATH="$PATH" LANG=C.UTF-8 TZ=UTC HOME="$work/home" ENV_FILE="$work/empty.env" \
    NODE_ENV=production LOG_LEVEL=warn STORAGE_MODE=external DATABASE_URL="$db_url" \
    API_HOST=127.0.0.1 API_PORT="$node_port" DATA_DIR="$work/data" \
    MASTER_KEY="$MASTER_KEY" JWT_SECRET="$JWT_SECRET" SESSION_SECRET="$SESSION_SECRET" \
    setsid "$node_ref/node_modules/.bin/tsx" --import "$node_ref/scripts/md-loader.mjs" "$node_ref/src/index.ts"
) >"$work/node.log" 2>&1 &
node_pid=$!
cleanups+=("kill -TERM -- -$node_pid 2>/dev/null; sleep 1; kill -KILL -- -$node_pid 2>/dev/null")

for i in $(seq 1 180); do
  curl -fsS "$node_api/api/health/ready" >/dev/null 2>&1 && break
  kill -0 "$node_pid" 2>/dev/null || { tail -40 "$work/node.log" >&2; fail "Node exited before it was ready"; }
  [[ $i == 180 ]] && { tail -40 "$work/node.log" >&2; fail "Node not ready after 180 s"; }
  sleep 1
done

# NODE_ENV=production answers with the session cookie only; its value is
# also accepted as a bearer token (conformance/src/fullstack.ts registerUser).
curl -fsS -D "$work/register.headers" -o /dev/null -X POST "$node_api/api/auth/register" \
  -H 'Content-Type: application/json' -d '{"username":"upgrade_user","password":"UpgradeFixture123!"}' \
  || fail "register through Node"
token=$(sed -n 's/^[Ss]et-[Cc]ookie: session_token=\([^;]*\).*/\1/p' "$work/register.headers" | tr -d '\r')
[[ -n "$token" ]] || fail "no session_token cookie in the registration answer"
marker="upgrade-marker-$$"
curl -fsS -X POST "$node_api/api/notes" -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
  -d "{\"title\":\"$marker\",\"body\":\"written by the Node backend\"}" >/dev/null || fail "save note through Node"
ws_write="{\"args\":{\"path\":\"$marker.txt\",\"content\":\"$marker\"}}"
curl -fsS -X POST "$node_api/api/tools/filesystem/tools/write_file/execute" -H "Authorization: Bearer $token" \
  -H 'Content-Type: application/json' -d "$ws_write" >/dev/null || fail "write workspace file through Node"
[[ -n "$(find "$node_ws" -name "$marker.txt")" ]] || fail "Node did not write $marker.txt under $node_ws"
log "ok: Node install has a user, note $marker and workspace file $marker.txt"

kill -TERM -- "-$node_pid"
for _ in $(seq 1 30); do kill -0 "$node_pid" 2>/dev/null || break; sleep 1; done
kill -0 "$node_pid" 2>/dev/null && fail "Node did not stop within 30 s"

dc run --rm --no-deps -T --user 1000:1000 -v "$node_ws:/node-workspace:ro" --entrypoint /bin/sh octipus \
  -c 'cp -a /node-workspace/. /data/workspace/' >"$work/copy.log" 2>&1 \
  || { cat "$work/copy.log" >&2; fail "copy Node's workspace into the volume"; }

# ---- 2. Snapshot ----
snapshot() {
  psql_db -c "
    select table_schema || '.' || table_name || ' ' || (xpath('/row/c/text()', query_to_xml(format(
      'select count(*) || '' '' || md5(coalesce(string_agg(t::text, ''|'' order by t::text), '''')) as c from %I.%I t',
      table_schema, table_name), false, true, '')))[1]::text
    from information_schema.tables
    where table_schema in ('public', 'drizzle') and table_type = 'BASE TABLE'
    order by 1"
}
snapshot >"$work/before.txt"
log "snapshot: $(wc -l <"$work/before.txt") tables"

# ---- 3. Rust migrate + seed keep every row; boot loses none ----
# Compared before any request: requests themselves may append audit rows.
log "running the Rust backend's migrate and seed"
dc run --rm --no-deps -T --entrypoint /bin/sh octipus -c 'octipus migrate && octipus seed' >"$work/migrate.log" 2>&1 \
  || { cat "$work/migrate.log" >&2; fail "octipus migrate/seed on Node's database"; }
snapshot >"$work/after.txt"
rust_only=$(python3 -c 'import json, sys; n = [len(json.load(open(f))["entries"]) for f in sys.argv[1:]]; print(n[1] - n[0])' \
  "$node_ref/src/db/migrations/meta/_journal.json" "$repo/rust/crates/octipus-db/migrations/meta/_journal.json")
(( rust_only >= 0 )) || fail "Rust journal is shorter than Node's"
check_migrate_snapshot "$work/before.txt" "$work/after.txt" "$rust_only" \
  || fail "migrate and seed changed Node's data beyond the $rust_only Rust-owned migrations (details above)"
log "ok: migrate applied $rust_only Rust-owned migrations and seed kept every row ($(wc -l <"$work/after.txt") tables)"

log "starting the Rust backend"
start_rust() {
  compose_up octipus
  api="http://127.0.0.1:$(host_port octipus 3005)"
  wait_healthy "$api/health"
}
start_rust
dc stop octipus >/dev/null 2>&1
snapshot >"$work/booted.txt"
check_boot_snapshot "$work/after.txt" "$work/booted.txt" \
  || fail "boot changed user data, the table set or a runtime table's row count (details above)"
log "ok: boot kept every non-runtime table byte-identical and lost no runtime row ($(wc -l <"$work/booted.txt") tables)"

# ---- 4. Node's data served natively, with Node's session token ----
start_rust
notes=$(curl -fsS "$api/api/notes" -H "Authorization: Bearer $token") || fail "GET /api/notes from the Rust backend"
json "any(n['title'] == '$marker' for n in j['notes'])" "$notes" >/dev/null \
  || fail "note $marker missing after the upgrade: $notes"
log "ok: Rust backend serves Node's note with Node's token"

ws=$(curl -fsS "$api/api/workspace" -H "Authorization: Bearer $token") || fail "GET /api/workspace from the Rust backend"
json "j['rootPath'].startswith('/data/workspace/')" "$ws" >/dev/null || fail "workspace root is not the volume: $ws"
read_marker() {
  local out
  out=$(curl -fsS -X POST "$api/api/tools/filesystem/tools/read_file/execute" -H "Authorization: Bearer $token" \
    -H 'Content-Type: application/json' -d "{\"args\":{\"path\":\"$marker.txt\"}}") \
    || fail "read $marker.txt from the Rust backend ($1)"
  [[ "$out" == *"$marker"* && "$out" != *'"error"'* ]] || fail "$marker.txt not served $1: $out"
}
read_marker "after the upgrade"
compose_up --force-recreate octipus
api="http://127.0.0.1:$(host_port octipus 3005)"  # new random host port
wait_healthy "$api/health"
read_marker "after recreating the container"
log "ok: Node's workspace file survives the upgrade and container recreation"
log "PASS"
