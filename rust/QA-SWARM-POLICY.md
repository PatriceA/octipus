# Item 69 swarm spawn policy QA — 2026-11-29

Scope: library policy from `a21ad54a`, on `rust-port`. No native route or
gateway wiring changes. `AGENT.md`, `AGENTS.md` and the Rust port plan govern
this work. D1–D5 remain unchanged.

## Added coverage

- `crates/octipus-agent/tests/swarm_policy.rs`: poll a spawn until its cache
  or per-user limiter is pending; assert that its duplicate is refused without
  calling either adapter again, no worker/slot/token spend/global permit exists,
  dropping the pending future releases its fingerprint, and retry succeeds.
- Same target: a cached result bypasses a zero global cap and pending per-user
  limiter, while a `spawned_by` role refusal precedes the cache. Assert no
  worker, graph child, slot or spend on either path.
- Same target: replace the global-cap test's 50 ms scheduling assumption with
  waiting for all 27 refused contenders before releasing three admitted workers.
  This prevents late contenders from acquiring permits after workers finish.
- `crates/octipus-agent/tests/swarm_policy_parity.rs` and
  `swarm-policy-peer.ts`: four additional Node operations call the real
  `lookupCacheHit` with a controlled repository seam: hits in two sessions,
  miss, and lookup failure. Compare session/hash query arguments and the full
  result fields currently represented by this library, including original kind,
  token spend, duration, notes and output. Node also checks the cache-hit counter
  is incremented exactly once on a hit. The Rust persistence adapter is outside
  this item; this is not a database cache integration test.
- `tests/fixtures/swarm-policy.json`: append those four Node results. Existing
  69 operations are preserved; 73 operations now compare against Node and the
  fixture. No backend conformance baseline or normalization was changed.
- Manual ignored microbenchmarks: 100,000 global admit/refuse/release cycles
  and 1,000 full library policy/cache-miss/worker cycles, with correctness
  assertions and no wall-clock pass/fail thresholds.

Existing tests continue to cover successful execution, invalid roles and guarded
input, zero caps, exhausted budgets, tenant/session isolation, cache errors,
failure/retry, role limits, and concurrent global/per-user bounds.

## Verification

Commands below run from `rust/` unless stated otherwise.

| Command | Exit | Observed result |
|---|---:|---|
| `cargo test -p octipus-agent --test swarm_policy --test swarm_policy_parity` (baseline) | 0 | 8 behaviour + 3 parity passed |
| Same command, after first new assertions | 101 | 9 passed, 1 failed, 1 ignored; expected role note lacked `spawn_child refused:` prefix |
| Same command, final source | 0 | 10 behaviour + 3 parity passed, 2 manual benchmarks ignored |
| `RECORD_SWARM_FIXTURE=1 cargo test -p octipus-agent --test swarm_policy_parity rust_matches_node` | 0 | 1 passed; appended cache results recorded from Node |
| `cargo fmt --all --check` | 0 | No formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | No warnings |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --no-fail-fast` | 0 | 906 passed, 0 failed, 22 ignored; captured log contains 81 target summaries |
| `cargo test -p octipus-agent --test swarm_policy benchmark_global_admission -- --ignored --nocapture` | 0 | 1 passed; 100,000 cycles in 8.22588 ms (debug build, observational) |
| `cargo test -p octipus-agent --test swarm_policy benchmark_spawn_policy -- --ignored --nocapture` | 0 | 1 passed; 1,000 policy/cache-miss/worker cycles in 62.961128 ms (debug build, observational) |
| `for qa_round in $(seq 1 20); do cargo test -p octipus-agent --test swarm_policy concurrent_spawns_never_exceed_the_global_cap --quiet || exit $?; done` | 0 | 20 consecutive invocations: each 1 passed, 0 failed |
| `npm test` (`conformance/`) | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` (`conformance/`) | 0 | 53 files checked, no fixes |
| `npm run typecheck` (`conformance/`) | 0 | No diagnostics |
| `npm run coverage` (`conformance/`) | 0 | Native-group coverage gate passed |
| `node_modules/.bin/tsc -p rust/target/qa-item69/tsconfig.json --noEmit` (repository root) | 0 | Peer-specific config extends root TS config; no diagnostics |

The role-note failure was a new test expectation error, corrected to the actual
refusal contract. No production code changed. Conformance commands emit npm's
existing `Unknown env config "store-dir"` warning and still exit 0.
After adding the full policy benchmark, `cargo fmt --all --check` exited 1
for one long `eprintln!`; `cargo fmt --all` exited 0 and corrected it.

The first detached full workspace invocation discarded stdout/stderr and did
not return an exit code. It is excluded from the verdict. After it exited, the
same command ran again with output captured to `target/qa-item69/workspace.log`
and its actual exit code written to `target/qa-item69/workspace.exit` (`0`).
The final source was unchanged throughout the captured run. Target files are
local ignored evidence, not deliverables required to run the committed tests.

## Coverage and limits

Contract coverage: HTTP 212/796 (26.6%), WS client-to-server 4/26 (15.4%),
WS server-to-client 6/24 (25.0%), MCP 88/88 (100.0%). No instrumented Rust
line/branch coverage percentage was collected.

Proxy table and native-route registry are unchanged. Full-stack web E2E and
full backend differential comparisons are outside this library QA run; the
Node policy peer is the parity evidence here. Gateway integration, persistent
cache/limiter adapters and events retain their existing owners. The original
handoff's deviations (failed-hash cleanup fix, atomic global admission,
opt-in user limit, cache error mapping) remain explicit.

Final test-container inventory contains only the 19 pre-existing
`octipus-rust-db-test-*` containers created before this stage. Stage-created
containers were removed by the suites. No `octipus-arena-*` container was
modified. No pushes or GitHub actions were performed.
