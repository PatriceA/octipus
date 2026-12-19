#!/usr/bin/env bash
# Durable Rust gate runner.
#
# A foreground runner that kills its command at a time limit (exit 137,
# SIGKILL) loses the gate's exit status and leaves test-owned Postgres
# containers and Node process groups behind, because no Drop or trap runs.
# This script runs the gate detached in its own session instead:
#
#   gate-run.sh start [-- CMD...]   start detached, print the run id
#   gate-run.sh wait ID [SECONDS]   block until done (exit = the run's exit
#                                   code), 124 if still running at SECONDS,
#                                   125 if the supervisor died unrecorded
#   gate-run.sh status ID           print state, exit code and log path
#   gate-run.sh stop ID             interrupt: kill the run's processes and
#                                   remove its containers, record the state;
#                                   on a completed run, retry failed cleanup
#                                   (exit 1 while cleanup still fails)
#   gate-run.sh run [-- CMD...]     start + wait, for a terminal without limits
#
# CMD defaults to `cargo nextest run --workspace --no-fail-fast` (D11) and
# runs in the caller's working directory. Everything lands in
# rust/target/gate-runs/<id>/ (ignored, per worktree): `log` (stdout+stderr),
# `state` (success|failed|interrupted|lost), `exit` (the command's code),
# `cleanup` (ok|failed, kept apart from `exit`), `cleanup.log`.
#
# Resource ownership: the run's PATH starts with a `docker` shim that adds
# the label octipus-gate-run=<id> to every container, network and volume it
# creates. Cleanup removes only resources with this run's label, and kills
# only processes in this run's session (process groups a test creates stay
# in the session), so concurrent runs never touch each other's resources.
#
# Temporary storage: the caller's TMPDIR may be removed when the caller
# exits (a managed shell's private scratch is), long before the run ends.
# The supervisor creates a short private directory under
# $OCTIPUS_GATE_TMP_ROOT (default /tmp: outside any Git repository and short
# enough for Chromium's socket paths), hands it to the command as
# TMPDIR/TMP/TEMP and removes only that directory when the run ends.
set -uo pipefail

RUST_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
RUNS_DIR=${OCTIPUS_GATE_RUNS_DIR:-$RUST_DIR/target/gate-runs}
SELF="$RUST_DIR/scripts/gate-run.sh"
LABEL_KEY=octipus-gate-run

die() { echo "gate-run: $*" >&2; exit 2; }

run_dir() {
	[[ ${1-} =~ ^[A-Za-z0-9._-]+$ ]] || die "invalid run id '${1-}'"
	[[ $1 != . && $1 != .. ]] || die "invalid run id '$1'"
	[ -d "$RUNS_DIR/$1" ] || die "unknown run id '$1' (in $RUNS_DIR)"
	echo "$RUNS_DIR/$1"
}

# Atomic so a reader never sees a half-written file.
put() { printf '%s\n' "$2" >"$1.tmp" && mv -f "$1.tmp" "$1"; }

supervisor_alive() {
	local pid
	pid=$(cat "$1/supervisor.pid" 2>/dev/null) || return 1
	# Guard against pid reuse: the process must still be our supervisor.
	tr '\0' ' ' 2>/dev/null <"/proc/$pid/cmdline" | grep -q "_supervise $(basename "$1")"
}

# Live processes of session $1, the session leader (supervisor) excluded.
session_pids() {
	local p
	for p in $(ps -eo pid=,sid= | awk -v s="$1" '$2 == s && $1 != s { print $1 }'); do
		# ps/awk above were in the caller's session and are gone by now.
		kill -0 "$p" 2>/dev/null && echo "$p"
	done
}

kill_session() {
	local sid=$1 pids i
	pids=$(session_pids "$sid")
	[ -z "$pids" ] && return 0
	# shellcheck disable=SC2086
	kill -TERM $pids 2>/dev/null
	for i in $(seq 20); do
		sleep 0.5
		pids=$(session_pids "$sid")
		[ -z "$pids" ] && return 0
	done
	# shellcheck disable=SC2086
	kill -KILL $pids 2>/dev/null
	return 0
}

# Removes this run's labelled resources. Every docker failure is logged and
# recorded: `cleanup` holds ok|failed, separate from the command's `exit`,
# and `stop` retries a failed cleanup on a completed run.
#
# A create whose docker client was killed can still complete in the daemon
# after a scan (seen: an interrupted run's subnet-probe network appeared
# after cleanup=ok). The shim therefore runs every create in its own session
# (the kill does not reach it) holding a shared lock on creates.lock, and
# cleanup takes that lock exclusively for the whole scan: it scans only once
# every create has returned, and no create can start while it scans. If a
# create has not returned after GATE_CLEANUP_CREATE_WAIT seconds, cleanup is
# `failed` and `stop` retries it. The rescan until a pass finds nothing
# GATE_CLEANUP_SETTLE seconds after the previous one stays as a second net.
cleanup_docker() {
	local dir=$1 docker filter ids kind found=0 pass rc=1
	local settle=${GATE_CLEANUP_SETTLE:-2} passes=${GATE_CLEANUP_PASSES:-10}
	local create_wait=${GATE_CLEANUP_CREATE_WAIT:-120}
	docker=$(cat "$dir/docker-path" 2>/dev/null)
	if [ -z "$docker" ]; then
		rc=0
	else
		filter="label=$LABEL_KEY=$(basename "$dir")"
		{
			if ! flock -x -w "$create_wait" 9; then
				echo "docker creates still in flight after ${create_wait}s"
				passes=0
			fi
			for pass in $(seq "$passes"); do
				found=0
				for kind in container network volume; do
					case $kind in
					container) ids=$("$docker" ps -aq --filter "$filter") ;;
					*) ids=$("$docker" "$kind" ls -q --filter "$filter") ;;
					esac || { echo "pass $pass: listing ${kind}s failed"; break 2; }
					[ -z "$ids" ] && continue
					found=1
					# shellcheck disable=SC2086
					echo "pass $pass ${kind}s: $(echo $ids)"
					# shellcheck disable=SC2086
					case $kind in
					container) "$docker" rm -f -v $ids ;;
					network) "$docker" network rm $ids ;;
					volume) "$docker" volume rm -f $ids ;;
					esac >/dev/null || break 2 # removal error: no race, stop retries it
				done
				[ "$found" -eq 0 ] && [ "$pass" -gt 1 ] && { rc=0; break; }
				sleep "$settle"
			done
			[ "${found:-0}" -eq 1 ] && [ "$pass" -eq "$passes" ] && echo "resources kept appearing for $passes passes"
			[ "$rc" -eq 0 ] || echo "cleanup failed; retry with: gate-run.sh stop $(basename "$dir")"
		} >>"$dir/cleanup.log" 2>&1 9>>"$dir/creates.lock"
	fi
	if [ "$rc" -eq 0 ]; then put "$dir/cleanup" ok; else put "$dir/cleanup" failed; fi
	return "$rc"
}

# Removes the run's own temporary directory: $2 when the supervisor passes
# it (its run directory may be gone, e.g. a test's deleted runs dir), else
# the path recorded at supervisor start.
remove_tmp() {
	local tmp=${2-}
	[ -n "$tmp" ] || tmp=$(cat "$1/tmpdir" 2>/dev/null) || return 0
	[[ $(basename "$tmp") == ogr.* ]] && rm -rf -- "$tmp"
	return 0
}

finish() {
	remove_tmp "$1" "${4-}"
	put "$1/state" "$2"
	put "$1/exit" "$3" # written last: its presence means "done"
}

write_shim() {
	mkdir -p "$1/bin"
	cat >"$1/bin/docker" <<'EOF'
#!/usr/bin/env bash
# Written by rust/scripts/gate-run.sh: labels what this gate run creates.
# Global options before the subcommand (docker --context x run,
# docker -H unix:///… network create) are skipped to find it and passed on.
l="octipus-gate-run=$OCTIPUS_GATE_RUN"
d=$OCTIPUS_GATE_REAL_DOCKER
g=()
while [ $# -gt 0 ]; do
	case $1 in
	-c | --context | -H | --host | -l | --log-level | --config | --tlscacert | --tlscert | --tlskey)
		[ $# -ge 2 ] || break
		g+=("$1" "$2")
		shift 2
		;;
	-?*) g+=("$1"); shift ;;
	*) break ;;
	esac
done
run=
case "${1-} ${2-}" in
"run "* | "create "*)
	c=$1
	shift
	set -- "$c" --label "$l" "$@"
	[ "$c" = run ] && run=1
	;;
"container run" | "container create" | "network create" | "volume create")
	a=$1 b=$2
	shift 2
	set -- "$a" "$b" --label "$l" "$@"
	[ "$b" = run ] && run=1
	;;
*) exec "$d" "${g[@]}" "$@" ;;
esac
# A create runs in its own session holding a shared lock that gate-run.sh's
# cleanup takes exclusively: the run's kill cannot cut it off half-way, and
# cleanup scans only after it returned. A foreground `run` stays killable.
# ponytail: detach is any -d/--detach or short-flag cluster with d, also
# after the image; parse flags properly if a command argument ever trips it.
if [ -n "$run" ]; then
	detached=
	for x; do case $x in --detach | --detach=true | -[!-]*d*) detached=1 ;; esac; done
	[ -n "$detached" ] || exec "$d" "${g[@]}" "$@"
fi
exec 9>>"$(dirname "$0")/../creates.lock"
flock -s 9
exec setsid -w "$d" "${g[@]}" "$@"
EOF
	chmod +x "$1/bin/docker"
}

cmd_supervise() {
	local id=$1 dir="$RUNS_DIR/$1" argv=() a docker tmp child code signal=
	echo $$ >"$dir/supervisor.pid"
	while IFS= read -r -d '' a; do argv+=("$a"); done <"$dir/argv"
	tmp=$(mktemp -d "${OCTIPUS_GATE_TMP_ROOT:-/tmp}/ogr.XXXXXX") || { finish "$dir" failed 2; exit 2; }
	echo "$tmp" >"$dir/tmpdir"
	docker=$(command -v docker || true)
	echo "$docker" >"$dir/docker-path"
	[ -n "$docker" ] && write_shim "$dir"
	trap 'signal=${signal:-INT}' INT
	trap 'signal=${signal:-TERM}' TERM
	trap 'signal=${signal:-HUP}' HUP
	(
		cd "$(cat "$dir/cwd")" || exit 2
		export OCTIPUS_GATE_RUN="$id" OCTIPUS_GATE_REAL_DOCKER="$docker" TMPDIR="$tmp" TMP="$tmp" TEMP="$tmp"
		[ -n "$docker" ] && export PATH="$dir/bin:$PATH"
		exec "${argv[@]}"
	) >>"$dir/log" 2>&1 </dev/null &
	child=$!
	wait "$child"
	code=$?
	# A trapped signal makes `wait` return while the command still runs.
	if kill -0 "$child" 2>/dev/null; then
		echo "gate-run: interrupted by SIG${signal:-TERM}, stopping run $id" >>"$dir/log"
		kill_session $$
		wait "$child" 2>/dev/null
		cleanup_docker "$dir"
		case $signal in INT) code=130 ;; HUP) code=129 ;; *) code=143 ;; esac
		finish "$dir" interrupted "$code" "$tmp"
		exit "$code"
	fi
	# Normal end: the command may still have left processes (a test's own
	# process group) or containers (a test killed by nextest's timeout).
	kill_session $$
	cleanup_docker "$dir"
	if [ "$code" -eq 0 ]; then finish "$dir" success 0 "$tmp"; else finish "$dir" failed "$code" "$tmp"; fi
	exit "$code"
}

cmd_start() {
	[ "${1-}" = "--" ] && shift
	[ "$#" -gt 0 ] || set -- cargo nextest run --workspace --no-fail-fast
	local id dir i
	id="$(date -u +%Y%m%dT%H%M%SZ)-$$-$RANDOM"
	dir="$RUNS_DIR/$id"
	mkdir -p "$dir" || die "cannot create $dir"
	printf '%s\0' "$@" >"$dir/argv"
	printf '%q ' "$@" >"$dir/cmd"
	pwd >"$dir/cwd"
	: >"$dir/log"
	# New session: survives the caller being killed, and its sid names
	# every process the run owns.
	setsid -f "$SELF" _supervise "$id" </dev/null >>"$dir/log" 2>&1 || die "setsid failed"
	for i in $(seq 100); do
		[ -s "$dir/supervisor.pid" ] && break
		sleep 0.1
	done
	[ -s "$dir/supervisor.pid" ] || die "supervisor for $id did not start, see $dir/log"
	echo "$id"
}

cmd_status() {
	local dir
	dir=$(run_dir "${1-}") || exit 2
	if [ -f "$dir/exit" ]; then
		echo "state=$(cat "$dir/state") exit=$(cat "$dir/exit") cleanup=$(cat "$dir/cleanup" 2>/dev/null || echo unknown) log=$dir/log"
	elif supervisor_alive "$dir"; then
		echo "state=running log=$dir/log"
	else
		echo "state=lost log=$dir/log (supervisor gone without a result; run 'stop' to clean up)"
	fi
}

cmd_wait() {
	local dir deadline
	dir=$(run_dir "${1-}") || exit 2
	[ -z "${2-}" ] || [[ $2 =~ ^[0-9]+$ ]] || die "timeout must be whole seconds"
	deadline=$((SECONDS + ${2:-0}))
	while [ ! -f "$dir/exit" ]; do
		if ! supervisor_alive "$dir"; then
			# Supervisor may have just finished; re-check before declaring loss.
			sleep 0.2
			[ -f "$dir/exit" ] && break
			cmd_status "$1"
			return 125
		fi
		if [ -n "${2-}" ] && [ "$SECONDS" -ge "$deadline" ]; then
			cmd_status "$1"
			return 124
		fi
		sleep 1
	done
	cmd_status "$1"
	cleanup_ok "$dir" || echo "gate-run: cleanup of $1 failed, see $dir/cleanup.log; retry with stop" >&2
	return "$(cat "$dir/exit")"
}

cleanup_ok() { [ "$(cat "$1/cleanup" 2>/dev/null)" = ok ]; }

cmd_stop() {
	local dir pid i
	dir=$(run_dir "${1-}") || exit 2
	if [ ! -f "$dir/exit" ] && supervisor_alive "$dir"; then
		kill -TERM "$(cat "$dir/supervisor.pid")" 2>/dev/null
		# Wait while the supervisor still works (kill + settling cleanup can
		# exceed a minute on a loaded host); only a dead or hung one is lost.
		for i in $(seq 1200); do
			[ -f "$dir/exit" ] && break
			supervisor_alive "$dir" || { sleep 0.2; break; }
			sleep 0.5
		done
	fi
	if [ ! -f "$dir/exit" ]; then
		# Supervisor was killed itself: its session id still names the run.
		pid=$(cat "$dir/supervisor.pid" 2>/dev/null)
		[ -n "$pid" ] && kill_session "$pid"
		cleanup_docker "$dir"
		echo "gate-run: supervisor gone, cleaned up by stop" >>"$dir/log"
		finish "$dir" lost 137
	elif ! cleanup_ok "$dir"; then
		# Completed run whose cleanup failed: retry docker removal only. Its
		# processes were killed before `exit` was written, and the dead
		# supervisor's pid may name someone else's session by now.
		cleanup_docker "$dir" && echo "gate-run: cleanup retried by stop" >>"$dir/log"
	fi
	cmd_status "$1"
	cleanup_ok "$dir"
}

case "${1-}" in
start) shift; cmd_start "$@" ;;
wait) shift; cmd_wait "$@" ;;
status) shift; cmd_status "$@" ;;
stop) shift; cmd_stop "$@" ;;
run) shift; id=$(cmd_start "$@") || exit 2; echo "$id"; cmd_wait "$id" ;;
_supervise) shift; cmd_supervise "$1" ;;
*) sed -n '2,35p' "$SELF" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac
