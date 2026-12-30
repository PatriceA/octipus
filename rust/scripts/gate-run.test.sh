#!/usr/bin/env bash
# Self-check for gate-run.sh: success, failure, interruption, a supervisor
# killed with SIGKILL, run-owned temporary storage, and two concurrent runs
# that must not touch each other's containers, a resource created during
# cleanup. Needs Docker with a locally present image ($IMAGE).
# Run: rust/scripts/gate-run.test.sh   (exit 0 = all checks passed)
#
# Fixture resources carry octipus-rust-test=1 and, when OCTIPUS_LANE_ID is
# set, octipus.lane=$OCTIPUS_LANE_ID. Every inner run id is appended to
# rust/target/gate-run-test/<start>.log, which outlives the temporary runs
# directory, so a cancelled self-test's resources stay attributable.
set -uo pipefail

GATE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/gate-run.sh"
IMAGE=${IMAGE:-pgvector/pgvector:pg18-trixie}
# Setup and Docker cleanup share this watchdog. Completion, not host speed,
# decides the lifecycle assertions; run this script in a managed background.
WAIT_SECS=${GATE_TEST_TIMEOUT:-600}
export OCTIPUS_GATE_RUNS_DIR
OCTIPUS_GATE_RUNS_DIR=$(mktemp -d)
LABELS="--label octipus-rust-test=1${OCTIPUS_LANE_ID:+ --label octipus.lane=$OCTIPUS_LANE_ID}"
IDLOG="$(dirname "$GATE")/../target/gate-run-test/$(date -u +%Y%m%dT%H%M%SZ)-$$.log"
mkdir -p "$(dirname "$IDLOG")" && : >"$IDLOG" || exit 2
echo "inner run ids: $IDLOG"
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
start() { # start CMD...: start a run, log its id durably, print it
	local id
	id=$("$GATE" start -- "$@") || return
	echo "$(date -u +%FT%TZ) $id runs_dir=$OCTIPUS_GATE_RUNS_DIR" >>"$IDLOG"
	echo "$id"
}
# Cancelled self-test: stop every inner run (its processes and resources).
# A failed stop keeps the runs directory: its cleanup records are what a
# later `stop` retries.
cancel() {
	local id failed=
	for id in $(awk '{ print $2 }' "$IDLOG"); do
		"$GATE" stop "$id" >/dev/null 2>&1 || failed="$failed $id"
	done
	docker network rm "gate-test-unrelated-$$" >/dev/null 2>&1
	if [ -z "$failed" ]; then
		rm -rf "$OCTIPUS_GATE_RUNS_DIR"
		echo "cancelled; inner runs stopped, ids in $IDLOG" >&2
	else
		echo "cancelled; cleanup failed for$failed, records kept; retry with:" \
			"OCTIPUS_GATE_RUNS_DIR=$OCTIPUS_GATE_RUNS_DIR $GATE stop <id>" >&2
	fi
	exit 130
}
trap cancel INT TERM HUP

# A command that owns a container and a grandchild in its own process group
# (as the interop tests' Node processes), then sleeps or exits.
owner() { # owner PIDFILE EXIT|sleep
	cat <<EOF
set -e
docker create $LABELS --name gate-test-\$OCTIPUS_GATE_RUN-\$\$ $IMAGE >/dev/null
docker network create $LABELS gate-test-\$OCTIPUS_GATE_RUN >/dev/null
docker volume create $LABELS gate-test-\$OCTIPUS_GATE_RUN >/dev/null
python3 -c 'import os,time; os.setpgid(0,0); time.sleep(600)' &
echo \$! > $1
echo marker-out; echo marker-err >&2
if [ "$2" = sleep ]; then sleep 600; else exit $2; fi
EOF
}

d=$OCTIPUS_GATE_RUNS_DIR

# Success.
id=$(start bash -c "$(owner "$d/p1" 0)")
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
id=$(start bash -c "$(owner "$d/p2" 3)")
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
a=$(start bash -c "$(owner "$d/pa" sleep)")
b=$(start bash -c "$(owner "$d/pb" sleep)")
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
if [ -n "${OCTIPUS_LANE_ID-}" ]; then
	check "fixture container carries lane + test labels" test "$(docker ps -aq --filter "label=octipus-gate-run=$a" \
		--filter label=octipus-rust-test=1 --filter "label=octipus.lane=$OCTIPUS_LANE_ID" | wc -l)" -eq 1
	for kind in network volume; do
		check "fixture $kind carries lane + test labels" test "$(docker "$kind" ls -q \
			--filter "label=octipus-gate-run=$a" --filter label=octipus-rust-test=1 \
			--filter "label=octipus.lane=$OCTIPUS_LANE_ID" | wc -l)" -eq 1
	done
fi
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
id=$(PATH="$d/mockbin:$PATH" start bash -c "$(owner "$d/p3" 5)")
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
id=$(TMPDIR=$starter_tmp start bash -c 'sleep 1; echo "$TMPDIR" >"$0/tmp-path"; mktemp >/dev/null && test "$TMP" = "$TMPDIR"' "$d")
rm -rf "$starter_tmp"
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "run tmp usable after starter tmp removed" test $? -eq 0
check "run tmp is the run's own" bash -c "basename \"\$(cat '$d/tmp-path')\" | grep -q '^ogr\\.'"
check "run tmp removed at the end" bash -c "! test -e \"\$(cat '$d/tmp-path')\""
a=$(start sleep 600)
for _ in $(seq "$((WAIT_SECS * 5))"); do [ -s "$d/$a/tmpdir" ] && break; sleep 0.2; done
"$GATE" stop "$a" >/dev/null
check "stopped run tmp removed" bash -c "! test -e \"\$(cat '$d/$a/tmpdir')\""

# A run whose runs directory is deleted under it (a test's TempDir) still
# removes its temporary directory.
gone_runs=$(mktemp -d)
# Not in $IDLOG: its runs directory is deleted on purpose (sleep 2 ends anyway).
id=$(OCTIPUS_GATE_RUNS_DIR=$gone_runs "$GATE" start -- sleep 2)
for _ in $(seq "$((WAIT_SECS * 5))"); do [ -s "$gone_runs/$id/tmpdir" ] && break; sleep 0.2; done
gone_tmp=$(cat "$gone_runs/$id/tmpdir")
rm -rf "$gone_runs"
for _ in $(seq "$((WAIT_SECS * 2))"); do [ -e "$gone_tmp" ] || break; sleep 0.5; done
check "tmp removed after runs dir deleted" test ! -e "$gone_tmp"

# A successful command does not imply successful cleanup when inventory
# cannot be read. Exercise every listing boundary, then retry after recovery.
mkdir -p "$d/listbin"
cat >"$d/listbin/docker" <<EOF
#!/bin/sh
if [ -e "$d/refuse-list" ]; then
	case "\$(cat "$d/refuse-list"):\$1 \${2-}" in
	container:ps\ -aq|network:network\ ls|volume:volume\ ls)
		echo 'mock: inventory unavailable' >&2; exit 42 ;;
	esac
fi
exec $(command -v docker) "\$@"
EOF
chmod +x "$d/listbin/docker"
for kind in container network volume; do
	echo "$kind" >"$d/refuse-list"
	id=$(PATH="$d/listbin:$PATH" start bash -c 'exit 0')
	"$GATE" wait "$id" "$WAIT_SECS" >/dev/null 2>"$d/list-err"
	check "$kind listing failure preserves exit 0" test $? -eq 0
	check "$kind listing failure records cleanup failed" test "$(field "$id" cleanup)" = failed
	check "$kind listing failure retains success state" test "$(field "$id" state)" = success
	check "$kind listing failure warns" grep -q "cleanup of $id failed" "$d/list-err"
	check "$kind listing failure logs cause" grep -q 'mock: inventory unavailable' "$d/$id/cleanup.log"
	"$GATE" stop "$id" >/dev/null
	check "$kind listing failure remains retryable" test $? -eq 1
	rm "$d/refuse-list"
	"$GATE" stop "$id" >/dev/null
	check "$kind listing recovery succeeds" test $? -eq 0
	check "$kind listing recovery records cleanup ok" test "$(field "$id" cleanup)" = ok
	check "$kind listing recovery preserves exit" test "$(field "$id" exit)" = 0
done

# The pass limit is conservative even when the last removal succeeds: a
# final empty scan is still required. One pass cannot establish quiescence.
# No resources are created here; this is the empty-inventory boundary.
id=$(GATE_CLEANUP_PASSES=1 start bash -c 'exit 7')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null 2>"$d/limit-err"
check "one-pass limit preserves command exit 7" test $? -eq 7
check "one-pass limit refuses cleanup ok" test "$(field "$id" cleanup)" = failed
check "one-pass limit warns" grep -q "cleanup of $id failed" "$d/limit-err"
"$GATE" stop "$id" >/dev/null
check "default pass limit permits retry" test $? -eq 0
check "pass-limit retry records cleanup ok" test "$(field "$id" cleanup)" = ok
check "pass-limit retry preserves failed state" test "$(field "$id" state)" = failed
check "pass-limit retry preserves command exit" test "$(field "$id" exit)" = 7

# A resource appearing during cleanup (a killed client's create completing
# in the daemon): the mock creates a run-labelled network right after the
# first cleanup scan lists networks. cleanup=ok must mean it is gone too,
# and a sibling run plus an unlabelled-by-run network must survive.
mkdir -p "$d/latebin"
cat >"$d/latebin/docker" <<EOF
#!/bin/sh
real=$(command -v docker)
if [ "\$1 \${2-}" = "network ls" ] && [ -e "$d/late-create" ]; then
	rm -f "$d/late-create"
	out=\$("\$real" "\$@") || exit
	"\$real" network create $LABELS --label "\${5#label=}" "gate-test-late-\${5##*=}" >/dev/null
	[ -z "\$out" ] || echo "\$out"
	exit 0
fi
exec "\$real" "\$@"
EOF
chmod +x "$d/latebin/docker"
docker network create $LABELS "gate-test-unrelated-$$" >/dev/null
s=$(start bash -c "$(owner "$d/ps" sleep)")
l=$(PATH="$d/latebin:$PATH" start bash -c "$(owner "$d/pl" sleep)")
for _ in $(seq 60); do [ -s "$d/ps" ] && [ -s "$d/pl" ] && break; sleep 0.5; done
touch "$d/late-create"
"$GATE" stop "$l" >/dev/null
check "late create stop exits 0" test $? -eq 0
check "late create was triggered" test ! -e "$d/late-create"
check "late create interrupted state" test "$(field "$l" state)" = interrupted
check "late create cleanup ok" test "$(field "$l" cleanup)" = ok
check "late network removed" test -z "$(docker network ls -q --filter "label=octipus-gate-run=$l")"
check "late run inventory empty" test "$(containers "$l")" -eq 0 -a -z "$(docker volume ls -q --filter "label=octipus-gate-run=$l")"
check "late network removed in a later pass" grep -q "^pass [2-9].*networks:" "$d/$l/cleanup.log"
check "sibling run untouched by late cleanup" test "$(containers "$s")" -eq 1 -a "$(field "$s" state)" = running
check "unrelated network untouched" test -n "$(docker network ls -q --filter "name=^gate-test-unrelated-$$\$")"
"$GATE" stop "$s" >/dev/null
check "sibling stopped cleanly" test "$(field "$s" cleanup)" = ok
docker network rm "gate-test-unrelated-$$" >/dev/null

# A create still in flight when the run is stopped (the subnet-probe case):
# the mock's `network create` takes 30s, longer than the kill plus the whole
# settle rescan (10 passes x 2s). The kill must not cut it off, and cleanup
# must wait for it on the create lock, then remove what it created. With a
# wait limit below the create's duration cleanup is `failed`, and stop
# retries it once the create has returned.
mkdir -p "$d/slowbin"
cat >"$d/slowbin/docker" <<EOF
#!/bin/sh
if [ "\$1 \${2-}" = "network create" ]; then
	touch "$d/slow-started"
	sleep 30
	$(command -v docker) "\$@"
	rc=\$?
	touch "$d/slow-done"
	exit \$rc
fi
exec $(command -v docker) "\$@"
EOF
chmod +x "$d/slowbin/docker"
slow_create="docker network create $LABELS gate-test-slow-\$OCTIPUS_GATE_RUN >/dev/null & sleep 600"
for limit in 120 1; do
	rm -f "$d/slow-started" "$d/slow-done"
	id=$(PATH="$d/slowbin:$PATH" GATE_CLEANUP_CREATE_WAIT=$limit start bash -c "$slow_create")
	for _ in $(seq 60); do [ -e "$d/slow-started" ] && break; sleep 0.5; done
	check "slow create started (wait $limit)" test -e "$d/slow-started"
	# stop's own retry of a failed cleanup uses the same limit.
	GATE_CLEANUP_CREATE_WAIT=$limit "$GATE" stop "$id" >/dev/null
	rc=$?
	if [ "$limit" = 120 ]; then
		check "in-flight create: stop exits 0" test "$rc" -eq 0
		check "in-flight create: cleanup ok" test "$(field "$id" cleanup)" = ok
		check "in-flight create: created network was removed" grep -q "networks:" "$d/$id/cleanup.log"
	else
		check "create past wait limit: stop exits 1" test "$rc" -eq 1
		check "create past wait limit: cleanup failed" test "$(field "$id" cleanup)" = failed
		check "create past wait limit: cause logged" grep -q "still in flight" "$d/$id/cleanup.log"
		for _ in $(seq 120); do [ -e "$d/slow-done" ] && break; sleep 0.5; done
		"$GATE" stop "$id" >/dev/null
		check "create past wait limit: stop retry exits 0" test $? -eq 0
		check "create past wait limit: retried cleanup ok" test "$(field "$id" cleanup)" = ok
	fi
	check "slow create ($limit) inventory empty" test -z "$(docker network ls -q --filter "label=octipus-gate-run=$id")"
	check "slow create ($limit) keeps interrupted state" test "$(field "$id" state)" = interrupted
done

# Cancelling the self-test keeps run records whose stop failed (retryable)
# and drops them only when every stop succeeded.
for g in false true; do
	fake=$(mktemp -d)
	printf 'x fake-id runs_dir=%s\n' "$fake" >"$d/fake-idlog"
	(GATE=$g; IDLOG="$d/fake-idlog"; OCTIPUS_GATE_RUNS_DIR=$fake; cancel) 2>"$d/cancel-err"
	check "cancel ($g stop) exits 130" test $? -eq 130
	if [ "$g" = false ]; then
		check "cancel keeps records after failed stop" test -d "$fake"
		check "cancel reports retry for failed run" grep -q "cleanup failed for fake-id" "$d/cancel-err"
		rm -rf "$fake"
	else
		check "cancel drops records after clean stops" test ! -e "$fake"
	fi
done

# A killed test that owned a Node/PublicNet-style fixture (KI #63): resources
# created with global docker options before the subcommand, a container
# bind-mounting the run's TMPDIR (a Node work dir), a network and a volume, a
# grandchild in its own process group (the Node peer), then the test process
# SIGKILLed (nextest's terminate-after): no Drop, no reaper. The run's
# cleanup still removes all of it, which needs the shim to have labelled them.
cat >"$d/killed.sh" <<EOF
set -e
n=gate-test-flags-\$OCTIPUS_GATE_RUN
mkdir "\$TMPDIR/work"
docker --log-level=error create $LABELS -v "\$TMPDIR/work:/work" --name "\$n" $IMAGE >/dev/null
docker --log-level error network create $LABELS "\$n" >/dev/null
docker -D volume create $LABELS "\$n" >/dev/null 2>&1
python3 -c 'import os,time; os.setpgid(0,0); time.sleep(600)' &
echo \$! >"$d/pk"
echo "\$TMPDIR" >"$d/pk-tmp"
kill -KILL \$\$
EOF
id=$(start bash "$d/killed.sh")
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "killed fixture keeps exit 137" test $? -eq 137
check "killed fixture cleanup ok" test "$(field "$id" cleanup)" = ok
for kind in container network volume; do
	check "killed fixture $kind (global options) removed" bash -c "! docker $kind inspect gate-test-flags-$id >/dev/null 2>&1"
done
check "killed fixture process group killed" bash -c "! kill -0 $(cat "$d/pk") 2>/dev/null"
check "killed fixture mounted work dir removed" bash -c "! test -e \"\$(cat '$d/pk-tmp')\""
# An unlabelled leftover (shim regression) is this test's own: remove it by name.
docker rm -f -v "gate-test-flags-$id" >/dev/null 2>&1
docker network rm "gate-test-flags-$id" >/dev/null 2>&1
docker volume rm -f "gate-test-flags-$id" >/dev/null 2>&1

# The shim passes global options through for any other subcommand.
id=$(start docker --log-level error version --format '{{.Client.Version}}')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "global options pass through" test $? -eq 0

# Argument boundaries survive the NUL-delimited command record.
id=$(start printf '%s\n' 'with spaces' '' $'two\nlines' '$(false)')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "argument roundtrip exit" test $? -eq 0
printf '%s\n' 'with spaces' '' $'two\nlines' '$(false)' >"$d/expected"
check "argument roundtrip exact log" cmp -s "$d/expected" "$d/$id/log"

id=$(start bash -c 'exit 255')
"$GATE" wait "$id" "$WAIT_SECS" >/dev/null
check "maximum exit code preserved" test $? -eq 255

for invalid in '' '.' '..' '../outside' 'with spaces'; do
	"$GATE" status "$invalid" >/dev/null 2>&1
	check "invalid id [$invalid] rejected" test $? -eq 2
done
"$GATE" status missing-run >/dev/null 2>&1
check "unknown id rejected" test $? -eq 2

# ID records remain useful after ephemeral run directories disappear.
check "durable id log exists" test -s "$IDLOG"
check "durable id log covers every run" test "$(wc -l <"$IDLOG")" -eq "$(find "$d" -mindepth 2 -maxdepth 2 -name supervisor.pid | wc -l)"
while read -r timestamp logged_id location; do
	check "durable record resolves $logged_id" test -f "$d/$logged_id/supervisor.pid"
	check "durable record names runs directory" test "$location" = "runs_dir=$d"
done <"$IDLOG"
rm -rf "$OCTIPUS_GATE_RUNS_DIR"
check "durable id log survives temporary cleanup" test -s "$IDLOG"
echo "$checks checks, $fails failure(s), $((SECONDS - started))s elapsed"
[ "$fails" -eq 0 ]
