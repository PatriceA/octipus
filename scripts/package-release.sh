#!/usr/bin/env bash
# Packs one release archive for scripts/install.sh (.github/workflows/release.yml).
#
#   scripts/package-release.sh <target-triple> <bin-dir> <web-dist> <out-dir> <version>
#
# <bin-dir> holds the built `octipus` and `octipus-mcp`, <web-dist> the built
# web app. Writes <out-dir>/octipus-<triple>.tar.gz and its .sha256. The
# archive is the app directory (~/.octipus/app) minus .env: what the backend
# and bin/octi read at run time, as the runtime stage of rust/Dockerfile.
set -euo pipefail
[ $# = 5 ] || { sed -n 4p "$0" >&2; exit 2; }
triple=$1 bins=$2 web=$3 out=$4 version=$5
root=$(cd "$(dirname "$0")/.." && pwd)
[ -f "$web/index.html" ] || { echo "package-release: $web has no index.html" >&2; exit 1; }
pkg=$(mktemp -d)
trap 'rm -rf "$pkg"' EXIT
mkdir -p "$pkg/bin" "$pkg/web" "$pkg/rust/crates/octipus-db" "$pkg/scripts" "$out"
cp "$bins/octipus" "$bins/octipus-mcp" "$root/bin/octi" "$pkg/bin/"
cp -R "$web" "$pkg/web/dist"
cp -R "$root/rust/crates/octipus-db/migrations" "$pkg/rust/crates/octipus-db/"
cp -R "$root/personas" "$root/docs" "$pkg/"
cp "$root/scripts/install.sh" "$root/scripts/update.sh" "$root/scripts/install-desktop-deps.sh" "$pkg/scripts/"
printf '%s\n' "$version" > "$pkg/VERSION"
# The backend finds its install root (product docs, local model paths, app
# version) as the nearest package.json named "octipus" above its cwd.
printf '{"name":"octipus","version":"%s","private":true}\n' "${version#v}" > "$pkg/package.json"
asset="octipus-$triple.tar.gz"
tar -C "$pkg" -czf "$out/$asset" .
(cd "$out" && { sha256sum "$asset" 2>/dev/null || shasum -a 256 "$asset"; } > "$asset.sha256")
echo "$out/$asset"
