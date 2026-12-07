#!/usr/bin/env bash
# Start command for CONFORMANCE_TARGET=rust (conformance/src/run.ts): the Node
# backend on a free loopback port and the Rust strangler front
# (`octipus serve`) on the API_PORT the runner allocated, proxying everything
# but /health and /metrics to Node. Runs with the repository root as cwd and
# the runner's fixed environment. The runner stops it by signalling the whole
# process group; if either process exits on its own, the other is stopped too,
# so the runner sees the exit instead of a half-alive backend.
#
# STORAGE_MODE=embedded (CONFORMANCE_STORAGE=embedded, plan item 4g): the front
# owns the bundled Postgres, so it starts first; Node then connects to that
# server as an external database (DATABASE_URL from DATA_DIR/postgres.json).
set -uo pipefail

repo=$(pwd)
front="$repo/rust/target/release/octipus"
if [[ ! -x "$front" ]]; then
  echo "start-rust-front: $front missing; run: cargo build --release --bin octipus (in rust/)" >&2
  exit 1
fi

internal=$(node -e "const s=require('node:net').createServer();s.listen(0,'127.0.0.1',()=>{console.log(s.address().port);s.close()})") || {
  echo "start-rust-front: cannot allocate the internal Node port" >&2
  exit 1
}

node_pid=
front_pid=
stop() { kill $node_pid $front_pid 2>/dev/null; wait; }
trap 'stop; exit 143' TERM
trap 'stop; exit 130' INT

start_front() {
  # FRONT_METRICS_TOKEN (set by the runner) enables the front's /metrics only;
  # Node's /api/metrics stays off.
  METRICS_TOKEN="${FRONT_METRICS_TOKEN:-}" OCTIPUS_UPSTREAM_URL="http://127.0.0.1:$internal" "$front" serve &
  front_pid=$!
}

if [[ "${STORAGE_MODE:-}" == embedded ]]; then
  info="$DATA_DIR/postgres.json"
  rm -f "$info"
  start_front
  for _ in $(seq 1 240); do
    [[ -s "$info" ]] && break
    kill -0 "$front_pid" 2>/dev/null || { wait "$front_pid"; exit $?; }
    sleep 0.5
  done
  db_url=$(node -e "process.stdout.write(JSON.parse(require('node:fs').readFileSync(process.argv[1], 'utf8')).url)" "$info") || {
    echo "start-rust-front: the embedded database did not come up ($info)" >&2
    stop
    exit 1
  }
  STORAGE_MODE=external DATABASE_URL="$db_url" API_HOST=127.0.0.1 API_PORT="$internal" \
    "$repo/node_modules/.bin/tsx" --import "$repo/scripts/md-loader.mjs" "$repo/src/index.ts" &
  node_pid=$!
else
  API_HOST=127.0.0.1 API_PORT="$internal" \
    "$repo/node_modules/.bin/tsx" --import "$repo/scripts/md-loader.mjs" "$repo/src/index.ts" &
  node_pid=$!
  start_front
fi

wait -n "$node_pid" "$front_pid"
status=$?
echo "start-rust-front: a process exited with status $status; stopping the other" >&2
stop
exit "$status"
