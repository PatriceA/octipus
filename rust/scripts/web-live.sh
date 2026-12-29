#!/usr/bin/env bash
# The web app on the real backend (docs/plans/heavy-testing.md, step 1): start
# rust/docker/docker-compose.yml on empty volumes and the scripted model
# provider, then run the browser tests against them: those of tests/web-live and
# those of rust/crates/octipus-web-live. New ones go to the Rust crate, which
# needs no Node. Nothing in the browser is stubbed. Removes everything it started
# on exit.
#
#   rust/scripts/web-live.sh [playwright arguments]
#   OCTIPUS_LIVE_RUST_ONLY=1 rust/scripts/web-live.sh [test name]    without Node
#
# The tests named nightly_* take minutes. They run when named, or with the rest
# with OCTIPUS_LIVE_NIGHTLY=1 (.github/workflows/nightly.yml).
#
# Needs Docker, the pinned Rust with the wasm32-wasip2 target and, unless
# OCTIPUS_LIVE_RUST_ONLY=1, `npm ci` in the repository root. The Rust tests take
# the Chromium of OCTIPUS_TEST_CHROMIUM, else the newest in Playwright's cache.
#
# OCTIPUS_SKIP_BUILD=1 reuses the image as built (see install-lib.sh).
# OCTIPUS_LIVE_BIN=<octipus> with OCTIPUS_LIVE_WEB=<web dist> tests that program
# and bundle instead of an image, with the octipus-mcp beside it; build the bundle with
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

log "building the plugin the tests install"
# In a folder of its own: $work is private to this user, the image's user is not.
plugins=$(mktemp -d)
cleanups+=("rm -rf '$plugins'")
chmod 755 "$plugins"
fixture="$repo/rust/crates/octipus-plugins/fixtures/greeter"
for version in 1 2; do
  features=()
  [[ "$version" == 1 ]] || features=(--features v2)
  (cd "$repo/rust" && cargo build --locked --release --target wasm32-wasip2 -p octipus-plugin-greeter-fixture "${features[@]}") \
    >"$work/plugin-build.log" 2>&1 || { tail -40 "$work/plugin-build.log" >&2; fail "cargo build of the test plugin failed"; }
  mkdir "$plugins/greeter-$version"
  cp "$repo/rust/target/wasm32-wasip2/release/greeter.wasm" "$plugins/greeter-$version/"
  python3 - "$fixture/octipus-plugin.json" "$plugins/greeter-$version/octipus-plugin.json" "$version" <<'PY'
import json, sys
manifest = json.load(open(sys.argv[1]))
manifest["settings"] = [{"key": "tone", "label": "Tone", "type": "text", "required": True}]
if sys.argv[3] == "2":
    manifest["version"] = "2.0.0"
    manifest["tools"]["goodbye"] = {"effect": "read", "description": "Say goodbye to someone"}
json.dump(manifest, open(sys.argv[2], "w"))
PY
done

# The tests open pages faster than a person: the limits per address and user, which
# have their own Rust tests, are off.
model_port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("", 0)); print(s.getsockname()[1])')
script="$repo/tests/web-live/model-script.json"
provider="$repo/rust/target/debug/examples/fake_provider"
if [[ -n "${OCTIPUS_LIVE_BIN:-}" ]]; then
  # Only the database runs in Docker.
  model_host=127.0.0.1
  plugins_seen=$plugins
else
  # The container reaches the provider on the host.
  model_host=host.docker.internal
  plugins_seen=/opt/test-plugins
  sed -i '/^  octipus:$/a\    extra_hosts: ["host.docker.internal:host-gateway"]\n    environment: ["API_RATE_LIMIT_PER_MINUTE=0", "RATE_LIMIT_MAX=0"]\n    volumes: ["'"$plugins"':/opt/test-plugins:ro"]' "$work/labels.yml"
fi
"$provider" "0.0.0.0:$model_port" "$script" >"$work/provider.log" 2>&1 &
cleanups+=("kill $!")

if [[ -n "${OCTIPUS_LIVE_BIN:-}" ]]; then
  compose_up octipus-db
  mkdir -p "$work/home" "$work/workspace" "$work/documents" "$work/data"
  live_env=(
    PATH="$(dirname "$OCTIPUS_LIVE_BIN"):$PATH" HOME="$work/home" ENV_FILE=/dev/null NODE_ENV=production LOG_FORMAT=json
    STORAGE_MODE=external DATA_DIR="$work/data" WORKSPACE_PATH="$work/workspace" DOCUMENTS_PATH="$work/documents"
    DATABASE_URL="postgresql://octipus:$POSTGRES_PASSWORD@127.0.0.1:$(host_port octipus-db 5432)/octipus"
    MASTER_KEY="$MASTER_KEY" JWT_SECRET="$JWT_SECRET" SESSION_SECRET="$SESSION_SECRET"
    API_HOST=127.0.0.1 API_PORT="$OCTIPUS_API_PORT" API_RATE_LIMIT_PER_MINUTE=0 RATE_LIMIT_MAX=0 WEB_DIST_DIR="${OCTIPUS_LIVE_WEB:?set it to a web bundle}"
  )
  (cd "$repo" && env -i "${live_env[@]}" "$OCTIPUS_LIVE_BIN" migrate && env -i "${live_env[@]}" "$OCTIPUS_LIVE_BIN" seed) \
    >"$work/server.log" 2>&1 || { tail -40 "$work/server.log" >&2; fail "migrate or seed"; }
  # The tests restart the server, which is then not a child of this script.
  server_stop="pid=\$(cat '$work/server.pid') && kill \$pid 2>/dev/null; while kill -0 \$pid 2>/dev/null; do sleep 0.1; done"
  server_start="cd '$repo'; setsid env -i $(printf '%q ' "${live_env[@]}" "$OCTIPUS_LIVE_BIN" serve) >>'$work/server.log' 2>&1 & echo \$! >'$work/server.pid'"
  cleanups+=("$server_stop")
  server_log() { cat "$work/server.log"; }
  server_logs="cat '$work/server.log'"
else
  build_image
  compose_up
  compose="docker compose -p '$project' -f '$compose_file' -f '$work/labels.yml'"
  server_stop="$compose stop octipus"
  server_start="$compose start octipus"
  server_log() { dc logs --no-log-prefix octipus; }
  server_logs="$compose logs --no-log-prefix octipus"
fi
# For the tests that restart the server: `<script> stop` and `<script> start`;
# `<script> log` prints its log (the first spec reads the setup code there).
server="$work/server.sh"
cat >"$server" <<SH
#!/usr/bin/env bash
case "\$1" in
  stop) $server_stop ;;
  start) $server_start ;;
  log) $server_logs ;;
esac
SH
[[ -z "${OCTIPUS_LIVE_BIN:-}" ]] || bash "$server" start
wait_healthy "http://127.0.0.1:$OCTIPUS_API_PORT/health"

log "running the browser tests"
status=0
only=()
export OCTIPUS_LIVE_URL="http://localhost:$OCTIPUS_API_PORT" OCTIPUS_LIVE_MODEL_URL="http://$model_host:$model_port/v1"
# The image is reached through Docker's network, so its first account needs
# the setup code; the binary on this machine creates it without one.
export OCTIPUS_LIVE_SERVER="$server" OCTIPUS_LIVE_REMOTE=$([[ -n "${OCTIPUS_LIVE_BIN:-}" ]] && echo 0 || echo 1)
if [[ "${OCTIPUS_LIVE_RUST_ONLY:-}" != 1 ]]; then
  (cd "$repo" && npx --no-install playwright test -c tests/web-live/playwright.config.ts "$@") || status=$?
else
  only=("$@")
fi
if [[ "${OCTIPUS_LIVE_NIGHTLY:-}" != 1 && "${#only[@]}" == 0 ]]; then
  only=(--skip nightly_)
fi
(cd "$repo/rust" && OCTIPUS_LIVE_PLUGINS=$plugins_seen OCTIPUS_LIVE_SERVER=$server \
  cargo test --locked -p octipus-web-live -- --ignored --test-threads 1 "${only[@]}") || status=$?
if [[ "$status" != 0 ]]; then
  mkdir -p "$repo/test-results"
  server_log >"$repo/test-results/live-server.log" 2>&1 || true
  cp "$work/provider.log" "$repo/test-results/live-model.log" || true
  log "logs: test-results/live-server.log and live-model.log (model requests without an answer in the script)"
  fail "browser tests"
fi
log "PASS"
