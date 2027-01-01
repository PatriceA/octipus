#!/usr/bin/env bash
# nextest setup script (.config/nextest.toml): one Postgres for the whole test
# run. Tests clone their database from it instead of starting a container each
# (crates/octipus-db/tests/common/shared.rs, which also makes the template).
#
# It does not wait for Postgres: the first test that needs it does. Without
# Docker it sets nothing, and tests start their own container as before.
set -euo pipefail

runner=$PPID
name="octipus-rust-db-test-shared-$runner-$$"
labels=(--label octipus-rust-test=1)
[ -z "${OCTIPUS_LANE_ID-}" ] || labels+=(--label "octipus.lane=$OCTIPUS_LANE_ID")

# Removes the server when nextest ends, however it ends. No output handles of
# ours: nextest waits for those.
(
	trap '' INT TERM HUP
	while kill -0 "$runner" 2>/dev/null; do sleep 1; done
	for _ in $(seq 60); do
		docker rm -f -v "$name" && break
		sleep 2
	done
) </dev/null >/dev/null 2>&1 &

# The data is thrown away, so nothing is flushed to disk. A test's pools hold
# up to some tens of connections, and tests run side by side.
if docker run -d --name "$name" "${labels[@]}" --shm-size 1g \
	-e POSTGRES_PASSWORD=test-only -p 127.0.0.1::5432 \
	pgvector/pgvector:pg18-trixie \
	-c fsync=off -c synchronous_commit=off -c full_page_writes=off \
	-c max_connections=2000 -c shared_buffers=512MB -c max_wal_size=4GB >/dev/null &&
	port=$(docker port "$name" 5432/tcp | head -1); then
	echo "OCTIPUS_TEST_PG=postgres://postgres:test-only@127.0.0.1:${port##*:}" >>"$NEXTEST_ENV"
else
	echo "no shared Postgres: each database test starts its own" >&2
fi
