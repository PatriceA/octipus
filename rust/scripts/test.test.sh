#!/usr/bin/env bash
# Which tests scripts/test.sh chooses for which changed files.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")"
check() {
	local want=$1 got
	shift
	got=$(printf '%s\n' "$@" | ./test.sh _filter)
	[ "$got" = "$want" ] || { printf 'for %s\n  want %s\n  got  %s\n' "$*" "$want" "$got" >&2; exit 1; }
}
check '' web/src/app.tsx docs/TESTING.md README.md
check 'package(octipus-api)' rust/crates/octipus-api/src/lib.rs rust/crates/octipus-api/src/turn_tools.rs web/a.ts
check 'package(octipus-db)' rust/crates/octipus-db/migrations/meta/_journal.json
check 'package(octipus)' rust/bin/octipus/src/main.rs
check 'package(octipus-agent) | package(octipus-api)' \
	rust/crates/octipus-api/tests/agent_tools/steering.rs rust/crates/octipus-agent/src/runner.rs
check 'package(octipus-plugins)' rust/crates/octipus-plugins/fixtures/greeter/src/lib.rs
check 'all()' rust/crates/octipus-models/tests/common/fake_provider.rs
check 'all()' rust/scripts/gate-run.sh
check 'all()' rust/Cargo.lock
check 'all()' rust/crates/octipus-db/tests/common/shared.rs rust/crates/octipus-api/src/lib.rs
check 'all()' rust/crates/no-such-crate/src/lib.rs
check 'all()' contract/openapi.json
echo ok
