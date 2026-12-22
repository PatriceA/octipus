# Persona native QA — item 33

Verified implementation `24fbcc67` on local `rust-port`, 2026-11-25.
Result: acceptance checks met with the existing skills-snapshot flake reproduced once.
This stage adds tests only; production persona behavior and the baseline are unchanged.

## Added tests

- `rust/crates/octipus-api/src/routes/persona.rs`: two unit tests check UTF-16 name limits, absent versus null fields, wrong JSON types, required fields, object bodies, JavaScript whitespace splitting (BOM, NBSP, line separator, NEL), and empty versus whitespace-only values.
- `rust/crates/octipus-api/tests/pipeline_pg.rs`: one isolated Postgres lifecycle test exercises all ten persona operations through the real router with Node unavailable. It checks authentication, non-mutating initial reads, persisted names/tone/appearance/facts/arms, user isolation, reset, 40/42-unit names, 280/282-unit facts, short and whitespace-only facts, closed appearance objects, invalid/fractional/out-of-range indices, negative zero, and custom-role/escaped-path delegation.
- The lifecycle test measures 32 native GETs without a timing assertion. Full-suite output: `persona native GET benchmark: 32 requests in 827.463308ms (debug build, isolated Postgres)`. This is diagnostic timing under concurrent tests, not Node/Rust performance parity or a release benchmark.

Each integration test owns a disposable database and container. No shared mutable fixture or wall-clock pass/fail threshold was added.

## Executed checks

Commands below use repository-relative working directories. Every exit is from the actual runner or its saved exit-status file.

| Cwd | Command | Exit | Evidence |
|---|---|---:|---|
| rust | `cargo test` (baseline, before edits) | 0 | All test-result summaries successful |
| conformance | `npm test` (baseline and final) | 0, 0 | Each run: 166 passed, 0 failed; nested security suite: 14 passed |
| rust | `cargo test -p octipus-api --lib routes::persona::tests` | 0 | 7 passed, 0 failed |
| rust | `cargo test -p octipus-api --test pipeline_pg persona_lifecycle_boundaries_and_isolation_against_postgres -- --nocapture` | 0 | 1 passed, 0 failed |
| rust | `cargo fmt --check` | 0 | No formatting errors |
| rust | `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| rust | `cargo test -- --nocapture` (final) | 0 | 406 passed, 0 failed, 5 ignored, summed across test-result summaries |
| rust | `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| conformance | `npm run lint` | 0 | 42 files checked |
| conformance | `npm run typecheck` | 0 | No TypeScript errors |
| conformance | `npm run coverage` | 0 | Native-group gate passes; persona 10/10 |
| conformance | `CONFORMANCE_TARGET=node npm run compare` (twice) | 0, 0 | Each: all 34 recordings match; `No differences from the baseline` |
| conformance | `CONFORMANCE_TARGET=rust npm run compare` (three attempts) | 1, 0, 0 | First: known skills snapshot shift; next two: all 34 recordings match, zero diff |
| root | `npm run contract:check` | 0 | TypeScript + Biome; 13 files checked |
| root | `npm run contract:test` | 0 | 21 passed; two captures exit 0 with all 23 hashes unchanged |
| root | `npm run typecheck` | 0 | No TypeScript errors |
| root | `npm run lint` | 0 | 2028 files checked |
| root | `npm run catalog:check` | 0 | `Catalog is current.` |
| root | `npm run test:reference` | 0 | 15121 passed, 236 skipped; 1235 files passed, 20 skipped; 423.49 seconds |
| root | `git diff --check` | 0 | No whitespace errors |
| root | `git diff --exit-code 24fbcc67 -- src/ mcp-server/ web/` | 0 | Frozen reference directories unchanged |

`cargo fmt` was run twice while adding tests; both exited 0.
Raw background logs and corresponding `.exit` files remain ignored under
`conformance/runs/qa33-*`. No dependency installation was needed. Registered
tools did not expose `run_test_container`; existing host runners executed these checks.

## Coverage and ownership

Contract coverage: HTTP 134/796 (16.8%), WebSocket client→server 4/26,
server→client 6/24, MCP 88/88. Persona: 10/10 (100%). Rust line/branch
coverage was not measured.

The native registry lists `notifications`, `persona`, and `settings`.
QA changes no ownership. Implementation delta retained from item 33:

| Persona operations | Owner |
|---|---|
| GET/PATCH /api/persona; GET /presets; PUT /appearance; POST /facts; DELETE /facts/{idx}; POST /reset; GET /arms | Rust, subject to documented request handovers |
| PUT/DELETE /api/persona/arms/{role} | Rust for built-in roles; Node for other roles |

Percent-escaped persona paths remain proxied. JSON-reading routes hand over
unsupported content types, malformed JSON, absent Content-Length, and bodies
above 1 MiB. Those exceptions remain as documented in the implementation handoff.

## Findings and limitations

No new persona defect was reproduced by these tests.

Existing harness reliability finding (medium): Rust compare attempt 1 exited 1
on `17-recurring-tasks.json` and `18-chat.json` only. The skills digest shifted
from `b5eb26997cbae1fe` to `76e74128c3b15d68` one recording earlier, with
`$.db.skills.rows` correspondingly present/absent. Persona recording matched in
all three attempts. Symptom and hashes match existing pending plan item
`2b5f441e-e79e-4731-a419-71f1d7f7c420`; no duplicate item or out-of-scope
repair was made. Reproduction command: `CONFORMANCE_TARGET=rust npm run compare`
from `conformance/`; intermittent, not a deterministic persona failure.
Attempts 2 and 3 exited 0. No baseline was re-recorded.

Known implementation deviations remain: captured preset/role data can drift
until recaptured; malformed non-string profile facts can produce a native 500;
profile-read failures fall back to the base persona; write failures return 500;
timestamps use Rust's millisecond clock. The consistency audit marks persona
NATIVE-SAFE with no side effects beyond rows.

The committed comparison baseline contains known failing legacy assertions;
zero diff proves unchanged recorded behavior, not that every legacy assertion
passes. Full-stack web Playwright, decision evals, and the whole MCP binary
suite were not rerun for this persona test-only stage.

Both final container listings exited 0 with empty stdout:
`docker ps -a --filter label=octipus-rust-test=1 --format {{.Names}}` and
`docker ps -a --filter label=octipus-conformance=1 --format {{.Names}}`.
Test runners removed their containers. No arena containers were touched.
No push, GitHub action, or main-checkout change was made.
