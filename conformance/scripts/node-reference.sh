#!/usr/bin/env bash
# Materialise the frozen Node reference the conformance harness and the Rust
# parity tests run against: a detached git worktree of the last commit that
# carried the full Node backend (src/, mcp-server/, scripts/md-loader.mjs, the
# root package.json), with node_modules provided and mcp-server/dist built.
# Node is not part of the product tree after the cutover (6b, AGENTS.md D14);
# it exists only here, as a test reference, and is never shipped.
#
#   OCTIPUS_NODE_REFERENCE      location (default: conformance/node-reference, gitignored)
#   OCTIPUS_NODE_REFERENCE_REF  commit to check out (default: PINNED below)
#
# Idempotent: the worktree is (re)checked out only when missing or at another
# commit; an install counts as done only once npm wrote its hidden lockfile
# (node_modules/.package-lock.json), the build only once this script marked
# dist/ complete, so a failed or killed step is redone. node_modules is a link
# to the shared install of the checkout this repo's own node_modules points at
# when that checkout's package-lock.json equals the reference's, else a private
# `npm ci --ignore-scripts`. Prints the reference path on stdout.
set -euo pipefail

PINNED=1375058221fc9d4b766ced6450cf7d1bac20226f

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
default="$repo/conformance/node-reference"
ref=${OCTIPUS_NODE_REFERENCE:-$default}
reference_commit=${OCTIPUS_NODE_REFERENCE_REF:-$PINNED}

# The cutover was squash-merged, so the pinned commit is outside main's history.
if [[ "$reference_commit" == "$PINNED" ]] && ! git -C "$repo" cat-file -e "$PINNED^{commit}" 2>/dev/null; then
  git -C "$repo" fetch --no-tags origin "$PINNED" >&2
fi
commit=$(git -C "$repo" rev-parse --verify "$reference_commit^{commit}")

step() { echo "node-reference: $*" >&2; }

# One setup at a time per checkout (npm pre-hooks may run side by side).
exec 9>"$(git -C "$repo" rev-parse --absolute-git-dir)/node-reference.lock"
flock 9

if [[ ! -e "$ref/.git" ]]; then
  step "adding worktree $ref at $commit"
  git -C "$repo" worktree prune
  rm -rf "$ref"
  git -C "$repo" worktree add --detach "$ref" "$commit" >&2
elif [[ $(git -C "$ref" rev-parse HEAD) != "$commit" ]]; then
  step "moving $ref to $commit"
  git -C "$ref" checkout --force --detach "$commit" >&2
  rm -rf "$ref/mcp-server/dist"
fi

# Conformance sources import the reference statically by its default path.
if [[ "$ref" != "$default" && ! -e "$default" ]]; then
  ln -s "$ref" "$default"
fi

# deps [dir relative to the reference]
deps() {
  local dir="$ref${1:+/$1}" shared
  [[ -f "$dir/node_modules/.package-lock.json" ]] && return 0
  shared=$(readlink -f "$repo/node_modules" 2>/dev/null || true)
  shared=${shared%/node_modules}${1:+/$1}
  if [[ -f "$shared/node_modules/.package-lock.json" ]] && cmp -s "$shared/package-lock.json" "$dir/package-lock.json"; then
    step "linking ${1:-.}/node_modules to $shared/node_modules"
    rm -rf "$dir/node_modules"
    ln -s "$shared/node_modules" "$dir/node_modules"
  else
    step "npm ci in reference ${1:-.}/"
    [[ -L "$dir/node_modules" ]] && rm "$dir/node_modules"
    (cd "$dir" && npm ci --ignore-scripts >&2)
  fi
}
deps
deps mcp-server

dist="$ref/mcp-server/dist"
if [[ ! -f "$dist/index.js" || ! -f "$dist/.lane-setup-complete" ]]; then
  step "building reference mcp-server/dist"
  rm -rf "$dist"
  (cd "$ref/mcp-server" && npm run build >&2)
  touch "$dist/.lane-setup-complete"
fi

echo "$ref"
