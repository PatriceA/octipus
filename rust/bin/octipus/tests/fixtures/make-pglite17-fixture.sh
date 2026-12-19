#!/usr/bin/env bash
# Regenerate tests/fixtures/pglite17_data.tar.xz: the PGlite directory a
# released Octipus v0.1/v0.2 embedded install leaves. Those releases shipped
# @electric-sql/pglite 0.3.15, a Postgres 17 cluster (v0.3 and later ship
# 0.5.x, Postgres 18). The tree of tag v0.2 runs its own migrator, then the
# rows of pglite17_rows.sql go in. Dev-time only: the test never runs Node or
# Bun (D14).
#
#   rust/bin/octipus/tests/fixtures/make-pglite17-fixture.sh
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$(git -C "$here" rev-parse --show-toplevel)" archive v0.2 | tar -x -C "$work"
(cd "$work" && bun install --frozen-lockfile >/dev/null)
secret=$(printf 's%.0s' {1..40})
(cd "$work" && env -i PATH="$PATH" HOME="$work" ENV_FILE=/dev/null STORAGE_MODE=embedded \
  DATA_DIR="$work/out/data" LOG_LEVEL=error MASTER_KEY="$secret" JWT_SECRET="$secret" SESSION_SECRET="$secret" \
  bun run scripts/migrate.ts)
test "$(cat "$work/out/data/PG_VERSION")" = 17
(cd "$work" && bun - "$work/out/data" "$here/pglite17_rows.sql" <<'JS'
import { readFileSync } from 'node:fs';
import { PGlite } from '@electric-sql/pglite';
import { vector } from '@electric-sql/pglite/vector';
const db = await PGlite.create({ dataDir: process.argv[2], extensions: { vector } });
await db.exec(readFileSync(process.argv[3], 'utf8'));
await db.close();
JS
)
(cd "$work/out/data/pg_wal" && ls 0000* | sort | tail -n +2 | xargs -r rm --)
tar -C "$work/out" --sort=name --owner=0 --group=0 --numeric-owner --mtime=@0 -cf - data \
  | xz -9e >"$here/pglite17_data.tar.xz"
ls -l "$here/pglite17_data.tar.xz"
