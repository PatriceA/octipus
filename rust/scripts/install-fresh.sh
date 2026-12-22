#!/usr/bin/env bash
# Fresh install of the Rust backend (plan §5 Phase 5 gate): build the image,
# start rust/docker/docker-compose.yml on empty volumes, and check that the
# backend migrated and seeded the database, serves health, the web app and a
# native route group, and that the image holds no Node. Removes its
# containers, networks and volumes on exit.
#
#   rust/scripts/install-fresh.sh        exit 0 = install works
#
# OCTIPUS_RUST_IMAGE (default octipus-rust:local) names the image;
# OCTIPUS_SKIP_BUILD=1 reuses it as built. OCTIPUS_CARGO_PROFILE=smoke builds
# without optimisation (default release).
set -euo pipefail
# shellcheck source=install-lib.sh
source "$(dirname "$0")/install-lib.sh" octipus-fresh

build_image
check_no_node
docker run --rm "${label_args[@]}" --entrypoint /bin/sh "$image" -ec 'command -v octipus-mcp' \
  || fail "native octipus-mcp is missing from $image"

log "starting $project"
compose_up
api="http://127.0.0.1:$(host_port octipus 3005)"
wait_healthy "$api/health"

# Every journal entry applied, by the backend's own migrate.
journal=$(dc exec -T octipus sh -c 'jq ".entries | length" rust/crates/octipus-db/migrations/meta/_journal.json')
applied=$(psql_db -c 'select count(*) from drizzle.__drizzle_migrations')
[[ "$journal" -gt 0 && "$journal" == "$applied" ]] || fail "migrations: journal $journal, applied $applied"
log "ok: $applied migrations applied"

# Seeds ran (preset pipeline templates, skills, roles).
for t in skills roles; do
  n=$(psql_db -c "select count(*) from $t")
  [[ "$n" -gt 0 ]] || fail "seed: table $t is empty"
done
log "ok: seeds present"

# A second start is a no-op for migrate and seed: same database afterwards.
before=$(psql_db -c 'select count(*) from drizzle.__drizzle_migrations')
dc exec -T octipus sh -c 'octipus migrate && octipus seed' >/dev/null 2>&1 || fail "rerun of migrate/seed"
[[ "$(psql_db -c 'select count(*) from drizzle.__drizzle_migrations')" == "$before" ]] || fail "migrate rerun applied again"
log "ok: migrate and seed rerun cleanly"

# Native setup status (settings group): a fresh install asks for setup.
status=$(curl -fsS "$api/api/settings/setup-status") || fail "setup-status"
json 'j["setupComplete"] is False' "$status" >/dev/null || fail "setup-status on a fresh install: $status"
log "ok: setup-status $status"

# The web app comes from the same port.
curl -fsS "$api/" | grep -qi '<html' || fail "web app not served on $api/"
log "ok: web app served"

log "PASS"
