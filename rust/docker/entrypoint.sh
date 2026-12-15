#!/bin/sh
# Container start of the Rust backend: what Node's boot did before serving —
# apply migrations (SKIP_MIGRATIONS=true skips them) and the idempotent system
# seeds — then serve. With STORAGE_MODE=embedded the server owns its database
# and there is no DATABASE_URL to prepare beforehand.
set -e
if [ -n "${DATABASE_URL:-}" ]; then
  octipus migrate
  octipus seed
fi
exec octipus serve
