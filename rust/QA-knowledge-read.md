# Knowledge read QA — item 37

Scope: `rust-port`, implementation `8a72bcf01511db50708ffcd23eb1dd1075d3c105`.
Only knowledge-read tests and this stage's evidence change. D1–D5 stay fixed;
no push, GitHub action, store change, or main-checkout access is needed.

## Added tests

`crates/octipus-api/src/routes/knowledge.rs`:

- `pagination_preserves_zero_and_fifteen_digit_boundary`: absent/empty defaults,
  explicit zero, leading zeros, and the largest accepted 15-digit value.
- `metadata_retains_truthy_non_objects_and_missing_field`: JavaScript truthy
  scalar/array metadata stays intact, as does a missing metadata field.

`crates/octipus-api/tests/pipeline_pg.rs`:

- `knowledge_read_isolation_audit_and_boundaries`: list/read success; private,
  workspace, shared-space, other-user, install, and public-doc visibility;
  changing personal workspaces; null metadata; zero/large pagination; unknown
  purpose; cleanup-history isolation; non-admin install refusal without an
  audit; admin install audits naming user, operation, purpose and entry;
  unchanged embedding rows; install reads fail closed if their audit cannot
  persist. Includes 50 list requests with informational elapsed time.
- `knowledge_capability_validation_and_proxy_ownership`: anonymous and invalid
  scope/body refusals; malformed/duplicate/encoded query handoff; unsupported
  methods remain Node-owned; writes and shared-space reads remain
  proxied; disabled/private/fallback-only embedding models do not activate
  install capability; primary topic-role and topic-array bindings do; removal
  is reflected immediately; unknown capability state delegates to Node.

Each integration test owns a throwaway migrated PostgreSQL container and
removes it on drop. No shared database or fixed test port. Fixture timestamps
have distinct order; no sleeps or wall-clock performance thresholds determine
success. The existing fixture's unavailable upstream makes delegation observable
as `502` plus `RouteKind::Proxied`; these tests do not claim to execute embedding
search or the Node-owned writes.

## Verification

Commands use the repository's installed toolchains. Rust commands run in
`rust/`; npm commands run in `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` (before edits) | 0 | 202 harness tests + 14 security tests; zero failed |
| `cargo test` (before edits) | 0 | every emitted test-result summary successful |
| `cargo test -p octipus-api routes::knowledge::tests -- --nocapture` | 0 | 6 passed, 0 failed |
| `cargo test -p octipus-api --test pipeline_pg knowledge_ -- --nocapture` (twice) | 0, 0 | 2 passed, 0 failed each; final run includes audit-storage refusal |
| `npm run lint` | 0 | Checked 50 files; no fixes applied |
| `npm run typecheck` | 0 | TypeScript check completed |
| `npm run coverage` | 0 | native-group gate passed; knowledge 9/9 |
| `cargo fmt --check` | 0 | clean after formatting |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | finished successfully with no warnings |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm run compare` (two fresh Node runs) | 0, 0 | 38 recordings match; `No differences from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` (two fresh Rust runs) | 0, 0 | 38 recordings match; `No differences from the baseline` |
| `cargo test` (final workspace) | 0 | 442 passed, 0 failed, 5 ignored; API/PostgreSQL suite: `20 passed; 0 failed` |
| `npm test` (final) | 0 | outer runner: `ℹ pass 202`, `ℹ fail 0`; security subprocess: `ℹ pass 14`, `ℹ fail 0` |

All four comparison runs included a fresh stack and recording. Node runs took
153.48 s and 153.31 s; Rust runs took 168.12 s and 154.13 s. Final Rust suite
took 140.77 s, npm suite 9.37 s. Rust metrics in the first compare include
`http_requests_total{route_kind="native",status="409"} 8`.

Final read-only cleanup checks (repository cwd), each exit 0 and empty stdout:

```sh
docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"
docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"
docker ps -a --filter name=octipus-rust-db-test- --format "{{.Names}}"
```

Dedicated Docker tools were not registered, so these inventory checks used the
permitted host shell. No arena container was touched. `git diff --check` also
exited 0. No product bug or new deviation found within this item's tested scope.

Initial test-authoring checks: `cargo fmt` exited 1 with
"error: prefix `docs` is unknown" because the new test's SQL string needed a
raw Rust string; corrected before compiling tests. A later `cargo fmt --check`
exited 1 on formatting in that test; `cargo fmt` corrected it. All executed
knowledge test runs passed. These were test-authoring defects, not product bugs.

An initial exploratory `npm run compare` was started with the background tool
without retained output/exit status. Its exit status is unknown and it is not
counted as acceptance evidence. Subsequent fresh comparisons retain stdout,
stderr and real subprocess exit codes under ignored `conformance/runs/qa37-*`.

## Coverage and limits

Contract operation coverage: knowledge **9/9**, HTTP **207/796**, WS
client-to-server **4/26**, server-to-client **6/24**, MCP **88/88**. Operation
coverage includes the three knowledge writes that remain proxied; it does not
claim those are native. No instrumented Rust line/branch coverage was measured.
The knowledge recording contains 92 passing assertions and 91 HTTP requests,
with no crash or unmatched provider request. Other recordings contain the
documented Node assertion failures; matching those is parity, not proof those
behaviours are correct.

Final targeted benchmark: 50 native list requests in **1.168672918 s** while
conformance also ran. Informational only; no Node latency or heap comparison.

`git diff --exit-code f69ae706 HEAD -- "conformance/baseline/0*.json"
"conformance/baseline/1*.json" "conformance/baseline/2*.json"
"conformance/baseline/3[0-6]*.json"` exited 0: prior recordings unchanged.
`git diff --exit-code HEAD -- src mcp-server web` exited 0: frozen Node reference
unchanged. No baseline re-recording or production-code fix by this stage.

Proxy table is unchanged by QA: personal/install list, entry and cleanup history
are native; readiness/stats/search are native only with embedding off. Shared
spaces, embedding-backed readiness/stats/search, DELETE, cleanup and index stay
with Node. Existing capability-cache timing, non-UUID internal principal and
equal-timestamp ordering deviations remain as recorded in the implementation
handoff. Embedding-backed conformance remains follow-up `a1e3b253`.
