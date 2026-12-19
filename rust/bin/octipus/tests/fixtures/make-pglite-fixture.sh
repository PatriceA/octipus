#!/usr/bin/env bash
# Regenerate tests/fixtures/pglite_data.tar.xz, the PGlite directory the
# `import-pglite` test (tests/embedded.rs) converts: what Node's embedded mode
# leaves (scripts/migrate.ts of the frozen Node reference) plus the rows of
# pglite_rows.sql. Dev-time only: the test itself never runs Node (D14).
#
# The one recycled WAL segment past the shutdown checkpoint is left out (the
# server recreates it); it is old WAL a clean start never reads, and would
# double the archive.
#
#   rust/bin/octipus/tests/fixtures/make-pglite-fixture.sh
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo=$(cd "$here/../../../../.." && pwd)
ref=$("$repo/conformance/scripts/node-reference.sh")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
secret=$(printf 's%.0s' {1..40})
(cd "$ref" && env -i PATH="$PATH" HOME="$work" ENV_FILE=/dev/null STORAGE_MODE=embedded \
  DATA_DIR="$work/data" LOG_LEVEL=error MASTER_KEY="$secret" JWT_SECRET="$secret" SESSION_SECRET="$secret" \
  node_modules/.bin/tsx --import ./scripts/md-loader.mjs scripts/migrate.ts)
(cd "$ref" && node --input-type=module - "$work/data" "$here/pglite_rows.sql" <<'JS'
import { readFileSync } from 'node:fs';
import { PGlite } from '@electric-sql/pglite';
import { vector } from '@electric-sql/pglite-pgvector';
const db = await PGlite.create({ dataDir: process.argv[2], extensions: { vector } });
await db.exec(readFileSync(process.argv[3], 'utf8'));
await db.close();
JS
)
# The shutdown checkpoint removed every older segment: keep the lowest, the
# one holding it.
(cd "$work/data/pg_wal" && ls 0000* | sort | tail -n +2 | xargs -r rm --)
tar -C "$work" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 -cf - data \
  | xz -9e >"$here/pglite_data.tar.xz"
ls -l "$here/pglite_data.tar.xz"
