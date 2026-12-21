# Item 54 independent QA — profiles

Implementation under test: `fccd3a0f`, local branch `rust-port`.
Scope: the profiles portion of item 54. Tasks, notes and knowledge remain
separate items `770527e1`, `872c410d`, `11a4c485`. This report does not
certify completion of the original four-group umbrella.

## Test changes

`crates/octipus-tools/src/profiles.rs` adds two unit tests:

- UUID boundary lengths, misplaced separators, uppercase hex, whitespace
  and multibyte input.
- Fact projection preserves explicit nulls and timestamps, drops internal
  fields, and handles missing/non-array facts.

`crates/octipus-tools/tests/profiles_parity.rs` adds six tests:

- Closed-pool failures across all eight handlers (both get modes) must
  return exactly `Profile query failed.` without SQL or argument values.
- Twenty malformed-ID calls across the five by-ID handlers short circuit
  without a database, including SQL-shaped input and UUID boundaries.
- All eight handlers reject each of four invalid caller IDs before SQL.
- A migrated database with null facts supports add/remove/read; foreign
  name searches reveal no profile; unrelated profiles and links stay equal.
- Nine additional live Node/Rust calls cover Unicode, apostrophes,
  ID-over-name precedence, null source, empty updates, tenant isolation
  and SQL-shaped search. Both responses and final database snapshots match.
- An opt-in profile lookup benchmark checks every result, with ten warm-up
  calls and 100 timed calls including blocking-pool dispatch. No latency
  threshold can make correctness tests flaky.

Database tests use separate throwaway containers and migrated template
copies. Closed-pool tests never connect. Existing fixtures were not
re-recorded; original 36-call live comparison and recorded replay remain.
No production behavior changed.

## Commands and results

Commands below ran from `rust/` unless stated otherwise. Repeated format,
clippy and targeted test runs all exited 0.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test -p octipus-tools --test profiles_parity` (baseline) | 0 | `4 passed; 0 failed` |
| `cargo test` (workspace baseline) | 0 | 655 passed, 0 failed, 12 ignored |
| `cargo test` (final workspace) | 0 | 662 passed, 0 failed, 13 ignored, across 60 result summaries |
| `cargo test -p octipus-tools --test profiles_parity` (after first additions) | 0 | `7 passed; 0 failed` |
| `cargo test -p octipus-tools` (before extra nine-call parity test) | 0 | 77 passed, 0 failed, 4 ignored |
| `cargo test -p octipus-tools --test profiles_parity` (final targeted run) | 0 | `9 passed; 0 failed; 1 ignored` |
| `cargo test -p octipus-tools --test profiles_parity benchmark_owned_profile_lookup -- --ignored --nocapture` | 0 | `1 passed; 0 failed`; p50 453.465 µs, p95 1.14045 ms |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` (`conformance/`) | 0 | 205 passed, 0 failed; nested security suite 14 passed, 0 failed |
| `npm run lint` (`conformance/`) | 0 | `Checked 53 files`; no fixes |
| `npm run typecheck` (`conformance/`) | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` (`conformance/`) | 0 | Ratchet and native-group gates passed |

Full-run logs and exit receipts are git-ignored under `conformance/runs/i54/`:
`qa-cargo-test.*`, `qa-final-cargo-test.*`, `qa-conformance-test.*`.

## Coverage and limits

Contract scenario coverage is unchanged: HTTP 212/796 (26.6%), client WS
4/26 (15.4%), server WS 6/24 (25.0%), MCP 88/88 (100%). No Rust line/branch
coverage instrumentation was run. The nine extra calls exercise tool
handlers directly; they do not increase HTTP contract coverage.

The local benchmark measures only Rust profile lookup latency, not Node
performance parity or full-stack latency. No HTTP/WS differential compare,
full-stack web E2E, or live-model eval was run for this handler-only QA item.

Proxy ownership is unchanged: profiles is not registered on a native route;
native tool execution remains filesystem-only. Existing native-route registry
is unchanged. The implementation handoff's open deviations remain: non-boolean
`is_user_profile`, object/array string coercion, numeric fact-key equality,
and the intentional caller/error fixes for known issues 23 and 10. These
are not approved as final cutover deviations by this QA report.

No new production bug found in the exercised profiles paths. npm emitted:

```text
npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See `npm help npmrc` for supported config options.
```

This warning did not fail any conformance command. PostgreSQL migration
NOTICE messages are not test failures.

No push or GitHub action. After the final workspace run both commands below
exited 0 with empty stdout, confirming no test containers remained. No arena
container was touched. No dedicated Docker tool was registered; cleanup was
checked through the authorized host shell.

```sh
docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"
docker ps -a --filter label=octipus-conformance=1 --format "{{.ID}} {{.Names}}"
```

## Recovered inspection errors

- `ENOENT: no such file or directory, open '/home/patrice/Github Rep/octipus-rust/AGENTS.md'`:
  this repository's canonical guide is the requested `AGENT.md`, which was read.
- `ENOENT: no such file or directory, open '/home/patrice/Github Rep/octipus-rust/rust/crates/octipus-tools/tests/common/mod.rs'`:
  followed the parity test's explicit path to `octipus-api/tests/common/mod.rs`.
- `SyntaxError: Invalid or unexpected token`: corrected orchestration syntax;
  no repository command executed in those failed calls.
- `RangeError: store("plan") value has 442033 characters of JSON, more than the limit of 262144.`:
  read relevant plan sections directly instead of storing the large document.

These were inspection/orchestration errors, not test or quality-gate failures.
