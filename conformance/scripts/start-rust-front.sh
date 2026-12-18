#!/usr/bin/env bash
# Start command for CONFORMANCE_TARGET=rust (conformance/src/run.ts): the Rust
# backend (`octipus serve`) alone on the API_PORT the runner allocated. No Node
# process runs behind it (6b cutover, AGENTS.md D14); the Node reference only
# runs as CONFORMANCE_TARGET=node. Runs with the repository root as cwd and the
# runner's fixed environment; STORAGE_MODE=embedded (CONFORMANCE_STORAGE=embedded,
# plan item 4g) needs nothing extra here: the binary owns the bundled Postgres.
# The runner stops it by signalling the whole process group.
#
# Runner lifeline (5d990e53): the runner starts this script in its own session
# with the write end of a pipe on fd 3. A runner that dies without stopping it
# (a cancelled gate run kills the runner, not this session) closes that pipe.
# The watcher then sends SIGTERM to every other process of this script's group
# (the script's own `wait` then sees the binary exit and stops as usual;
# signalling the script itself made bash spin under load) and, as a backstop
# for a child that ignores SIGTERM, SIGKILLs the whole group, script included,
# after 10 s. `-$$` is only this group: the runner made $$ its leader.
set -uo pipefail
# A dead runner's log pipe must not kill this script before it stops the binary.
trap '' PIPE

front_pid=
watch_pid=
if { : <&3; } 2>/dev/null; then
  # `read -t` on a pipe it holds both ends of is the sleep: killing the
  # watcher leaves no orphan.
  ( while read -r -u 3 _; do :; done
    for pid in $(pgrep -g $$); do
      [[ $pid == "$$" || $pid == "$BASHPID" ]] || kill -TERM "$pid" 2>/dev/null
    done
    read -rt 10 _ <> <(:); kill -KILL -- -$$ 2>/dev/null ) &
  watch_pid=$!
  exec 3<&-
  trap 'kill -KILL $watch_pid 2>/dev/null; wait $watch_pid 2>/dev/null' EXIT
fi

front="$(pwd)/rust/target/release/octipus"
if [[ ! -x "$front" ]]; then
  echo "start-rust-front: $front missing; run: cargo build --release --bin octipus (in rust/)" >&2
  exit 1
fi

stop() {
  [[ -n "$front_pid" ]] || return 0
  kill "$front_pid" 2>/dev/null
  for _ in $(seq 1 20); do
    kill -0 "$front_pid" 2>/dev/null || break
    sleep 0.5
  done
  kill -KILL "$front_pid" 2>/dev/null
  wait "$front_pid"
}
trap 'stop; exit 143' TERM
trap 'stop; exit 130' INT

# The disposable database has no schema on first start. Apply migrations
# before serving, as the Rust Docker entrypoint does.
"$front" migrate 3<&- &
front_pid=$!
wait "$front_pid" || {
  status=$?
  echo "start-rust-front: octipus migrate exited with status $status" >&2
  exit "$status"
}
front_pid=

# FRONT_METRICS_TOKEN (set by the runner) enables the front's /metrics only;
# /api/metrics stays off.
OCTIPUS_FRONT_METRICS_TOKEN="${FRONT_METRICS_TOKEN:-}" "$front" serve 3<&- &
front_pid=$!
wait "$front_pid"
status=$?
echo "start-rust-front: octipus exited with status $status" >&2
exit "$status"
