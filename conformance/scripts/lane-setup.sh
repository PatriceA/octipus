#!/usr/bin/env bash
# Make a fresh worktree (a parallel plan-item lane, AGENTS.md) ready to record:
# conformance/ and mcp-server/ dependencies, and the mcp-server build Node's
# `mcp` capability probe checks at boot (without it every recording's
# `capabilities` digest drifts, docs/handoffs/c3815e7e.md). Idempotent: each
# step runs only when its output is missing or incomplete: an install counts
# as done only once npm wrote its hidden lockfile (node_modules/.package-lock.json,
# written after packages and scripts finish), a build only once this script
# marked dist/ complete, so a failed or killed step is redone. Runs as the pre-hook of the
# recording scripts in conformance/package.json, or by hand from any cwd.
#
# --own-root: install missing root dependencies or replace a symlinked root
# node_modules (lanes start with one pointing at the shared checkout) with a
# private `npm ci`, so a dependency
# change in the shared checkout cannot pull tsx/vitest away mid-gate
# (docs/handoffs/a53b156f.md). Only the link is removed, never its target.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)

step() { echo "lane-setup: $*" >&2; }

if [[ "${1:-}" == "--own-root" ]]; then
  if [[ -L "$repo/node_modules" ]]; then
    step "removing shared node_modules link before a private install"
    rm "$repo/node_modules"
  fi
  if [[ ! -f "$repo/node_modules/.package-lock.json" ]]; then
    step "npm ci in root/"
    (cd "$repo" && npm ci)
  fi
fi

for pkg in conformance mcp-server; do
  if [[ ! -f "$repo/$pkg/node_modules/.package-lock.json" ]]; then
    step "npm ci in $pkg/"
    (cd "$repo/$pkg" && npm ci --ignore-scripts)
  fi
done

dist="$repo/mcp-server/dist"
if [[ ! -f "$dist/index.js" || ! -f "$dist/.lane-setup-complete" ]]; then
  step "building mcp-server/dist"
  rm -rf "$dist"
  (cd "$repo/mcp-server" && npm run build)
  touch "$dist/.lane-setup-complete"
fi
