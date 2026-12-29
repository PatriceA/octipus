#!/usr/bin/env bash
# `octi update`: update a Git-checkout install of Octipus (scripts/install.sh)
# (a release-archive install reruns its scripts/install.sh instead)
# without Node.js (AGENTS.md D14): fast-forward, rebuild the Rust backend,
# install the binaries where install.sh put them, stop the backend, apply
# migrations and seeds, and start it again if it was running. On an embedded
# install left by the Node backend, `octipus migrate` first imports its PGlite
# DATA_DIR natively (verified, original kept as DATA_DIR.pglite-backup-<time>).
# Not a v0.1/v0.2 (Postgres 17) PGlite DATA_DIR: that import needs a backend
# built with `--features legacy-pglite-import` (then run with
# OCTIPUS_SKIP_BUILD=1); without it `migrate` stops after the backend was
# stopped (docs/INSTALLATION.md).
# This is also the upgrade from a running Node installation: the Node CLI's
# own `octi update` cannot build the Rust backend, and a Node checkout has no
# copy of this script yet, so fast-forward first and run it directly:
#   git -C ~/.octipus/app pull --ff-only && bash ~/.octipus/app/scripts/update.sh
# It stops the Node backend and its supervisor, imports the data, relinks octi
# and starts the Rust backend.
#
#   scripts/update.sh [--dry-run]     --dry-run prints the steps, changes nothing
#
# OCTIPUS_SKIP_BUILD=1 uses the binaries already in CARGO_TARGET_DIR (tests).
#
# The prebuilt web app is refreshed when OCTIPUS_WEB_DIST is set (re-run
# scripts/install.sh --skip-setup with it); otherwise web/dist is kept.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
dry=0
for arg in "$@"; do
  case "$arg" in
    --dry-run) dry=1 ;;
    *) echo 'Usage: octi update [--dry-run]' >&2; exit 2 ;;
  esac
done

fail() { echo "octi update: $*" >&2; exit 1; }
run() {
  echo "> $*"
  [ "$dry" = 1 ] || "$@" || fail "$1 failed (exit $?); update stopped."
}

if [ ! -d "$root/.git" ]; then
  # A release-archive install (scripts/install.sh) ships its installer: rerun
  # it to download the latest release over this one.
  [ -f "$root/scripts/install.sh" ] && [ -f "$root/VERSION" ] \
    || fail 'This installation is not a Git checkout. Update it with its original installer.'
  echo "> scripts/install.sh --skip-setup (release $(cat "$root/VERSION"))"
  [ "$dry" = 1 ] && { echo 'Preview only; no changes made.'; exit 0; }
  OCTIPUS_INSTALL_DIR="$root" exec bash "$root/scripts/install.sh" --skip-setup
fi
git=(git -C "$root")
branch=$("${git[@]}" symbolic-ref --quiet --short HEAD) || fail 'Checkout is on a detached HEAD.'
upstream=$("${git[@]}" rev-parse --abbrev-ref '@{upstream}' 2>/dev/null) || fail "Branch $branch has no upstream."
echo "Repository installation: $root"
echo "Updating $branch from $upstream."
if [ "$dry" = 0 ] && [ -n "$("${git[@]}" status --porcelain --untracked-files=no)" ]; then
  fail 'Checkout has local changes. Commit or stash them before updating.'
fi

bin_dir="${OCTIPUS_BIN_DIR:-$HOME/.local/bin}"
release="${CARGO_TARGET_DIR:-$root/rust/target}/release"
case "$release" in /*) ;; *) release="$root/rust/$release" ;; esac
octipus="$release/octipus"
# A running backend holds the embedded database: stop it before migrating.
was_running=0
pid=$(cat "$HOME/.octipus/backend.pid" 2>/dev/null || true)
if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then was_running=1; fi

run "${git[@]}" pull --ff-only
[ "${OCTIPUS_SKIP_BUILD:-}" = 1 ] || (cd "$root/rust" && run cargo build --release --locked --bin octipus --bin octipus-mcp)
cd "$root"
[ "$was_running" = 0 ] || run "$octipus" stop
# The copies install.sh placed on PATH; replaced by rename, never in place.
for b in octipus octipus-mcp; do
  if [ -f "$bin_dir/$b" ] && [ ! -L "$bin_dir/$b" ]; then
    run install -m 755 "$release/$b" "$bin_dir/$b.new"
    run mv -f "$bin_dir/$b.new" "$bin_dir/$b"
  fi
done
# A Node-era install linked octi to its built dist/octi (the Node CLI); the
# launcher is bin/octi now.
link=$(readlink "$bin_dir/octi" 2>/dev/null || true)
case "$link" in "$root"/bin/octi|'') ;; "$root"/*) run ln -sfn "$root/bin/octi" "$bin_dir/octi" ;; esac
run "$octipus" migrate
run "$octipus" seed
[ "$was_running" = 0 ] || run "$octipus" start

if [ "$dry" = 1 ]; then echo 'Preview only; no changes made.'
elif [ "$was_running" = 1 ]; then echo 'Update complete; the backend was restarted.'
else echo 'Update complete. Run octi start to start it.'
fi
