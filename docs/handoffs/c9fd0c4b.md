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
