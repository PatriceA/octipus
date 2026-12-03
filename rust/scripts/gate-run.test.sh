#!/usr/bin/env bash
# Self-check for gate-run.sh: success, failure, interruption, a supervisor
# killed with SIGKILL, and two concurrent runs that must not touch each
# other's containers. Needs Docker with a locally present image ($IMAGE).
# Run: rust/scripts/gate-run.test.sh   (exit 0 = all checks passed)
set -uo pipefail

GATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/gate-run.sh"
IMAGE=${IMAGE:-pgvector/pgvector:pg16}
export OCTIPUS_GATE_RUNS_DIR
OCTIPUS_GATE_RUNS_DIR=$(mktemp -d)
fails=0

check() { # check DESC CMD...
	if "${@:2}"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi
}
field() { "$GATE" status "$1" | tr ' ' '\n' | sed -n "s/^$2=//p"; }
containers() { docker ps -aq --filter "label=octipus-gate-run=$1" | wc -l; }
alive() { kill -0 "$1" 2>/dev/null; }

# A command that owns a container and a grandchild in its own process group
# (as the interop tests' Node processes), then sleeps or exits.
owner() { # owner PIDFILE EXIT|sleep
	cat <<EOF
docker create --name gate-test-\$OCTIPUS_GATE_RUN-\$\$ $IMAGE >/dev/null
python3 -c 'import os,time; os.setpgid(0,0); time.sleep(600)' &
echo \$! > $1
echo marker-out; echo marker-err >&2
if [ "$2" = sleep ]; then sleep 600; else exit $2; fi
EOF
}

d=$OCTIPUS_GATE_RUNS_DIR

# Success.
id=$("$GATE" start -- bash -c "$(owner "$d/p1" 0)")
"$GATE" wait "$id" 120 >/dev/null
check "success exit 0" test $? -eq 0
check "success state" test "$(field "$id" state)" = success
check "success log has stdout+stderr" grep -q marker-err "$d/$id/log"
check "success container removed" test "$(containers "$id")" -eq 0
check "success grandchild killed" bash -c "! kill -0 $(cat "$d/p1") 2>/dev/null"

# Failure keeps the real exit code.
id=$("$GATE" start -- bash -c "$(owner "$d/p2" 3)")
"$GATE" wait "$id" 120 >/dev/null
check "failure exit 3" test $? -eq 3
check "failure state" test "$(field "$id" state)" = failed
check "failure container removed" test "$(containers "$id")" -eq 0
check "failure grandchild killed" bash -c "! kill -0 $(cat "$d/p2") 2>/dev/null"

# Interrupted, with a concurrent run that must keep its container.
a=$("$GATE" start -- bash -c "$(owner "$d/pa" sleep)")
b=$("$GATE" start -- bash -c "$(owner "$d/pb" sleep)")
for _ in $(seq 60); do [ -s "$d/pa" ] && [ -s "$d/pb" ] && break; sleep 0.5; done
"$GATE" wait "$a" 2 >/dev/null
check "running run waits with 124" test $? -eq 124
check "run A owns one container" test "$(containers "$a")" -eq 1
"$GATE" stop "$a" >/dev/null
check "interrupted state" test "$(field "$a" state)" = interrupted
check "interrupted exit 143" test "$(field "$a" exit)" = 143
check "interrupted container removed" test "$(containers "$a")" -eq 0
check "interrupted grandchild killed" bash -c "! kill -0 $(cat "$d/pa") 2>/dev/null"
check "concurrent run B untouched" test "$(containers "$b")" -eq 1
check "concurrent run B still running" test "$(field "$b" state)" = running
check "run B grandchild alive" alive "$(cat "$d/pb")"
check "A's cleanup names only A" bash -c "! grep -q '$b' '$d/$a/cleanup.log' 2>/dev/null"

# Supervisor SIGKILLed (the runner-timeout case): stop still cleans up.
kill -KILL "$(cat "$d/$b/supervisor.pid")"
sleep 0.5
check "killed supervisor reports lost" test "$(field "$b" state)" = lost
"$GATE" wait "$b" 5 >/dev/null
check "wait on lost run exits 125" test $? -eq 125
"$GATE" stop "$b" >/dev/null
check "lost run recorded" test "$(field "$b" state)" = lost
check "lost run container removed" test "$(containers "$b")" -eq 0
check "lost run grandchild killed" bash -c "! kill -0 $(cat "$d/pb") 2>/dev/null"

rm -rf "$OCTIPUS_GATE_RUNS_DIR"
echo "$fails failure(s)"
[ "$fails" -eq 0 ]
