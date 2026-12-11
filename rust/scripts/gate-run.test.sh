#!/usr/bin/env bash
# Self-check for gate-run.sh: success, failure, interruption, a supervisor
# killed with SIGKILL, run-owned temporary storage, and two concurrent runs that must not touch each
# other's containers. Needs Docker with a locally present image ($IMAGE).
# Run: rust/scripts/gate-run.test.sh   (exit 0 = all checks passed)
set -uo pipefail

GATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/gate-run.sh"
IMAGE=${IMAGE:-pgvector/pgvector:pg18}
# Setup and Docker cleanup share this watchdog. Completion, not host speed,
# decides the lifecycle assertions; run this script in a managed background.
WAIT_SECS=${GATE_TEST_TIMEOUT:-600}
export OCTIPUS_GATE_RUNS_DIR
OCTIPUS_GATE_RUNS_DIR=$(mktemp -d)
fails=0
checks=0
started=$SECONDS

check() { # check DESC CMD...
	checks=$((checks + 1))
	if "${@:2}"; then echo "ok   $1"; else echo "FAIL $1"; fails=$((fails + 1)); fi
}
field() { "$GATE" status "$1" | tr ' ' '\n' | sed -n "s/^$2=//p"; }
containers() { docker ps -aq --filter "label=octipus-gate-run=$1" | wc -l; }
alive() { kill -0 "$1" 2>/dev/null; }

# A command that owns a container and a grandchild in its own process group
# (as the interop tests' Node processes), then sleeps or exits.
owner() { # owner PIDFILE EXIT|sleep
	cat <<EOF
set -e
docker create --name gate-test-\$OCTIPUS_GATE_RUN-\$\$ $IMAGE >/dev/null
docker network create gate-test-\$OCTIPUS_GATE_RUN >/dev/null
docker volume create gate-test-\$OCTIPUS_GATE_RUN >/dev/null
python3 -c 'import os,time; os.setpgid(0,0); time.sleep(600)' &
echo \$! > $1
echo marker-out; echo marker-err >&2
if [ "$2" = sleep ]; then sleep 600; else exit $2; fi
EOF
}

d=$OCTIPUS_GATE_RUNS_DIR

# Success.
id=$("$GATE" start -- bash -c "$(owner "$d/p1" 0)")
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "success exit 0" test $? -eq 0
check "success state" test "$(field "$id" state)" = success
check "success cleanup ok" test "$(field "$id" cleanup)" = ok
check "success log has stdout+stderr" grep -q marker-err "$d/$id/log"
check "success log has stdout" grep -qx marker-out "$d/$id/log"
check "success container removed" test "$(containers "$id")" -eq 0
check "success network removed" test -z "$(docker network ls -q --filter "label=octipus-gate-run=$id")"
check "success volume removed" test -z "$(docker volume ls -q --filter "label=octipus-gate-run=$id")"
check "success grandchild killed" bash -c "! kill -0 $(cat "$d/p1") 2>/dev/null"

# Failure keeps the real exit code.
id=$("$GATE" start -- bash -c "$(owner "$d/p2" 3)")
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "failure exit 3" test $? -eq 3
check "failure state" test "$(field "$id" state)" = failed
"$GATE" wait "$id" 0 >/dev/null
check "repeated wait keeps exit 3" test $? -eq 3
"$GATE" stop "$id" >/dev/null
check "stop completed run keeps exit 3" test "$(field "$id" exit)" = 3
check "failure container removed" test "$(containers "$id")" -eq 0
check "failure grandchild killed" bash -c "! kill -0 $(cat "$d/p2") 2>/dev/null"

# Interrupted, with a concurrent run that must keep its container.
a=$("$GATE" start -- bash -c "$(owner "$d/pa" sleep)")
b=$("$GATE" start -- bash -c "$(owner "$d/pb" sleep)")
# The PID files are published only after container, network and volume setup.
# Concurrent full gates can keep Docker busy for more than 30 s. Do not start
# cancellation or sibling assertions until both owners have reached readiness.
deadline=$((SECONDS + WAIT_SECS))
while [ "$SECONDS" -lt "$deadline" ]; do
	[ -s "$d/pa" ] && [ -s "$d/pb" ] && break
	sleep 0.5
done
check "run A setup complete" test -s "$d/pa"
check "run B setup complete" test -s "$d/pb"
if [ ! -s "$d/pa" ] || [ ! -s "$d/pb" ]; then
	"$GATE" stop "$a" >/dev/null
	"$GATE" stop "$b" >/dev/null
	rm -rf "$OCTIPUS_GATE_RUNS_DIR"
	echo "$checks checks, $fails failure(s), $((SECONDS - started))s elapsed"
	exit 1
fi
"$GATE" wait "$a" 2 >/dev/null
check "running run waits with 124" test $? -eq 124
check "run A owns one container" test "$(containers "$a")" -eq 1
"$GATE" wait "$a" 0 >/dev/null
check "zero timeout returns 124" test $? -eq 124
"$GATE" wait "$a" -1 >/dev/null 2>&1
check "negative timeout rejected" test $? -eq 2
"$GATE" wait "$a" 0.1 >/dev/null 2>&1
check "fractional timeout rejected" test $? -eq 2
"$GATE" stop "$a" >/dev/null
check "interrupted state" test "$(field "$a" state)" = interrupted
check "interrupted exit 143" test "$(field "$a" exit)" = 143
check "interrupted container removed" test "$(containers "$a")" -eq 0
check "interrupted network removed" test -z "$(docker network ls -q --filter "label=octipus-gate-run=$a")"
check "interrupted volume removed" test -z "$(docker volume ls -q --filter "label=octipus-gate-run=$a")"
check "concurrent network untouched" test -n "$(docker network ls -q --filter "label=octipus-gate-run=$b")"
check "concurrent volume untouched" test -n "$(docker volume ls -q --filter "label=octipus-gate-run=$b")"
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
check "lost run network removed" test -z "$(docker network ls -q --filter "label=octipus-gate-run=$b")"
check "lost run volume removed" test -z "$(docker volume ls -q --filter "label=octipus-gate-run=$b")"
check "lost run grandchild killed" bash -c "! kill -0 $(cat "$d/pb") 2>/dev/null"
"$GATE" wait "$b" 0 >/dev/null
check "lost run preserves exit 137" test $? -eq 137

# Docker removal fails, then recovers: cleanup failure is reported apart
# from the command's exit code, and stop retries it on the completed run.
mkdir -p "$d/mockbin"
cat >"$d/mockbin/docker" <<EOF
#!/bin/sh
[ "\$1" = rm ] && [ -e "$d/refuse-rm" ] && { echo "mock: rm refused" >&2; exit 1; }
exec $(command -v docker) "\$@"
EOF
chmod +x "$d/mockbin/docker"
touch "$d/refuse-rm"
id=$(PATH="$d/mockbin:$PATH" "$GATE" start -- bash -c "$(owner "$d/p3" 5)")
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null 2>"$d/wait-err"
check "failed cleanup keeps command exit 5" test $? -eq 5
check "failed cleanup reported" test "$(field "$id" cleanup)" = failed
check "failed cleanup warns on wait" grep -q "cleanup of $id failed" "$d/wait-err"
check "failed cleanup logged" grep -q "mock: rm refused" "$d/$id/cleanup.log"
check "container left by failed cleanup" test "$(containers "$id")" -eq 1
"$GATE" stop "$id" >/dev/null
check "stop exits 1 while cleanup fails" test $? -eq 1
rm "$d/refuse-rm"
"$GATE" stop "$id" >/dev/null
check "stop retry succeeds" test $? -eq 0
check "retried cleanup ok" test "$(field "$id" cleanup)" = ok
check "retried cleanup removed container" test "$(containers "$id")" -eq 0
check "retry keeps state failed" test "$(field "$id" state)" = failed
"$GATE" wait "$id" 0 >/dev/null 2>&1
check "retry keeps exit 5" test $? -eq 5

# Temporary storage outlives the starter's own TMPDIR (35dd4387): the
# starter's scratch is removed right after start, as a managed shell does.
starter_tmp=$(mktemp -d)
id=$(TMPDIR=$starter_tmp "$GATE" start -- bash -c 'sleep 1; echo "$TMPDIR" >"$0/tmp-path"; mktemp >/dev/null && test "$TMP" = "$TMPDIR"' "$d")
rm -rf "$starter_tmp"
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "run tmp usable after starter tmp removed" test $? -eq 0
check "run tmp is the run's own" bash -c "basename \"\$(cat '$d/tmp-path')\" | grep -q '^ogr\\.'"
check "run tmp removed at the end" bash -c "! test -e \"\$(cat '$d/tmp-path')\""
a=$("$GATE" start -- sleep 600)
for _ in $(seq "$((WAIT_SECS * 5))"); do [ -s "$d/$a/tmpdir" ] && break; sleep 0.2; done
"$GATE" stop "$a" >/dev/null
check "stopped run tmp removed" bash -c "! test -e \"\$(cat '$d/$a/tmpdir')\""

# A run whose runs directory is deleted under it (a test's TempDir) still
# removes its temporary directory.
gone_runs=$(mktemp -d)
id=$(OCTIPUS_GATE_RUNS_DIR=$gone_runs "$GATE" start -- sleep 2)
for _ in $(seq "$((WAIT_SECS * 5))"); do [ -s "$gone_runs/$id/tmpdir" ] && break; sleep 0.2; done
gone_tmp=$(cat "$gone_runs/$id/tmpdir")
rm -rf "$gone_runs"
for _ in $(seq "$((WAIT_SECS * 2))"); do [ -e "$gone_tmp" ] || break; sleep 0.5; done
check "tmp removed after runs dir deleted" test ! -e "$gone_tmp"

# Argument boundaries survive the NUL-delimited command record.
id=$("$GATE" start -- printf '%s\n' 'with spaces' '' $'two\nlines' '$(false)')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "argument roundtrip exit" test $? -eq 0
printf '%s\n' 'with spaces' '' $'two\nlines' '$(false)' >"$d/expected"
check "argument roundtrip exact log" cmp -s "$d/expected" "$d/$id/log"

id=$("$GATE" start -- bash -c 'exit 255')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "maximum exit code preserved" test $? -eq 255

for invalid in '' '.' '..' '../outside' 'with spaces'; do
	"$GATE" status "$invalid" >/dev/null 2>&1
	check "invalid id [$invalid] rejected" test $? -eq 2
done
"$GATE" status missing-run >/dev/null 2>&1
check "unknown id rejected" test $? -eq 2

rm -rf "$OCTIPUS_GATE_RUNS_DIR"
echo "$checks checks, $fails failure(s), $((SECONDS - started))s elapsed"
[ "$fails" -eq 0 ]
