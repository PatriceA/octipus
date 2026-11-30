# Item #77 lane metadata QA

Scope: human-input field metadata and stop-event provenance, on `rust-port`
starting at `6631bb8b`. This supplements the earlier item #77 QA already in
the plan; later item #78 changes are preserved.

## Regression added

`crates/octipus-agent/tests/pipeline_lanes.rs` records complete `Ask::Human`
payloads and tests three configurations: no fields, a single Unicode-labelled
choice, and multiple fields mixing choice, empty options and absent options.
Each configuration runs two independent lanes. A's first question expires;
B finishes, then resume asks A again with identical metadata without rerunning
Implement. Assertions pin title, question, options and fields, and ensure the
two items' payloads stay distinct. Each run owns temporary git repositories;
the test owns a throwaway migrated Postgres, removed by its fixture.

## Verification

Commands run from `rust/` unless stated otherwise.

| Command | Exit | Result |
|---|---:|---|
| `cargo test -p octipus-agent --test pipeline_walk_parity -- --ignored` (baseline) | 0 | 2 passed, 0 failed, 55.99 s |
| `cargo test -p octipus-agent --test pipeline_lanes human_metadata_survives_lane_timeout_and_resume -- --exact` | 0 | 1 passed, 0 failed, 12.94 s |
| `cargo fmt --all --check` | 0 | No differences |
| `cargo clippy --workspace --all-targets --all-features -- -D warnings` | 0 | No warnings |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 1016 passed, 0 failed, 29 ignored across 94 targets |
| conformance `npm test` | 0 | 236 passed, 0 failed |
| conformance `npm run lint` | 0 | 59 files checked |
| conformance `npm run typecheck` | 0 | No errors |
| conformance `npm run coverage` | 0 | HTTP 218/796 (27.4%), WS 26/26 + 24/24, MCP 88/88 |

The Octipus codemode wrapper returned `Execution timed out after 300000 ms`
and reported its nested shell call finished afterwards. The actual Cargo
process completed successfully: the shell wrote exit code `0` to
`conformance/runs/item77-qa-lanes-cargo-test.exit`; its matching `.log`
contains all 94 successful target summaries. Both files were read back,
and the counts above were summed from those summaries. This was a wrapper
timeout, not a Cargo test failure.

Short output excerpts: parity `2 passed; 0 failed`; new lane target
`1 passed; 0 failed`; conformance `tests 236`, `pass 236`, `fail 0`.
Conformance's existing observational benchmarks also ran (1000 recorder
pauses: 4.08 ms; 1000 normalization/diff records: 25.62 ms). These carry no
machine-dependent thresholds. npm printed its existing
`Unknown env config "store-dir"` warning; Node printed its localStorage
experimental warning. Negative-fixture error messages were expected assertions.

Post-run Docker inventory exactly matches the 33 pre-existing labelled
containers (newest created 08:30 CET, before this stage). Fixtures removed
all containers created here. No arena container was touched.

The baseline parity target contains 39 scenarios: 34 compare Node and Rust
in full; five retain item #78's explicit known-issue-#30 deviation after
plan-approval resume. Item #77 metadata and interruption comparisons remain
unchanged. No native route or runtime implementation changed.

Coverage is contract-operation coverage, not Rust source coverage. Production
approval-adapter wiring, template-to-StageSpec copying, gateway emission and
stop watchdog/replay cancellation remain outside this walker-boundary test.
No production approval-flow performance claim is made.
