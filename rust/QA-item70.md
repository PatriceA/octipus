# Item #70 QA: swarm routing, scorers and contract retries

Scope: implementation `546f0e36` on local `rust-port`. No native route switch,
Node reference edit, fixture re-recording, push or GitHub action.

## Added tests

`crates/octipus-agent/tests/swarm_routing.rs` adds five tests through the
public `spawn_child_routed` entry point and fake-provider seam:

- Zero contract retries: keep the first scorer failure, charge its spend,
  never invoke the available successful retry or backup.
- Disabled backup: provider quota remains final without a resolver lookup.
- Backup then contract retry: both later attempts stay on the backup model,
  retry uses a distinct node and feedback, receipt passes, all three attempts
  charge the parent (37 used + 40 discarded = 77).
- Unrelated user-quota error during contract retry: retain the original gate
  diagnosis and receipt, charge the discarded retry, stop before another run.
- Observational benchmark: 100 independent primary successes with scorers;
  each asserts one worker run, no backup lookup, no discarded spend and a
  released slot. No machine-dependent timing threshold. Observed 88.695495 ms
  for the 100 operations, including test setup, in the targeted run.

Each test owns its root, backup resolver, run log and counters. No shared
mutable state, network model, sleep or external provider is used. Existing
parity scenarios cover invalid scorer inputs, Unicode/regex/JSON boundaries,
non-retryable failures, remaining-token/wall boundaries and cancellation.
These tests exercise library components together; no HTTP endpoint changed.

## Verification

Commands below run from `rust/` unless noted. Exit codes are process results,
not inferred from inspection.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test -p octipus-agent --test swarm_routing --test swarm_routing_parity` (baseline) | 0 | 7 behaviour + 3 parity tests passed |
| Same command after four edge tests | 0 | 11 behaviour + 3 parity tests passed |
| `cargo test -p octipus-agent --test swarm_routing --test swarm_routing_parity -- --nocapture` (final) | 0 | 12 behaviour + 3 parity tests passed; 113 live Node/recorded fixture results matched |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile; no warnings |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --no-fail-fast` | 0 | 922 passed, 0 failed, 22 ignored across 83 target/doc-test summaries |
| `npm test` (`conformance/`) | 0 | `tests 205`, `pass 205`, `fail 0` |
| `npm run lint` (`conformance/`) | 0 | Checked 53 files; no fixes |
| `npm run typecheck` (`conformance/`) | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` (`conformance/`) | 0 | HTTP 212/796; WS 4/26 + 6/24; MCP 88/88; native-group ratchet passes |
| `git diff --check` (repository root) | 0 | No output |

Full workspace stdout/stderr is in the ignored local
`target/qa70-workspace.log`; `target/qa70-workspace.exit` contains `0`.
The 22 ignored entries are opt-in benchmarks and four parity child-process
entry points. The first detached invocation did not expose output or an exit
code; it is not counted as a verified gate. The logged invocation waited for
it to finish, then ran the final sources with default parallelism.

Conformance emits `npm warn Unknown env config "store-dir". This will stop
working in the next major version of npm. See \`npm help npmrc\` for supported
config options.` All four commands still exit 0. Negative harness cases also
print expected failure diagnostics while their assertions pass.

## Limits and deviations

No new product bug found by the targeted tests. Existing item #70 deviations
remain as documented in the plan: cancellation is stricter than Node for
crash/backup attempts; regex engine error suffixes, surrogate truncation and
JSON parser edges differ; retry node persistence and call-graph registration
are deferred. `ScorerHost`/parsing and primary-lane registry integration remain
owned by `d7342288` and `887b9ff4`. No change to decisions D1–D5.

Coverage numbers above measure contract scenarios, not instrumented Rust code
coverage. No Rust line/branch percentage or end-to-end native routing claim
is made. Proxy table unchanged.

## Resource cleanup

Final `docker ps -a --filter label=octipus-conformance=1 --format
"{{.Names}}"` exits 0 with empty output. The equivalent
`label=octipus-rust-test=1` query exits 0 with 19 older containers:
`octipus-rust-db-test-2478940-{0..5}` (2026-11-29 00:44 CET),
`octipus-rust-db-test-cron-4169882-0` (2026-11-28 18:11 CET),
`octipus-rust-db-test-cron-3843810-{0..5}` (2026-11-28 07:29 CET), and
`octipus-rust-db-test-2403948-{0..5}` (2026-11-27 22:35 CET).
Creation times were returned by `docker ps` using `{{.CreatedAt}}` and
all predate this stage (2026-11-29 after 07:09 CET). No stage-owned labelled
containers remain. Older containers were left untouched; ownership-safe
cleanup already belongs to plan item `3437be9a`. No arena container touched.
