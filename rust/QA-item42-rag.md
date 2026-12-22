# Item #42 independent RAG QA — 2026-11-26

Scope: `octipus-rag` at implementation commit `5b8a19fe`; branch
`rust-port`. No production code or Node reference directories changed.

## Added coverage

Four tests added to `crates/octipus-rag/tests/rag_parity.rs`:

- `boundary_searches_match_node`: 15 additional live Node/Rust comparisons
  for zero limits and unknown purpose filters in all four search methods,
  empty/punctuation/no-match keyword fallback, similarity above 1, guest
  with no folders (only global docs readable), and source caps 0 and 1.9
  (clamped/floored to 1). Explicit empty/nonempty and source uniqueness
  assertions prevent equal-but-degenerate answers from passing.
- `invalid_vectors_fail_without_poisoning_the_connection`: empty, NaN,
  positive/negative infinity and wrong-dimensional vectors fail, then a
  valid query succeeds on the same isolated pool.
- `keyword_budget_deduplicates_before_truncation_and_uses_unicode_numbers`:
  duplicate inputs cannot consume the 16-lexeme budget; empty input and
  superscript/Arabic number priorities are checked.
- `benchmark_hybrid_retrieval_on_fixed_corpus`: one warm-up, 20 timed hybrid
  queries, stable ranked IDs asserted on every query. Database setup is
  excluded; no wall-clock threshold creates a flaky pass/fail condition.

The original 13-search fixture is unchanged. Both live Node parity and the
recorded fixture comparison pass. PostgreSQL integration tests each own a
disposable database/container; no shared mutable test data.

## Verification

Commands below ran in `rust/`, except the four npm commands in
`conformance/`. Exit codes are actual process codes.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test` (baseline, before edits) | 0 | Existing suite completed successfully |
| `cargo test -p octipus-rag --test rag_parity -- --nocapture` (before benchmark addition) | 0 | `6 passed; 0 failed; 0 ignored` |
| `cargo clippy --all-targets --all-features -- -D warnings` (initial new tests; repeated before fix) | 101 | `clippy::comparison_chain`; corrected test to use `match` |
| `cargo fmt --all --check` (final source) | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` (final source) | 0 | `Finished dev profile` |
| `cargo test` (final source) | 0 | Summed test summaries: 510 passed, 0 failed, 6 ignored; RAG integration: 7 passed |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test -p octipus-rag --test rag_parity -- --nocapture` (final source) | 0 | `7 passed; 0 failed; 0 ignored`; 26.18 seconds |
| `npm test` | 0 | Main runner `205 pass, 0 fail`; security child `14 pass, 0 fail` |
| `npm run lint` | 0 | `Checked 52 files`; no fixes |
| `npm run typecheck` | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` | 0 | Native-group coverage ratchet passes |

Final benchmark: 14 rows, 20 warm hybrid queries, p50 **3.232116 ms**, p95
**4.363968 ms**. These are diagnostic local timings, not a production-scale
latency or throughput claim. No Rust line/branch coverage percentage was
collected.

Initial clippy diagnostic (fixed):

```text
error: `if` chain can be rewritten with `match`
```

Conformance operation coverage: HTTP **212/796 (26.6%)**, client-to-server
WS **4/26 (15.4%)**, server-to-client WS **6/24 (25.0%)**, MCP **88/88
(100%)**. These are contract-operation counts, not code coverage. No route
group became native here; no full-stack web E2E or full conformance backend
compare was run for this library-only item.

Npm commands emitted the existing warning: `npm warn Unknown env config
"store-dir". This will stop working in the next major version of npm. See
\x60npm help npmrc\x60 for supported config options.` The conformance test output
also includes deliberate negative-case diagnostics; both test runners
reported zero failures.

No implementation defect found in exercised paths. Existing scope and
deviations in the implementation handoff remain in force (including Node's
vector freshness expression and follow-up memory/indexing/work-plan/artifact
items).

## Cleanup

Both commands ran at repository root, exited 0 and returned empty stdout:

```sh
docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"
docker ps -a --filter label=octipus-conformance=1 --format "{{.ID}} {{.Names}}"
```

No dedicated Docker-list tool was exposed by tool discovery, so these
read-only checks used registered `shell__run`. Test helpers removed their
containers. No arena container was targeted. No push or GitHub action.
