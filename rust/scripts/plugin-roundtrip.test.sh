#!/usr/bin/env bash
# A failed temporary-directory allocation must stop before any plugin write.
# Exercise a copy with stub executables; even a regression cannot write /rt-hello.
set -eu
source_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$(mktemp -d) || exit 2
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/scripts" "$work/target/debug" "$work/bin"
cp "$source_dir/plugin-roundtrip.sh" "$work/scripts/plugin-roundtrip.sh"
cat > "$work/bin/cargo" <<'SH'
#!/bin/sh
exit 0
SH
cat > "$work/bin/mktemp" <<'SH'
#!/bin/sh
echo 'injected mktemp failure' >&2
exit 42
SH
cat > "$work/target/debug/octipus" <<'SH'
#!/bin/sh
: > "$QA_C6_CALLED"
exit 27
SH
chmod +x "$work/bin/cargo" "$work/bin/mktemp" "$work/target/debug/octipus"
set +e
PATH="$work/bin:$PATH" QA_C6_CALLED="$work/cli-called" \
  bash "$work/scripts/plugin-roundtrip.sh" > "$work/log" 2>&1
code=$?
set -e
if [ "$code" -ne 2 ]; then
  cat "$work/log"
  echo "FAIL: temporary-directory failure returned $code, expected 2" >&2
  exit 1
fi
if [ -e "$work/cli-called" ]; then
  echo 'FAIL: plugin CLI ran after temporary-directory failure' >&2
  exit 1
fi
echo 'PASS: mktemp failure exits 2 before invoking plugin CLI'
