#!/usr/bin/env bash
# Run the Rust tests a change needs.
#
#   test.sh changed [ARGS...]   tests of the crates changed since origin/main,
#                               committed or not (default)
#   test.sh all [ARGS...]       every test, as CI runs them
#   test.sh FILTER [ARGS...]    a nextest filter: 'test(/^agent_tools::/)'
#
# ARGS go to nextest. It always builds the same crates and features and chooses
# only what runs: `-p CRATE` builds dependencies with other features, so
# switching between that and `--workspace` compiles over a hundred crates again.
#
# `changed` runs the changed crates only, not the crates that use them, and not
# what reads a file by path: CI runs everything on each push.
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

# Changed paths (from the repository's root) on stdin, a nextest filter on
# stdout: `all()` when a path can matter to every crate, nothing for no test.
filter_for() {
	local path dir out=()
	while IFS= read -r path; do
		case $path in
		# Test helpers, which other crates include.
		rust/*/tests/common/*) echo 'all()'; return ;;
		rust/crates/*/* | rust/bin/*/* | rust/plugins/*/*) ;;
		web/* | docs/* | *.md) continue ;;
		*) echo 'all()'; return ;;
		esac
		dir=$(cut -d/ -f2,3 <<<"$path")
		[ -f "$dir/Cargo.toml" ] || { echo 'all()'; return; } # a deleted crate
		out+=("package($(sed -n 's/^name = "\(.*\)"/\1/p' "$dir/Cargo.toml" | head -1))")
	done
	[ ${#out[@]} -eq 0 ] || printf '%s\n' "${out[@]}" | sort -u | paste -sd'|' - | sed 's/|/ | /g'
}

mode=${1:-changed}
[ $# -eq 0 ] || shift
case $mode in
_filter) filter_for; exit ;;
-h | --help) sed -n '2,15p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'; exit ;;
all) filter='all()' ;;
changed)
	base=$(git merge-base HEAD origin/main)
	filter=$({
		git -C .. diff --name-only --no-renames "$base"
		git -C .. ls-files --others --exclude-standard
	} | filter_for)
	[ -n "$filter" ] || { echo "No Rust test for these changes."; exit 0; }
	set -- --no-tests=pass "$@" # a crate may have none
	;;
*) filter=$mode ;;
esac

echo "Tests: $filter" >&2
target=${CARGO_TARGET_DIR:-target}
[[ $target == /* ]] || target=$PWD/$target
export OCTIPUS_TEST_LAUNCHER=$target/debug/octipus-egress-bridge
exec scripts/without-node.sh cargo nextest run --workspace \
	--features octipus/legacy-pglite-import --no-fail-fast -E "$filter" "$@"
