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
#
# Runner lifeline (5d990e53): the runner starts this script in its own session
# with the write end of a pipe on fd 3. A runner that dies without stopping it
# (a cancelled gate run kills the runner, not this session) closes that pipe;
# the watcher then stops Node and the front, so no `octipus serve` escapes.
set -uo pipefail
# A dead runner's log pipe must not kill this script before it stops the others.
trap '' PIPE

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
watch_pid=
stop() {
  kill $node_pid $front_pid 2>/dev/null
  for _ in $(seq 1 20); do
    kill -0 $node_pid 2>/dev/null || kill -0 $front_pid 2>/dev/null || break
    sleep 0.5
  done
  kill -KILL $node_pid $front_pid $watch_pid 2>/dev/null
  wait
}
trap 'stop; exit 143' TERM
trap 'stop; exit 130' INT

start_front() {
  # FRONT_METRICS_TOKEN (set by the runner) enables the front's /metrics only;
  # Node's /api/metrics stays off.
  METRICS_TOKEN="${FRONT_METRICS_TOKEN:-}" OCTIPUS_UPSTREAM_URL="http://127.0.0.1:$internal" "$front" serve 3<&- &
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
    "$repo/node_modules/.bin/tsx" --import "$repo/scripts/md-loader.mjs" "$repo/src/index.ts" 3<&- &
  node_pid=$!
else
  API_HOST=127.0.0.1 API_PORT="$internal" \
    "$repo/node_modules/.bin/tsx" --import "$repo/scripts/md-loader.mjs" "$repo/src/index.ts" 3<&- &
  node_pid=$!
  start_front
fi

if { : <&3; } 2>/dev/null; then
  # Builtin `read` only: no child that could outlive the watcher. Stopping a
  # child ends `wait -n` below, which then stops the other one as usual.
  ( trap '' TERM; while read -r -u 3 _; do :; done; kill -TERM "$node_pid" "$front_pid" 2>/dev/null ) &
  watch_pid=$!
  exec 3<&-
  trap 'kill -KILL $watch_pid 2>/dev/null' EXIT
fi

wait -n "$node_pid" "$front_pid"
status=$?
echo "start-rust-front: a process exited with status $status; stopping the other" >&2
stop
exit "$status"
