# Item 2c-3 handoff `c9fd0c4b`: octipus-models registry, cost_log, keys, settings, retry, failover — 2026-12-01

Scope: the DB-backed half of `src/models` deferred by 2c-2, in
`rust/crates/octipus-models`. No route group moved native; the proxy table is
unchanged. src/, mcp-server/ and web/ are unchanged.

## What was ported

- `src/registry.rs` (`ModelRegistry`, sqlx):
  - Row lookups from `model-registry.ts`: `get_model`, `get_model_any_state`,
    `get_model_by_model_id` (install rows first, then the user's own),
    `get_default_model`, `get_model_for_topic` (primary role, then legacy
    `topics` by priority, no default), `get_backup_model_for_topic`,
    `get_user_binding`, `get_all_models`, `get_all_models_include_disabled`,
    `get_personal_models`, `get_models_by_provider`, `is_registered`,
    `is_personal_model_name`. Topics are taken as already canonical.
  - Extension rows (`ext/`) live in memory (`register_extension`), as in
    `extension-models.ts`.
  - `CostTracker`: `pricing_model` (exact name, else the only row; install
    rows only by model id; provider filter; extension fallback),
    `log_usage_with_cost` / `log_usage` (the `cost_entry` row from 2c-2,
    `total_cost` inserted as JavaScript number text so `real` rounds it as it
    rounds Node's), and the aggregates `get_user_stats`,
    `get_user_stats_by_model`, `get_daily_usage` (local calendar days, as
    `Date.setDate`), `get_session_stats`, `get_global_stats`.
  - `model-key.ts`: `assert_model_row_owner`, `resolve_model_key` (row
    owner's vault; install rows fall back on a vault failure, personal rows
    fail; sponsored turns passed explicitly as `Sponsor`), and
    `provider_api_key` (the row key, else the provider's env variable, else
    its `system` vault entry, as each provider's `getApiKey`). The vault is a
    `KeyVault` trait implemented by its owner (octipus-api).
  - `detect_capabilities_for_undetected_rows` (the boot pass) over an
    injected detector (2c-2's `detect_inputs`). Not wired to boot: Node still
    runs it.
- `src/provider_settings.rs`: `providerControls`,
  `supportsClaudeStructuredOutput`, `strictSchema`,
  `usesPromptCacheOptions`, `applyProviderSettings` (reasoning effort,
  Anthropic adaptive thinking and manual budgets, Gemini `cached_content`,
  strict tools, `prompt_cache_key` call site, OpenAI retention/options).
- `src/client.rs`: request retries by wire, as Node's clients do, behind
  `Provider::with_node_retries()` (off by default; see Deviations):
  `fetchWithRetryAfter` (one retry of a 429 that names `Retry-After`, wait
  capped at 10 s) for Anthropic native and Gemini whole calls and Ollama
  native; the OpenAI SDK's `maxRetries` (2, `litellm` 1; 408/409/429/5xx and
  connection failures, `x-should-retry`, `retry-after-ms`/`retry-after`
  within 60 s, else 0.5 s·2ⁿ capped at 8 s) for OpenAI-compatible wires;
  none for the Anthropic native stream.
- `src/failover.rs`: `complete_guarded` / `stream_guarded` — breaker check,
  transport-class failure recording (`TRANSPORT_REASONS`), success
  recording, and the `LiteLLM` proxy fallback for `litellm`-bound models only
  (open circuit or rate limit), as `ProviderRouter.complete` / `stream`.

## Tests

- `tests/registry_pg.rs` + `tests/registry-peer.ts` + fixture
  `tests/fixtures/registry-parity.json`, on a throwaway `pgvector/pgvector:pg16`
  migrated with the repository's migrations; Node and Rust write and read the
  same database:
  - 15 scripted turns logged by Node (`logUsageWithCost`) and by Rust; the
    `cost_log` rows are equal column for column (`total_cost::text`,
    `metadata` jsonb). Cases: exact name, ambiguous model id (unknown cost),
    ambiguous id by model id, install-only model id next to a personal row
    sharing it (by name and by model id), personal row by name, provider
    filter on a model id two providers share (with and without
    `lookupByModelId`), cache read/write rates, reported cost (valid,
    negative, string), stale `reportedCost` in metadata, `usageAvailable:
    false`, free pricing, zero rates with cached tokens, unknown model,
    session/workspace/agent/funding.
  - Usage aggregates over 5 seeded rows plus another user's row: user stats
    (all, since), by model (all, since), daily (30 and 3 days), session,
    global (all, since), a user without rows. All equal.
  - 19 `applyProviderSettings` cases, 14 `resolveModelKey` cases (vault
    replaced by the fixture's map on both sides, incl. unreadable vault and
    sponsored turns) and 7 provider install-key cases (env, vault, empty
    values, unreadable vault). All equal.
  - Mutation check: removing the provider filter from `pricing_model` gives
    2 diffs (turns 7 and 8); restored.
- `tests/retry_failover.rs` (loopback fake server counting requests): 10
  tests — native 429 with/without `Retry-After`, one retry only with the
  wait honoured, native Anthropic stream not retried, SDK two retries with
  `retry-after-ms`, give-up after `maxRetries`, `x-should-retry` both ways,
  `litellm` one retry, Gemini whole call not retried on 500; breaker opens on
  transport failures and not on 400s, an open lane sends nothing, non-litellm
  never falls back, litellm-bound falls back on rate limit and open circuit
  (complete and stream), half-open probe success closes the lane.

## Deviations

- Node's client retries are opt-in (`with_node_retries()`). Turned on by
  default they changed request counts for every existing caller: the agent
  loop retries on its own, and 9 existing tests (agent_loop, fake_provider,
  fidelity_edges, stream_edges) count one request per call. Whoever builds
  providers for the runtime (item 2c-5 / the router) turns them on, then
  updates those counts to Node's (loop retries × (1 + maxRetries)).

- Reads always go to the database; Node caches rows 5 min and usage stats
  1 min in `kv_store`. Rust values are fresher, never older. After its one
  write (the capability pass) Rust deletes Node's row keys
  (`model:<name>`, `model:mid:<id>`, `model:default`, `model:topic:*`).
  Node's in-process `notifyCapabilitiesChanged` has no cross-process
  equivalent; the pass is not wired in Rust while Node runs it.
- `real` columns are widened through their shortest decimal text, as
  postgres.js reads them (found by the parity test: `0.4` vs `0.40000000596`).
- The SDK backoff has no jitter (as `images.rs`).
- The cost-log warn-once line for missing cache rates is log-only and not
  ported (as 2c-2).

## Not ported here (new plan items)

- `dd14988b` 2c-4: `resolve-model.ts` (visibility via install access and
  org membership, sponsor rules, `usableInSpace`, topic canonicalisation,
  resolution by topic and by name).
- `4ab46527` 2c-5: stream outcome recording at stream end (StreamMeter) and
  the rate limiter (`rate-limiter.ts`).

No containers left behind: the test's container is removed on drop
(`docker ps -a --filter label=octipus-rust-test=1` empty after the run).

## Verification

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo fmt --all --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | no diagnostics |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| rust/ | `cargo test --workspace --no-fail-fast` | 0 | 1038 passed, 0 failed, 29 ignored |
| rust/ | `cargo test -p octipus-models --test registry_pg` | 0 | 1 passed (all sections equal to Node) |
| rust/ | `cargo test -p octipus-models --test retry_failover` | 0 | 10 passed |
| conformance/ | `npm test` | 0 | 14 + 259 passed, 0 failed |
| conformance/ | `npm run lint`, `npm run typecheck`, `npm run coverage` | 0 each | HTTP 218/797, WS 26/26 + 24/24, MCP 88/88 |

The worktree had no `conformance/node_modules` and no `mcp-server/dist`;
`npm ci` (conformance, mcp-server) and `npm run build` (mcp-server) were run
first. Without the build, `cli_agent_parity` and `cli_agent_worker_parity`
fail with "CLI tool bridge is not built" (environment, unrelated to this item).

## Known-issue candidates

- Leaked test containers labelled `octipus-rust-test=1` from earlier runs
  (Nov 27–30; pids 1188130, 2403948, 2478940, 286873, 3737759, 3839094,
  3843810, 4169882, all processes gone) are still present. Not created by this
  item and not removed here; some test drops its `Pg` without running `Drop`
  (killed or timed-out runs).

## QA boundary coverage — 2026-12-01

Reviewed implementation commit `ec59d428` in this lane. No production code,
Node reference, route registry, proxy table or conformance baseline changed.

### Added tests

- `rust/crates/octipus-models/tests/provider_settings_edges.rs`: five tests
  for malformed/nested strict schemas, invalid metadata, request-over-model
  cache policy, request immutability, thinking budget below/at/above the output
  limit, adaptive-thinking precedence, and an informational microbenchmark.
- `rust/crates/octipus-models/tests/fixtures/registry-parity.json`: 15 more
  settings cases checked through the existing Node differential integration
  test. Includes explicit zero/max-default token limits, native Anthropic
  strict-tool suppression, cache-field null preservation and GPT cache-version
  boundaries. Fixture now covers 15 cost turns, 34 settings cases, 14 model-key
  cases and 7 provider-key cases, plus aggregates over five seeded rows.
- `rust/crates/octipus-models/tests/retry_failover.rs`: failed half-open probe
  reopens the lane until another cooldown; failed LiteLLM fallback preserves
  the proxy error and records both transport failures. Fake clock and isolated
  loopback servers keep these deterministic.

### QA verification

All commands below ran in this lane, with no push or GitHub action.

| cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust/ | `cargo test -p octipus-models --test registry_pg --test retry_failover` (baseline) | 0 | 1 + 10 passed |
| rust/ | `cargo test --workspace --no-fail-fast` (baseline) | 0 | Actual shell completion recovered from `get_agent_activity`, event 621678, duration 762264 ms; wrapper timed out with `Error: Execution timed out after 300000 ms` and discarded stdout. No baseline total inferred. |
| rust/ | `cargo test -p octipus-models --test registry_pg --test retry_failover --test provider_settings_edges -- --nocapture` | 0 | 1 + 12 + 5 passed, 0 failed |
| rust/ | `cargo fmt --all` | 0 | formatted added test source |
| rust/ | `cargo fmt --all --check` | 0 | empty output |
| rust/ | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile, no diagnostics |
| rust/ | `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| conformance/ | `npm test` | 0 | 259 + 14 passed, 0 failed |
| conformance/ | `npm run lint` | 0 | Checked 62 files; no fixes |
| conformance/ | `npm run typecheck` | 0 | tsc completed |
| conformance/ | `npm run coverage` | 0 | HTTP 218/797 (27.4%); WS client 26/26, server 24/24; MCP 88/88 |

Microbenchmark: 10,000 settings applications took 53.555539 ms in the targeted
debug run. Informational only: no latency threshold or Node performance
comparison. Rust line/branch coverage was not measured.

Existing non-failing warnings: npm unknown `store-dir` configuration, Node
experimental localStorage warning, Biome CLI 2.6.8 versus schema 2.6.9.
No new model implementation defect found by these checks.

Prior deviations remain: retries opt-in until 2c-5, uncached registry reads,
float4 widening through decimal text, vault integration through `KeyVault`,
capability detection not wired at boot, and visibility/sponsor/space resolution
deferred to 2c-4. This stage does not claim those follow-up items complete.

Final full-workspace rerun: `cargo test --workspace --no-fail-fast` from
`rust/`, exit **0**, **1045 passed, 0 failed, 29 ignored** across 97
result summaries (including doc-test targets). Output persisted locally in
`rust/target/qa-c9fd0c4b-full.log`; actual subprocess exit persisted in
`rust/target/qa-c9fd0c4b-full.exit`. Use a background runner plus persisted
logs for this long gate; a synchronous codemode script has a five-minute cap.

Final `git diff --check`: exit 0. Final labelled Docker inventory: exit 0;
only the previously recorded Nov 27–30 containers remain, all older than this
QA run. No containers created during this stage remain. No arena containers
were touched. Proxy table, native route coverage and prior deviations unchanged.

## Review fix: UUID predicates — 2026-12-01

Code review (blocking) found that the registry and usage queries compared UUID
columns as text (`user_id::text = $1`). The cast hides the column from its
B-tree index, so every per-user or per-session usage read scanned all of
`cost_log`. All ten predicates in `rust/crates/octipus-models/src/registry.rs`
now cast the parameter instead (`user_id = $1::uuid`, also `session_id`,
`owner_user_id`, `user_model_bindings.user_id`).

Behaviour: a malformed id now fails with Postgres `invalid input syntax for
type uuid` instead of matching no rows. Node does the same, because postgres.js
sends the parameter untyped and Postgres infers `uuid` from the column.

Query plans, disposable `pgvector/pgvector:pg16` container with all
`src/db/migrations` applied and 50,000 seeded `cost_log` rows (container
removed afterwards):

| Predicate | Plan |
|---|---|
| `user_id::text = '…'` (before) | Seq Scan on cost_log, cost 1695 |
| `user_id = '…'::uuid` | Index Only Scan using `cost_log_user_created_idx`, cost 8.4 |
| `user_id = '…'::uuid AND created_at >= …` | Index Only Scan using `cost_log_user_created_idx`, both columns in Index Cond |
| `session_id::text = '…'` (before) | Seq Scan on cost_log, cost 1695 |
| `session_id = '…'::uuid` | Index Only Scan using `cost_log_session_id_idx`, cost 8.3 |
| `user_model_bindings.user_id = '…'::uuid AND topic = …` | Index Scan using `user_model_bindings_pkey`, both columns in Index Cond |

The nonblocking review finding (no direct tests for registry lookup,
extension-model pricing and capability-cache invalidation) is left open; it
does not change behaviour and is recorded for the coordinator.

Verification after the fix, from `rust/`: `cargo fmt --all --check` exit 0;
`cargo clippy --all-targets --all-features -- -D warnings` exit 0;
`cargo test -p octipus-models --test registry_pg` exit 0 (1 passed, all
sections still equal to Node); `cargo deny check` exit 0 (advisories, bans,
licenses, sources ok); `cargo test --workspace --no-fail-fast` exit 0,
1045 passed, 0 failed, 29 ignored. Conformance was not rerun: nothing under
`conformance/`, `src/` or the route registry changed.
