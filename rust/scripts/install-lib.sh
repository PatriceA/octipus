# Shared by rust/scripts/install-fresh.sh and upgrade-from-node.sh: build the
# Rust backend image, run rust/docker/docker-compose.yml under a throwaway
# project, check the image has no Node, and remove everything on exit.
# Source it; it sets `repo`, `image`, `project`, `work` and an EXIT trap.

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
image=${OCTIPUS_RUST_IMAGE:-octipus-rust:local}
project=${1:-octipus-install}-$$
work=$(mktemp -d)
compose_file="$repo/rust/docker/docker-compose.yml"
label_args=(--label octipus-rust-test=1)
[[ -n "${OCTIPUS_LANE_ID:-}" ]] && label_args+=(--label "octipus.lane=$OCTIPUS_LANE_ID")
cleanups=()

log() { printf '[%s] %s\n' "$(basename "$0")" "$*" >&2; }
fail() { log "FAIL: $*"; exit 1; }

on_exit() {
  local status=$? c
  for c in "${cleanups[@]}"; do eval "$c" || true; done
  if ! docker compose -p "$project" -f "$compose_file" -f "$work/labels.yml" down -v --remove-orphans >"$work/cleanup.log" 2>&1; then
    log "FAIL: cleanup failed for $project (containers, networks or volumes may remain)"
    cat "$work/cleanup.log" >&2
    [[ "$status" != 0 ]] || status=1
  fi
  rm -rf "$work"
  exit "$status"
}
trap on_exit EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Test labels on every container of the project (AGENTS.md "Leave nothing
# behind"); random host ports so a running Octipus is never in the way.
{
  echo "services:"
  for s in octipus octipus-db; do
    echo "  $s:"
    echo "    labels:"
    echo "      octipus-rust-test: \"1\""
    [[ -n "${OCTIPUS_LANE_ID:-}" ]] && echo "      octipus.lane: \"$OCTIPUS_LANE_ID\""
  done
} >"$work/labels.yml"
export OCTIPUS_IMAGE=$image OCTIPUS_API_PORT=0 OCTIPUS_WEB_PORT=0 POSTGRES_PORT=0
export MASTER_KEY=${MASTER_KEY:-$(openssl rand -hex 32)}
export JWT_SECRET=${JWT_SECRET:-$(openssl rand -hex 32)}
export SESSION_SECRET=${SESSION_SECRET:-$(openssl rand -hex 32)}
# The compose file splices POSTGRES_PASSWORD into DATABASE_URL unencoded, so
# a value that needs percent-encoding would break the backend's URL.
export POSTGRES_PASSWORD=${POSTGRES_PASSWORD:-octipus}
[[ "$POSTGRES_PASSWORD" =~ ^[A-Za-z0-9._~-]+$ ]] \
  || fail "POSTGRES_PASSWORD must be URL-safe (A-Z a-z 0-9 . _ ~ -)"

dc() { docker compose -p "$project" -f "$compose_file" -f "$work/labels.yml" "$@"; }

# Build from the tracked files only: the classic builder ignores
# rust/Dockerfile.dockerignore and would otherwise send rust/target.
build_image() {
  if [[ "${OCTIPUS_SKIP_BUILD:-}" == 1 ]]; then
    docker image inspect "$image" >/dev/null || fail "OCTIPUS_SKIP_BUILD=1 but $image does not exist"
    return
  fi
  local profile=${OCTIPUS_CARGO_PROFILE:-release}
  log "building $image ($profile)"
  (cd "$repo" && git ls-files -co --exclude-standard -z \
    | tar --null --ignore-failed-read -T - -c 2>/dev/null) \
    | docker build -f rust/Dockerfile --build-arg "CARGO_PROFILE=$profile" -t "$image" - >"$work/build.log" 2>&1 \
    || { tail -60 "$work/build.log" >&2; fail "docker build failed"; }
}

# Acceptance: the backend image runs no Node and ships no npm.
check_no_node() {
  local found
  found=$(docker run --rm "${label_args[@]}" --entrypoint /bin/sh "$image" -c '
    for c in node nodejs npm npx corepack yarn pnpm; do command -v "$c"; done
    dpkg-query -W -f "\${Package}\n" 2>/dev/null | grep -E "^(nodejs|npm|libnode[0-9]*)$"
    find / -xdev \( -name node_modules -o -name "node" -type f \) 2>/dev/null
    true') || fail "cannot inspect $image"
  [[ -z "$found" ]] || fail "$image contains Node: $found"
  log "ok: no node/npm/node_modules in $image"
}

host_port() { dc port "$1" "$2" | sed 's/.*://'; }

# Host-side URL of the compose database, same credentials as the backend's.
host_db_url() { printf 'postgresql://octipus:%s@127.0.0.1:%s/octipus' "$POSTGRES_PASSWORD" "$(host_port octipus-db 5432)"; }

wait_healthy() {
  local url=$1 i
  for i in $(seq 1 120); do
    curl -fsS "$url" >/dev/null 2>&1 && return 0
    sleep 1
  done
  dc logs --tail 80 >&2 || true
  fail "$url not healthy after 120 s"
}

# `json <python expr over j> <json>`: host-side JSON check without jq.
json() { python3 -c 'import json, sys; j = json.loads(sys.argv[2]); r = eval(sys.argv[1]); print(r if isinstance(r, str) else json.dumps(r)); sys.exit(0 if r else 1)' "$1" "$2" 2>/dev/null; }

# `compose_up <args>`: quiet unless it fails.
compose_up() { dc up -d --no-build --wait "$@" >"$work/up.log" 2>&1 || { cat "$work/up.log" >&2; dc logs --tail 80 >&2; fail "compose up $*"; }; }

psql_db() { dc exec -T octipus-db psql -U octipus -d octipus -AtX -v ON_ERROR_STOP=1 "$@"; }

# Snapshots contain one "<table> <row count> <digest>" line per table.
# `octipus migrate` + `seed` on a Node-era database apply exactly the
# Rust-owned migrations ($3 = Rust journal entries minus Node's): the journal
# table grows by $3 rows. With none, every table stays byte for byte; with
# some, they may add tables and rewrite rows (ALTER ... DEFAULT), so only the
# row count of every existing table is kept.
check_migrate_snapshot() {
  awk -v delta="$3" '
    FILENAME == ARGV[1] { before[$1] = $2; digest[$1] = $3; next }
    {
      seen[$1] = 1
      if ($1 == "drizzle.__drizzle_migrations") {
        if ($2 != before[$1] + delta) {
          print "journal has " $2 " rows, expected " before[$1] " + " delta
          failed = 1
        }
      } else if (!($1 in before)) {
        if (delta == 0) { print "unexpected table " $1; failed = 1 }
      } else if ($2 != before[$1] || (delta == 0 && $3 != digest[$1])) {
        print $1 " rows changed by migrate (" before[$1] " " digest[$1] " -> " $2 " " $3 ")"
        failed = 1
      }
    }
    END {
      if (!("drizzle.__drizzle_migrations" in before)) { print "no Node journal in the baseline"; failed = 1 }
      for (table in before) if (!(table in seen)) { print "missing table " table; failed = 1 }
      exit failed
    }
  ' "$1" "$2" >&2
}

# Boot writes runtime state into the tables of `boot_tables` (capability
# probes, the mcp-bootstrap token and its audit row, the scheduled cleanup
# run, queue jobs and the scheduler heartbeat), as Node's boot does: those may
# grow and change. Every other table keeps every row byte for byte (count and
# digest), so a user row rewritten in place fails too.
boot_tables="public.capabilities public.api_tokens public.audit_log public.cleanup_audit_log public.kv_queue public.kv_store"
check_boot_snapshot() {
  awk -v runtime="$boot_tables" '
    BEGIN { split(runtime, names, " "); for (i in names) boot[names[i]] = 1 }
    FILENAME == ARGV[1] {
      before[$1] = $2
      digest[$1] = $3
      next
    }
    {
      seen[$1] = 1
      if (!($1 in before)) {
        print "unexpected table " $1
        failed = 1
      } else if ($2 < before[$1]) {
        print $1 " row count decreased from " before[$1] " to " $2
        failed = 1
      } else if (!($1 in boot) && ($2 != before[$1] || $3 != digest[$1])) {
        print $1 " rows changed by boot (" before[$1] " " digest[$1] " -> " $2 " " $3 ")"
        failed = 1
      }
    }
    END {
      if (length(before) == 0) {
        print "empty baseline snapshot"
        failed = 1
      }
      for (table in before) {
        if (!(table in seen)) {
          print "missing table " table
          failed = 1
        }
      }
      exit failed
    }
  ' "$1" "$2" >&2
}
