#!/bin/sh
# Usage: scripts/detach.sh <out-dir> <command> [args...]
#
# Runs a long gate (e.g. `cargo nextest run --workspace --no-fail-fast`) in
# its own session, so a caller whose wait expires, or whose process group is
# killed, does not take it down. Output goes to <out-dir>/log; the command's
# real exit status is written to <out-dir>/exit only when it has finished
# (renamed into place, so a reader never sees a partial file); its pid is in
# <out-dir>/pid. Prints <out-dir> and returns at once.
#
# Collect later:  test -f <out-dir>/exit && cat <out-dir>/exit <out-dir>/log
set -eu
[ $# -ge 2 ] || { echo "usage: $0 <out-dir> <command> [args...]" >&2; exit 2; }
out=$1
shift
mkdir -p "$out"
rm -f "$out/exit" "$out/exit.tmp" "$out/pid"
# shellcheck disable=SC2016 # expanded by the inner shell
setsid sh -c 'o=$1; shift; echo $$ >"$o/pid"; "$@" >"$o/log" 2>&1 </dev/null; echo $? >"$o/exit.tmp"; mv "$o/exit.tmp" "$o/exit"' \
  detach "$out" "$@" </dev/null >/dev/null 2>&1 &
# Return only once the job runs in its own session (it writes pid after
# setsid): a caller killed right after we return must not take it along.
i=0
until [ -s "$out/pid" ]; do
  i=$((i + 1))
  [ $i -le 100 ] || { echo "$0: job did not start within 10 s" >&2; exit 1; }
  sleep 0.1
done
echo "$out"
