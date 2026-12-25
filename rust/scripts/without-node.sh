#!/usr/bin/env bash
# Run a command and fail if it, or anything it starts, calls Node (AGENTS.md
# D14). Stand-ins for Node's programs go first on PATH: each records its call
# and exits 127, so neither a test that ignores the failure nor one that skips
# without Node goes unnoticed. CI runs the Rust tests this way.
#
#   rust/scripts/without-node.sh cargo nextest run --workspace
#
# SHELL is /bin/sh: Octipus asks the login shell for its PATH, and a bash
# profile that loads nvm (as on GitHub's runners) calls Node by itself.
#
# Exits with the command's status, or 1 if it succeeded but Node was called.
set -euo pipefail
[ $# -gt 0 ] || { echo "Usage: $(basename "$0") <command> [args...]" >&2; exit 2; }

traps=$(mktemp -d)
trap 'rm -rf "$traps"' EXIT
mkdir "$traps/bin"
for name in node nodejs npm npx corepack pnpm yarn tsx bun deno; do
  cat >"$traps/bin/$name" <<SHIM
#!/bin/sh
echo "$name \$* (in \$PWD, from: \$(ps -o args= -p \$PPID | cut -c1-200))" >>'$traps/calls'
echo "$name is not available: the Rust backend and its tests run without Node" >&2
exit 127
SHIM
  chmod 755 "$traps/bin/$name"
done
chmod 755 "$traps" "$traps/bin"

status=0
SHELL=/bin/sh PATH="$traps/bin:$PATH" "$@" || status=$?
if [ -s "$traps/calls" ]; then
  echo "Node was called:" >&2
  sort "$traps/calls" | uniq -c >&2
  [ "$status" != 0 ] || status=1
fi
exit "$status"
