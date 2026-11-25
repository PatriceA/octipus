# Item 2a-2 security QA — 2026-11-25

Scope: independently test implementation commit `9da7c4e4` on `rust-port`.
No routes go native. No production implementation changes were needed.

## Added checks

- `rust/crates/octipus-security/tests/auth_fixtures.rs`: six tests for TOTP
  15/16/64/65-byte secret boundaries, lowercase base32, invalid-attempt
  immutability, isolated backup-code consumption persisted through encryption,
  authenticated malformed JSON, trailing encrypted-column fields, signed
  passkey zero/max counters, presence/backup flags, CBOR extension framing,
  every truncated fixed header, and missing attestation/extension payloads.
  Includes observational TOTP/passkey/SAML verification benchmarks.
- `rust/crates/octipus-security/examples/security_artifacts.rs` and
  `conformance/test/security.test.ts`: Node decrypts a Rust-generated TOTP
  record, matches its codes at six explicit epochs (including step boundaries),
  verifies them with otplib, matches its Unicode enrollment URI and rejects a
  tampered authentication tag. This adds the missing Rust-to-Node TOTP check.

New assertions use local data and explicit epochs. Signatures on altered
authenticator data use the public contract test seed, so successful flag and
counter checks exercise signature verification too. Generated enrollment data
is checked against Node for the same input; no uniqueness or elapsed-time
assertions can fail randomly. Tests do not share mutable records or databases.

## Verified commands

All paths below are relative to `/home/patrice/Github Rep/octipus-rust`.

| cwd | Command | Exit | Evidence |
|---|---|---|---|
| rust | `cargo test --quiet` (baseline) | 0 | 203 passed, 1 ignored; auth_fixtures 11 passed |
| rust | `cargo fmt --check` (baseline and final) | 0 | No output |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` (baseline and final) | 0 | Finished dev profile |
| rust | `cargo deny check` (baseline and final) | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| root | `npm run contract:check` | 0 | 10 files checked, no fixes |
| root | `npm run contract:test` | 0 | 21 passed; two captures exit 0 with 22 SHA-256 hashes unchanged |
| conformance | `npm test` (baseline and final) | 0 | Top-level `tests 157`, `pass 157`, `fail 0`; security subprocess grew from 13 to 14 passing tests |
| conformance | `npm run lint` (baseline and final) | 0 | 36 files checked, no fixes |
| conformance | `npm run typecheck` (baseline and final) | 0 | No diagnostics |
| conformance | `npm run coverage` (baseline and final) | 0 | Coverage ratchet unchanged; no native groups |
| rust | `cargo test -p octipus-security --test auth_fixtures -- --nocapture` | 0 | `17 passed; 0 failed` |
| rust | `cargo test --quiet` (final) | 0 | 209 passed, 0 failed, 1 ignored; auth_fixtures 17 passed |
| root | `git diff --check` | 0 | No output |

Formatting command `cargo fmt` exited 0. Before fixes, the added Node test
passed at runtime but `npm run typecheck` exited 1:
`test/security.test.ts(202,34): error TS2345: Argument of type 'string' is not assignable to parameter of type 'Buffer<ArrayBufferLike>'.`
Fixed by supplying `Buffer.from(CONTRACT_ENV.MASTER_KEY)`.
Exporter expansion initially made Clippy exit 101:
`error: this function has too many lines (109/100)`.
Extracted `totp_artifacts`; the final four Rust gates pass without lint exemptions.
No failing behavioral assertion was observed. The conformance runner prints
intentional negative-case errors; its actual summary and exit code are passing.
Npm emits the existing nonfatal warning about unknown env config `store-dir`.

## Acceptance and limits

- Node-era TOTP/passkey fixtures and all 25 SAML verdicts pass in Rust.
- Existing replay, clock-skew and bad-signature checks pass; new signed
  counter/flag and persistence tests extend their boundary coverage.
- All four Rust gates exit 0 on the final test changes.
- Contract coverage: HTTP 111/796 (13.9%), WS client-to-server 4/26 (15.4%),
  WS server-to-client 6/24 (25.0%), MCP 88/88 (100.0%). These are operation
  coverage numbers, not line/branch coverage. No instrumented Rust or JS
  line/branch coverage was collected.
- Benchmark observations from the focused debug test run: 100 TOTP checks
  5.019858 ms; 100 passkey checks 16.526605 ms; 10 SAML checks 10.788935 ms.
  No Node performance comparison or route latency claim follows from these.
- Documented implementation deviations remain open: limited passkey algorithm
  support and SAML C14N/certificate/date/schema differences. Fixture success
  does not establish parity beyond tested inputs. Registration/options and
  SAML metadata/AuthnRequest remain separate plan items.
- No route/API tests were added: this item exports security primitives only.
  The existing cross-component fixture suite and new Rust-to-Node TOTP test
  exercise its integration boundary. Full web E2E and backend comparisons
  were not run for this primitive-only item.

Proxy table unchanged; no native contract groups. `git diff --name-only -- src
mcp-server web contract conformance/coverage.json` returned empty output.
No push or GitHub action performed. Final `docker ps -a` checks filtered
separately by `label=octipus-rust-test=1` and `name=octipus-rust-db-test-`
both exited 0 with empty stdout; no test containers remain. No arena container
was touched.
