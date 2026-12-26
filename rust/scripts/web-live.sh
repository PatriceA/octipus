#!/usr/bin/env bash
# The web app on the real backend (docs/plans/heavy-testing.md, step 1): start
# rust/docker/docker-compose.yml on empty volumes and the scripted model
# provider, then run the browser tests of tests/web-live against them. Nothing
# in the browser is stubbed. Removes everything it started on exit.
#
#   rust/scripts/web-live.sh [playwright arguments]
#
# Needs Docker, the pinned Rust and `npm ci` in the repository root. Playwright
# drives the browser from outside; the server under test has no Node.
#
# OCTIPUS_SKIP_BUILD=1 reuses the image as built (see install-lib.sh).
# OCTIPUS_LIVE_BIN=<octipus> with OCTIPUS_LIVE_WEB=<web dist> tests that program
# and bundle instead of an image; build the bundle with
# NEXT_PUBLIC_API_PORT=3005, the port the web app expects the server on.
set -euo pipefail
live_port=${OCTIPUS_API_PORT:-3005}
# shellcheck source=install-lib.sh
source "$(dirname "$0")/install-lib.sh" octipus-live
# Not a random port: the web app has the port of its live connection built in.
export OCTIPUS_API_PORT=$live_port

if curl -fsS -m 2 "http://127.0.0.1:$OCTIPUS_API_PORT/health" >/dev/null 2>&1; then
  fail "something already answers on port $OCTIPUS_API_PORT"
fi

log "building the scripted model provider"
(cd "$repo/rust" && cargo build --locked -p octipus-models --example fake_provider) >"$work/provider-build.log" 2>&1 \
  || { tail -40 "$work/provider-build.log" >&2; fail "cargo build of the model provider failed"; }

# The tests open pages faster than a person: the limits per address and user, which
# have their own Rust tests, are off.
model_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("", 0)); print(s.getsockname()[1])')
script="$repo/tests/web-live/model-script.json"
provider="$repo/rust/target/debug/examples/fake_provider"
if [[ -n "${OCTIPUS_LIVE_BIN:-}" ]]; then
  # Only the database runs in Docker.
  model_host=127.0.0.1
else
  # The container reaches the provider on the host.
  model_host=host.docker.internal
  sed -i '/^  octipus:$/a\    extra_hosts: ["host.docker.internal:host-gateway"]\n    environment: ["API_RATE_LIMIT_PER_MINUTE=0", "RATE_LIMIT_MAX=0"]' "$work/labels.yml"
fi
"$provider" "0.0.0.0:$model_port" "$script" >"$work/provider.log" 2>&1 &
cleanups+=("kill $!")

if [[ -n "${OCTIPUS_LIVE_BIN:-}" ]]; then
  compose_up octipus-db
  mkdir -p "$work/home" "$work/workspace" "$work/documents" "$work/data"
  live_env=(
    PATH="$PATH" HOME="$work/home" ENV_FILE=/dev/null NODE_ENV=production LOG_FORMAT=json
    STORAGE_MODE=external DATA_DIR="$work/data" WORKSPACE_PATH="$work/workspace" DOCUMENTS_PATH="$work/documents"
    DATABASE_URL="postgresql://octipus:$POSTGRES_PASSWORD@127.0.0.1:$(host_port octipus-db 5432)/octipus"
    MASTER_KEY="$MASTER_KEY" JWT_SECRET="$JWT_SECRET" SESSION_SECRET="$SESSION_SECRET"
    API_HOST=127.0.0.1 API_PORT="$OCTIPUS_API_PORT" API_RATE_LIMIT_PER_MINUTE=0 RATE_LIMIT_MAX=0 WEB_DIST_DIR="${OCTIPUS_LIVE_WEB:?set it to a web bundle}"
  )
  (cd "$repo" && env -i "${live_env[@]}" "$OCTIPUS_LIVE_BIN" migrate && env -i "${live_env[@]}" "$OCTIPUS_LIVE_BIN" seed) \
    >"$work/server.log" 2>&1 || { tail -40 "$work/server.log" >&2; fail "migrate or seed"; }
  (cd "$repo" && exec env -i "${live_env[@]}" "$OCTIPUS_LIVE_BIN" serve) >>"$work/server.log" 2>&1 &
  cleanups+=("kill $!; wait $! 2>/dev/null")
  server_log() { cat "$work/server.log"; }
else
  build_image
  compose_up
  server_log() { dc logs --no-log-prefix octipus; }
fi
wait_healthy "http://127.0.0.1:$OCTIPUS_API_PORT/health"

log "running the browser tests"
status=0
(cd "$repo" && OCTIPUS_LIVE_URL="http://localhost:$OCTIPUS_API_PORT" OCTIPUS_LIVE_MODEL_URL="http://$model_host:$model_port/v1" \
  npx --no-install playwright test -c tests/web-live/playwright.config.ts "$@") || status=$?
if [[ "$status" != 0 ]]; then
  server_log >"$repo/test-results/live-server.log" 2>&1 || true
  cp "$work/provider.log" "$repo/test-results/live-model.log" || true
  log "logs: test-results/live-server.log and live-model.log (model requests without an answer in the script)"
  fail "browser tests"
fi
log "PASS"
