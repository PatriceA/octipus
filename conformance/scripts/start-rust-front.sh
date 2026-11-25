#!/usr/bin/env bash
# Start command for CONFORMANCE_TARGET=rust (conformance/src/run.ts): the Node
# backend on a free loopback port and the Rust strangler front
# (`octipus serve`) on the API_PORT the runner allocated, proxying everything
# but /health and /metrics to Node. Runs with the repository root as cwd and
# the runner's fixed environment. The runner stops it by signalling the whole
# process group; if either process exits on its own, the other is stopped too,
# so the runner sees the exit instead of a half-alive backend.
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

API_HOST=127.0.0.1 API_PORT="$internal" \
  "$repo/node_modules/.bin/tsx" --import "$repo/scripts/md-loader.mjs" "$repo/src/index.ts" &
node_pid=$!
# FRONT_METRICS_TOKEN (set by the runner) enables the front's /metrics only;
# Node's /api/metrics stays off.
METRICS_TOKEN="${FRONT_METRICS_TOKEN:-}" OCTIPUS_UPSTREAM_URL="http://127.0.0.1:$internal" "$front" serve &
front_pid=$!

stop() { kill "$node_pid" "$front_pid" 2>/dev/null; wait; }
trap 'stop; exit 143' TERM
trap 'stop; exit 130' INT

wait -n "$node_pid" "$front_pid"
status=$?
echo "start-rust-front: a process exited with status $status; stopping the other" >&2
stop
exit "$status"
