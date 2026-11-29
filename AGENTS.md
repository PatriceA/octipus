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
