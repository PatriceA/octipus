# Testing

Use these checks to validate backend changes, public contracts and client
behavior before submitting a change.

## Rust backend

From the repository root, prepare the frozen Node reference with
`bash conformance/scripts/node-reference.sh`. Use Node 26.15.1 for the
reference. Some parity tests skip if the reference is absent. Database tests
use Docker with PostgreSQL and pgvector. The Linux CI shards also install
FFmpeg and Chromium and enable unprivileged user namespaces for sandbox tests.

Run the following from `rust/` with the pinned Rust 1.96 toolchain and
`cargo-nextest` and `cargo-deny` installed:

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo deny check
cargo nextest run --workspace --no-fail-fast
```

For a targeted run, use `cargo nextest run -p octipus-api`. See the
[nextest configuration](../rust/.config/nextest.toml) and the
[CI workflow](../.github/workflows/ci.yml). CI runs the lint checks in one
job and partitions the workspace tests across four nextest jobs. The
fresh-image job exercises startup on empty volumes and checks that the
runtime image contains no Node or npm.

### Temporary fixture lifetime

Keep disposable input and output in a test-owned temporary directory. Retain
its handle until readers, workers and child processes are done, then release
it during teardown. Follow [Temporary storage](TEMPORARY-STORAGE.md) and
the cleanup rules in [AGENTS.md](../AGENTS.md#leave-nothing-behind-user-standard-3-dec-2026).

## Contracts and full-stack tests

The [conformance harness](../conformance/README.md) compares the Rust
implementation with the frozen reference. Its checks cover HTTP, the
WebSocket gateway and MCP. Review the [port handoff](plans/rust-port-plan.md#open-items-for-the-user)
for intentional differences and the recorded gate.

The final port gate recorded 3,379 passing nextest tests, 524 passing
conformance tests, coverage of 797/797 HTTP operations, 26 client-to-server
and 24 server-to-client WebSocket message shapes, and 88/88 MCP tools.
The full-stack end-to-end gate recorded 83 passing tests.

## Clients

Client CI uses Node 24.24.0. From the repository root:

```bash
npm ci
npm run typecheck
npm run lint
npm test
```

`npm run test:tui` narrows the run to terminal client suites. For web
end-to-end tests, install Chromium with `npm run test:web:install` and
run `npm run test:web`. See the [Playwright configuration](../playwright.config.ts)
and the [web E2E workflow](../.github/workflows/web-e2e.yml) for runtime
setup. The [desktop guide](DESKTOP.md) covers Tauri prerequisites.

The default browser suite serves a production Vite build on port 3017 and
stubs API requests in Chromium. It can run without a backend, database or
provider credentials. The conformance full-stack suite uses a real Rust
backend with a fake provider. See [the full-stack instructions](../conformance/README.md).

## Model evaluations

Use `octipus eval --help` for the native harness options. For example,
`octipus eval --suite routing --no-save` selects the routing suite in
[`eval/routing.yaml`](../eval/routing.yaml). Report the model and results for
live evaluation runs.

## Documentation website synchronization

Run `node --test scripts/sync-website-docs.test.mjs` to validate the
docs publisher. To compare against a separate website checkout, run
`node scripts/sync-website-docs.mjs /path/to/octipus-website --check`.

## Code scanning

The [CodeQL workflow](../.github/workflows/codeql.yml) scans the JavaScript
and TypeScript targets and allows 30 minutes per scan. Check GitHub's result
processing step when investigating a timeout after SARIF upload.

**Last updated 2026-12-21.** Checked workflows and the port handoff. The recorded port gates were not rerun.
