#!/usr/bin/env bash
# KI #71 recurrence check: run the gate checks that failed only under load
# (walker capacity waits, memory access rows, Docker deadlines, the browser
# redirect fixture and its network-change retry) COUNT times, default 10.
# Each iteration runs them side by side. Run it detached from rust/:
#   scripts/gate-run.sh start -- scripts/ki71-stress.sh [COUNT]
set -euo pipefail
cd "$(dirname "$0")/.."
exec cargo nextest run --workspace --no-fail-fast --stress-count "${1:-10}" -E '
  (binary(pipeline_lanes) & test(=capacity_waits_spend_nothing_and_keep_a_slot_free))
| (binary(memory_parity) & test(=rust_recalls_like_the_recorded_fixture))
| (binary(docker_parity) & test(=docker_runs_past_their_deadline_are_terminated))
| (binary(browser_parity) & (test(=rust_matches_the_recorded_fixture) | test(=only_network_change_differences_are_retried)))'
