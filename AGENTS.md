# Agent instructions for the octipus-rust port

Read `docs/plans/rust-port-plan.md` (§7 Execution model, §8 Decisions) before working on the Rust port.

## Rust verification gates

Run from `rust/`, each must exit 0:

- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features -- -D warnings`
- `cargo deny check`
- `cargo test --workspace --no-fail-fast`, with default parallelism.

Do not run the full workspace with `--test-threads=1`. A serial full run takes longer than a stage's 30-minute command limit, and the timeout pauses the pipeline. `browser_parity` already serializes its own Chromium runs. Run one test target serially only when that target's own investigation needs it.

Conformance gates run from `conformance/`: `npm test`, `npm run lint`, `npm run typecheck`, `npm run coverage`.

## Pipeline walker: serial and lane paths

`rust/crates/octipus-agent/src/pipeline_walk.rs` has two execution paths for plan items: the serial walker and parallel lanes (`run_lanes` / `walk_lane` / `merge_lane`, module `pipeline_lanes.rs`), merged into `rust-port` at `c737ecd9`. Lanes are the Rust side of the parallel pipeline feature that is also live in Node (`src/core/agent/pipeline-lanes.ts`, upstream `8d5b391c`). Any item that changes the walker must keep both paths equal: a gate, checkpoint, approval, decision, budget or skip rule added to one path is added to the other, with a test in `tests/pipeline_lanes.rs` next to the serial or parity test. Do not port the lane feature again; read the "Parallel plan-item lanes" section of `docs/plans/rust-port-plan.md` first.
