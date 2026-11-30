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

## Parallel plan-item lanes (from 30 Nov 2026)

Pipeline `1b1a42d5` runs up to 3 plan items at once, each in its own git worktree, merged one at a time with the gates rerun on the merged tree. Each item declares `touches`; the scheduler only runs items side by side when their `touches` do not overlap.

- **Stay inside your item's `touches`.** A change outside them may conflict at merge; the item is then redone serially, which wastes a whole loop.
- **Handoffs go to `docs/handoffs/<first 8 chars of item id>.md`, one file per item.** Do not append to `docs/plans/rust-port-plan.md` or any other file under `docs/plans/`: that directory runs alone, and writing there from a lane breaks the parallel run. New Octipus defects go into your handoff under a "Known-issue candidates" heading; the coordinator moves them into `docs/plans/octipus-known-issues.md`.
- **Do not re-record conformance baselines** (`conformance/baseline/`, `*baseline*.json`) in a lane item unless the item's `touches` declares `conformance-baseline`.
- **Build output stays in your worktree** (`rust/target` there). Do not point `CARGO_TARGET_DIR` at the main checkout's `rust/target`.
