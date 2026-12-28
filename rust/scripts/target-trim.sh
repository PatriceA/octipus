#!/usr/bin/env bash
# Delete rust/target/debug (dev + test builds) once rust/target exceeds
# TARGET_TRIM_GB (default 40). Cargo never removes stale artifacts itself.
# ponytail: all-or-nothing; cargo-sweep keeps the warm cache if full rebuilds hurt.
set -euo pipefail
cd "$(dirname "$0")/.."
limit=${TARGET_TRIM_GB:-40}
[ -d target ] || exit 0
size() { echo $(( $(du -sk target | cut -f1) / 1048576 )); }
before=$(size)
if [ "$before" -le "$limit" ]; then
  echo "rust/target: ${before} GB (limit ${limit} GB), nothing to trim"
  exit 0
fi
cargo clean --profile dev
echo "rust/target: ${before} GB -> $(size) GB (removed target/debug)"
