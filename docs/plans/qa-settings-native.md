# Item #32 settings native — independent QA

Date: 2026-11-25. Implementation: `681c1621`, branch `rust-port`.
Scope: item #32 only. No production code, reference backend, baseline or native
registry changes. No push or GitHub actions.

## Added tests

In `rust/crates/octipus-api/tests/pipeline_pg.rs`:

- `settings_notifications_obey_utf8_spill_boundary_and_read_your_write`:
  real HTTP writes with multibyte JSON produce settings events of exactly
  6999, 7000 and 7001 UTF-8 bytes. Raw PostgreSQL LISTEN checks the
  Node-compatible hashed channel, inline payload through 7000 and spill above
  7000, spill contents and five-minute TTL. A separate subscriber recovers
  the complete event; immediate GET, settings row and shared cache agree.
- `settings_rejections_and_delegated_batches_leave_no_partial_writes`:
  invalid enum/fraction, all-invalid batch, non-admin batch and empty batch
  preserve rows (including updated_at), cached value and settings audit count.
  Mixed batches with Node-checked or vault keys delegate the whole request
  without partially writing an otherwise native key.

Each test owns a freshly migrated disposable PostgreSQL container. No shared
mutable fixtures, random inputs, sleeps or performance thresholds were added.
Observational benchmark from the targeted run: six writes and three reads in
635.995276 ms, excluding container/migration setup. This is not a Node-vs-Rust
performance comparison or a load benchmark.

## Verification

Commands ran in the directory shown, relative to repository root.

| Directory | Exact command | Exit | Evidence |
|---|---|---:|---|
| conformance | `npm test` | 0 | 166 passed, 0 failed; nested security subprocess: 14 passed, 0 failed |
| conformance | `npm run lint` | 0 | Checked 41 files; no fixes |
| conformance | `npm run typecheck` | 0 | No diagnostics |
| conformance | `npm run coverage` | 0 | Native groups notifications, settings; settings 21/21 |
| root | `npm run contract:test` | 0 | 21 passed; two captures exit 0, all 23 SHA-256 hashes unchanged |
| rust | `cargo fmt --check` | 0 before and after additions | No diagnostics |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 before; 101 first new-test check; 0 final | New rejection test exceeded 100-line limit; extracted shared snapshot query, no suppression |
| rust | `cargo test` | 0 before and after additions | Before: 396 passed, 0 failed, 5 ignored; final: 398 passed, 0 failed, 5 ignored |
| rust | `cargo deny check` | 0 before and after additions | advisories ok, bans ok, licenses ok, sources ok |
| rust | `cargo build --release --bin octipus` | 0 | Release binary built before Rust compares |
| rust | `cargo test -p octipus-api --test pipeline_pg settings_ -- --nocapture` | 0 | 6 passed, 0 failed, 6 filtered out; both new tests pass |
| conformance | `npm run compare` | 0, 0 | Both: No differences from the baseline |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` | 0, 0 | Both: No differences from the baseline |
| root | `git diff --check` | 0 | No whitespace errors |

Rust comparison environment was passed through the runner's env argument.
Each Rust compare reports native request counts: 200=100, 400=1, 401=9,
403=1, 404=7, 422=1. Cross-group sandbox write/reset observations pass on
both backends. Baseline was not re-recorded.

Contract operation coverage: HTTP 124/796 (15.6%), WS client-to-server 4/26
(15.4%), server-to-client 6/24 (25.0%), MCP 88/88 (100%).
Settings group: 21/21 (100%). No instrumented Rust line/branch coverage ran.

Runner warning on npm commands:
`npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See npm help npmrc for supported config options.`
This warning did not change exit codes. Expected failure-path diagnostics in
conformance unit tests are followed by passing assertions, not suite failures.

## Proxy state and limits

Proxy delta from implementation: none. The nine core settings operations remain
native with the existing pre-pipeline handovers. Twelve host-bound settings
operations remain Node-owned, as do vault-backed/host-checked/Node-checked
writes, unusual bodies and reads requiring existing vault secrets. Health,
metrics and notifications stay native; everything else stays proxied.

The implementation handoff explicitly lists its existing deviations: delayed
Node hot-reload visibility; one Rust-triggered versus two Node-triggered
idempotent hot-reload calls; database-error HTTP/body differences; the internal
setup flag's direct-row behavior; concurrent initial-write upsert behavior;
and all-settings reads handing over when a vault secret exists. QA did not
expand or remove these deviations. Zero diff proves the exercised scenarios,
not every fault/concurrency state.

No new production defect found in tested scope. Final cleanup commands
`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}`
and
`docker ps -a --filter label=octipus-conformance=1 --format {{.Names}}`
both exit 0 with empty stdout. No arena containers were targeted.
