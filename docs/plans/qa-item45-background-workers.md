# Item 45 independent QA — 2026-11-26

Scope: verify the upstream background-worker switch already merged into
`rust-port`. Starting HEAD was `40f14109`; ancestry includes documentation
commit `5b2feed2` and merge `68bab266`, whose upstream parent is `33606e92`.
No fetch, push, GitHub action, or modification of the main Octipus checkout
was performed.

## Regression tests

- `scripts/background-workers.test.mjs`: 11 isolated flag cases execute the
  actual upstream helper after stripping its TypeScript annotation. Covers
  unset, exact off, mixed case, surrounding whitespace, empty/whitespace,
  explicit on, false, zero, unknown values, and an off prefix. No backend boots
  and no host environment is passed to the helper.
- `conformance/test/background-workers.integration.ts`: two real-backend tests
  use a fresh disposable Postgres and fake provider per mode. They verify
  health and unauthenticated endpoint refusal, stop the backend, seed queued
  and stale-running jobs plus a due schedule hook, then restart against those
  existing rows. Off mode observes unchanged state every second for 65 seconds;
  unset mode must recover the stale job, consume the queued job, and execute the
  hook. Log assertions distinguish actual cron startup from the misleading
  unconditional scheduler message. Each test owns its cleanup.
- `conformance/src/run.ts`: adds `restartBackend()` to the existing test stack,
  retaining the same environment, provider, database and cleanup ownership.
- `conformance/test/consistency-audit.test.ts` and
  `rust-port-consistency.md`: update obsolete switch-absence assertions and
  source references displaced by the upstream merge.

The integration file deliberately does not match the container-free unit
lane's `test/*.test.ts` glob; run it explicitly as below.

## Commands and observed results

Commands without another cwd below ran from the repository root. Log
redirection used during execution is omitted from the command column.

| Cwd | Command | Exit | Evidence |
| --- | --- | --- | --- |
| root | `npm run test:reference` | 0 | 1235 files passed, 20 skipped; 15121 tests passed, 236 skipped; 451.10 s |
| root | `node --test scripts/audit-all.test.mjs` | 0 | `tests 11`, `pass 11`, `fail 0` |
| root | `node --test scripts/background-workers.test.mjs` | 0 | `tests 11`, `pass 11`, `fail 0` |
| root | `npm run typecheck` | 0 | `tsc --noEmit` |
| root | `npm run lint` | 0 | `Checked 2039 files`, no fixes |
| root | `npm run catalog:check` | 0 | `Catalog is current.` |
| `conformance/` | `../node_modules/.bin/tsx --tsconfig ../tsconfig.json --import ../scripts/md-loader.mjs --test test/background-workers.integration.ts` | 0 | Final restart version: `tests 2`, `pass 2`, `fail 0`; 94.568 s. Earlier non-restart version also passed 2/2. |
| `conformance/` | `npm test` | 0 | Final run: `tests 205`, `pass 205`, `fail 0` |
| `conformance/` | `npm run typecheck` | 0 | `tsc -p tsconfig.json --noEmit` |
| `conformance/` | `npm run lint` | 0 | `Checked 53 files`, no fixes |
| `conformance/` | `npm run coverage` | 0 | Native-group gate and ratchet pass; counts below |
| `conformance/` | `npm run compare` | 0 | `No differences from the baseline` |
| `conformance/` | `CONFORMANCE_TARGET=rust npm run compare` | 0 | `No differences from the baseline` |
| `rust/` | `cargo fmt --check` | 0 | No formatting diff |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `rust/` | `cargo test` | 0 | Summed 44 result summaries: 529 passed, 0 failed, 6 ignored |
| `rust/` | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| root | `git diff --check` | 0 | No whitespace errors |

Reference stdout excerpt:

```text
Test Files  1235 passed | 20 skipped (1255)
     Tests  15121 passed | 236 skipped (15357)
```

Final worker observations:

```text
off:   {"jobs":{"qa45-queued":"queued","qa45-stale":"running"},"executions":0,"due":true}
unset: {"jobs":{"qa45-stale":"interrupted","qa45-queued":"error"},"executions":1,"due":false}
```

The queued learning job is intentionally incomplete fixture input: its error
status is positive evidence of consumption. The stale-running row is seeded
while the server is stopped, so recovery assertions exercise startup behavior.

## Failures found and resolved

The first conformance unit runs exited 1: 204 passed, 1 failed, with
`AssertionError [ERR_ASSERTION]: src/index.ts:494 points to a blank line`.
The merge moved the companion startup to line 509; the MCP startup reference
also moved from 284 to 298. The audit additionally still claimed no worker
switch existed. Updated documentation and its assertion; the final suite
passes 205/205. Severity: low, stale audit evidence; no production code fix.

The first new helper-test run exited 1 with
`TypeError: Cannot read properties of undefined (reading 'Latest')` because
the installed TypeScript package did not provide the compiler API used by
that first draft. Replaced that test implementation with Node's
`stripTypeScriptTypes`; all 11 cases then passed. Node reports its experimental
feature warning.
Npm commands also emit `Unknown env config "store-dir"`; their recorded exit
codes above are independent of that warning.

An explicit `node_modules/.bin/biome lint --error-on-warnings scripts/background-workers.test.mjs`
probe exited 1: `No files were processed in the specified paths.` Root Biome
configuration ignores that script path; the normal lint gate exits 0, and the
script is parsed and executed by its Node test command.

## Coverage, performance and limits

Contract operation coverage: HTTP 212/796 (26.6%), client WebSocket messages
4/26 (15.4%), server WebSocket messages 6/24 (25.0%), MCP tools 88/88 (100%).
These are operation counts, not line/branch coverage; no code-coverage
instrumentation was run in this item.

The committed differential baseline has 39 scenarios and 1234 assertions,
including 17 known failed assertions. Node and Rust reproduce those recordings without
differences. A zero-diff comparison does not mean every recorded assertion
passes. The baseline was not re-recorded.

Each final integration mode sampled 20 health requests. Off: p50 0.89 ms,
p95 2.82 ms. Unset: p50 2.09 ms, p95 2.88 ms. Initial stack setup, including
database/provider startup, took 5782 ms and 5827 ms respectively. These are
observational host measurements, not a throughput or soak acceptance claim.

The upstream `Cron scheduler started` message remains unconditional and appears
in off mode. Actual `Starting cron loop` is absent in off mode and present
when unset. This known low-severity logging deviation is not patched in frozen
`src/`.

No dedicated `run_test_container` or topic-skill `get_skill` tool was registered.
Tests used the available Octipus host shell and existing repository harness;
the optional topic audit skill could not be loaded. No full-stack browser or
live-model eval was run: this item changes no UI, routing, or model behavior.

## Preserved boundaries

Proxy registry and routing behavior are unchanged. Native groups remain
`admin:/api/admin/audit`, knowledge, notes, notifications, persona,
recurring-tasks, settings, skills, tasks, and vault, plus native `/health` and
`/metrics`; other operations retain their existing delegation/proxy behavior.
See `rust/crates/octipus-api/native-routes.json` for individual methods/paths.
`git diff --numstat -- src mcp-server web conformance/baseline` produced no
output. Decisions D1–D5 remain unchanged.

After both comparisons, `docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"`
and the equivalent query for `octipus-rust-test=1` both exited 0 with empty
stdout. No labelled test containers remained. Item-45 scratch evidence is
summarized here; the disposable `.scratch/` directory was removed after a
filename check confirmed its 31 entries belonged to this item.
