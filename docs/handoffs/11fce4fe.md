# Handoff 11fce4fe: 39-vault-native credential list tie order under Rust

Item #15: "Flake: 39-vault-native credential list tie order under
CONFORMANCE_TARGET=rust". In the item #51 fix stage, Rust compare run 1 showed
274 differences in `39-vault-native.json` (`$.http[48].response.credentials`,
`conf_vault_a` and `conf_vault_b` swapped at index 0/5); run 2 did not.

## Root cause

There is no tie column, because neither backend orders the list. Node's
`vault.list` (`src/security/vault.ts:588-627`) selects with a `WHERE` only,
and the route (`src/api/routes/vault.ts`) appends the admin's system rows
without sorting. The Rust route (`rust/crates/octipus-api/src/routes/vault.rs`
`list`) runs the same two unsorted queries. Rows therefore come in Postgres
heap (ctid) order. Every `UPDATE` writes a new tuple version. Whether that
version lands in a freed line pointer, later in the page or on a new page
depends on when opportunistic pruning or autovacuum runs. `39-vault-native`
updates both rows several times before `http[48]`: the `key_version = 1` seed,
the re-encrypting create, the PATCHes, the rotate, and the
`access_count`/`last_accessed_at` read bookkeeping. So the order varies from
run to run on both backends. The full analysis, with the `EXPLAIN` (Seq Scan,
no Sort) and the ctid demonstration, is in `docs/handoffs/0a133e1c.md`.

Rust cannot "match Node's order", because Node's order is undefined. Adding
an `ORDER BY` in Rust alone would still differ from a Node recording taken in
a different heap state. The Rust SQL therefore stays identical to Node's.

## Fix

The fix landed in `4a34c280` ("Compare vault lists and swarm narrations
order-free", item 0a133e1c). The harness rule
`RULES.unorderedArrays` in `conformance/src/normalize.ts` contains
`{ method: 'GET', path: /^\/api\/vault(\?|$)/, at: ['credentials'], always: true }`,
so `GET /api/vault` credentials are compared as a multiset in every scenario.
A regression test in `conformance/test/harness.test.ts` replays both i51
orders. This item made no code, harness or baseline change.

## Verification (lane worktree, HEAD `466e2218`)

Setup from the lane root: `npm ci --ignore-scripts` in `conformance/` exited 0.
In `mcp-server/`, `npm ci --ignore-scripts` exited 0 and `npm run build`
exited 0. The first compare built the release binary
(`cargo build --release --bin octipus`).

| Command (cwd `conformance/`) | Exit | `39-vault-native` | Other diffs |
|---|---:|---|---|
| `CONFORMANCE_TARGET=rust npm run compare` run 1 | 1 | ✓ (0 diffs) | `37-knowledge-native` 14 |
| run 2 | 1 | ✓ (0 diffs) | `37-knowledge-native` 14 |
| run 3 | 1 | ✓ (0 diffs) | `37-knowledge-native` 14 |
| run 4 | 1 | ✓ (0 diffs) | `37-knowledge-native` 14 |
| run 5 | 1 | ✓ (0 diffs) | `37-knowledge-native` 14 |

Each run matched 41 recordings. The only difference was the deterministic
equal-score swap in `37-knowledge-native` (`http[96].response.results[10..11]`),
which plan items `28cbbf66` / `20e94b6f` cover. Logs are in
`conformance/runs/i15-rust-compare-{1..5}.log` (gitignored).

The difference count for `39-vault-native` was identical (0) in all five
consecutive runs. No Rust code changed, so the Rust gates were not rerun.
Afterwards, no containers labelled `octipus-conformance=1` remained.

## Deviations

None.

## Known-issue candidates

None. This is a harness flake, not an Octipus defect: the unordered list is
the documented behaviour of both backends.

## QA verification (2026-12-02)

QA inspected the implementation's five saved logs directly:
`conformance/runs/i15-rust-compare-{1..5}.log`. Each contains
`✓ 39-vault-native.json`, with only `37-knowledge-native.json: 14 difference(s)`.
This reuses the five consecutive implementation runs rather than claiming five
new QA runs. Inspection of both list implementations confirms neither query has
an ORDER BY; there is no tie column.

Added `conformance/test/vault-order-qa.test.ts` with seven deterministic tests:
all 720 permutations of six rows with equal timestamps in sequential and concurrent
modes; duplicate multiplicity and missing/extra/changed-row detection; empty,
singleton and malformed values; query/method/path boundaries; frozen-input
isolation; recording-file comparison integration; and an observational benchmark.
The 1,000-comparison benchmark took 8.92 ms in the final suite run. No timing
threshold is used.

### Gate record

Tested parent HEAD: `f27779be140291b2de4185ef06c9ed4b3a4910f4`.
QA changes are only this handoff and the new TypeScript test file; no Rust,
backend, normalizer, proxy registry or baseline changes.

Commands from `conformance/`:

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` before edits | 0 | 301 tests, 301 passed, 0 failed |
| `npm test` after edits (two runs) | 0 each | 308 tests, 308 passed, 0 failed |
| `npm run lint` (two runs) | 0 each | Checked 68 files, no fixes |
| `npm run typecheck` (two runs) | 0 each | tsc completed |
| `npm run coverage` | 0 | HTTP 219/797 (27.5%); WS client 26/26, server 24/24; MCP 88/88; native coverage gate passed |
| `CONFORMANCE_TARGET=rust npm run compare -- runs/rust` | 1 | 41 matched recordings; only knowledge recording differs (14); vault 0 diffs |

A fresh `CONFORMANCE_TARGET=rust npm run compare` ran through the background
runner, with output in `conformance/runs/i15-qa-rust-compare.log`. It completed
with `✓ 39-vault-native.json` and `1 recording(s) differ from the baseline`.
That runner returned a PID, not a final exit code; QA therefore reran comparison
of its completed recordings with the explicit directory argument above to obtain
the actual exit code 1. This was a real backend + disposable Postgres run.

From lane root, `git diff --check` exited 0.
`docker ps -a --filter label=octipus-conformance=1 --format "{{.ID}} {{.Names}}"`
exited 0 with empty stdout after completion: no conformance containers remained.
No arena containers were touched.

Rust gates were not rerun: item changes no Rust code, matching this item's
implementation handoff and next-stage scope. Coverage numbers above measure
contract operations, not source-line coverage. No source-line coverage collected.

Existing tooling notices: npm warns about unknown `store-dir` configuration;
Biome reports schema 2.6.9 versus CLI 2.6.8. Both lint and typecheck exit 0.
No in-scope bug found. The existing knowledge diff remains assigned to
`28cbbf66` / `20e94b6f`; no duplicate plan item added.

QA acceptance: five consecutive recorded vault difference counts are 0, and
root cause is documented. Keep Rust's unordered SQL and the always-on vault
multiset normalization. No baseline re-record or upstream action performed.
