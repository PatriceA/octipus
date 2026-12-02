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
