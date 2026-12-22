#!/usr/bin/env bash
# CI-like round trip of the Rust plugin CLI (item f55a8a71):
#   octipus plugin new -> validate -> pack -> test
# on a fresh plugin from the cargo-generate template, plus pack -> re-pack
# byte equality. Run from rust/; prints each step's exit code and exits
# non-zero on the first failure. Needs the wasm32-wasip2 target.
set -u
cd "$(dirname "$0")/.."
cargo build -q -p octipus --bin octipus || exit 2
bin="$PWD/target/debug/octipus"
work="$(mktemp -d)" || exit 2
trap 'rm -rf "$work"' EXIT
fail=0
step() {
  local name="$1"; shift
  "$@"; local code=$?
  echo "step $name: exit $code"
  [ "$code" -eq 0 ] || fail=1
  return "$code"
}
step new "$bin" plugin new rt-hello --dir "$work/rt-hello" || exit 1
step validate "$bin" plugin validate "$work/rt-hello" || exit 1
step pack "$bin" plugin pack "$work/rt-hello" --out "$work/a.tgz" --target-dir "$work/t1" || exit 1
step repack "$bin" plugin pack "$work/rt-hello" --out "$work/b.tgz" --target-dir "$work/t2" || exit 1
step reproducible cmp "$work/a.tgz" "$work/b.tgz" || exit 1
step test "$bin" plugin test "$work/rt-hello" --target-dir "$work/t1" || exit 1
# Check both shipped ports, not only the generated hello component. Separate
# target directories force clean builds; compare components and packed output.
for plugin in reader research; do
  step "$plugin-pack" "$bin" plugin pack "plugins/$plugin" --out "$work/$plugin-a.tgz" --target-dir "$work/$plugin-a" || exit 1
  step "$plugin-repack" "$bin" plugin pack "plugins/$plugin" --out "$work/$plugin-b.tgz" --target-dir "$work/$plugin-b" || exit 1
  step "$plugin-component-reproducible" cmp "$work/$plugin-a/wasm32-wasip2/release/$plugin.wasm" "$work/$plugin-b/wasm32-wasip2/release/$plugin.wasm" || exit 1
  step "$plugin-package-reproducible" cmp "$work/$plugin-a.tgz" "$work/$plugin-b.tgz" || exit 1
done
# A broken manifest must fail validate with exit 1.
sed -i 's/"version": "0.1.0"/"version": "one"/' "$work/rt-hello/octipus-plugin.json"
"$bin" plugin validate "$work/rt-hello"; code=$?
echo "step validate-broken: exit $code (expected 1)"
[ "$code" -eq 1 ] || fail=1
exit "$fail"
