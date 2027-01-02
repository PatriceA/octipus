# Testing

Use these checks to validate backend changes, public contracts and client
behavior before submitting a change.

## Rust backend

The Rust tests need no Node. Database tests use Docker with PostgreSQL and
pgvector. The Linux CI shards also install FFmpeg and Chromium (set
`OCTIPUS_TEST_CHROMIUM` to its program) and enable unprivileged user
namespaces for sandbox tests.

Run the following from `rust/` with the pinned Rust 1.101.0 toolchain and
`cargo-nextest` and `cargo-deny` installed:

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo deny check
scripts/test.sh changed
```

`scripts/test.sh` builds the same crates and features every time and chooses
only which tests run, so switching between its modes compiles nothing twice:

| Command | Runs |
|---|---|
| `scripts/test.sh changed` | the crates changed since `origin/main` |
| `scripts/test.sh 'test(/^agent_tools::/)'` | what a [nextest filter](https://nexte.st/docs/filtersets/) matches |
| `scripts/test.sh all` | everything, with CI's arguments |

`changed` leaves out the crates that use a changed crate, and tests elsewhere
that read a changed file by its path. CI runs every test
on each push, so run `all` yourself only for a change that reaches far. When a
test fails only in a full run, run that test again, not all of them.

nextest starts one Postgres for the whole run
([`test-postgres.sh`](../rust/scripts/test-postgres.sh)), and each database test
gets a migrated database of its own on it: `start_pg()` or `Pg::migrated()`.
A test that stops or configures the server, creates roles, needs a database by
name, or looks at the sessions or locks of the whole server takes a container
of its own: `start_pg_on("")` or `Pg::start()`.

See the
[nextest configuration](../rust/.config/nextest.toml) and the
[CI workflow](../.github/workflows/ci.yml). CI runs the lint checks in one
job, compiles the tests in another and runs them in four nextest jobs. The
fresh-image job exercises startup on empty volumes and checks that the
runtime image contains no Node or npm.

The desktop app is compiled for Linux and Windows on every pull request. The
[macOS check](../.github/workflows/desktop-macos.yml) runs only when
`web/src-tauri/` changes; start it by hand from the Actions page for anything
else that may break it, such as a new Rust version.

CI runs the tests through [`without-node.sh`](../rust/scripts/without-node.sh),
which fails if a test starts Node, npm or a similar program. So does
`scripts/test.sh`.

### Saved answers of the Node backend

The backend was ported from Node. Most JSON files in the crates'
`tests/fixtures/`, such as those in `node-answers/`, hold what the last Node
version (commit `1375058221fc`, in pull request #634) answered. Tests compare
Rust with them; the "pinned reference" in their comments is that version. That backend is gone, so they cannot be recorded
again: when Octipus should behave differently, change the saved answer in the
same commit and say why.

`rust/bin/octipus/tests/upgrade_from_node.rs` upgrades a database that version
left, and `embedded.rs` an embedded one.

### Temporary fixture lifetime

Keep disposable input and output in a test-owned temporary directory. Retain
its handle until readers, workers and child processes are done, then release
it during teardown. Follow [Temporary storage](TEMPORARY-STORAGE.md) and
the cleanup rules in [AGENTS.md](../AGENTS.md#leave-nothing-behind-user-standard-3-dec-2026).

## The port from Node

A harness compared the whole Rust backend with the Node backend during the
port. It was run one last time and removed in December 2026
([result](plans/remove-node-from-tests.md#step-4-remove-the-reference)). The
[port handoff](plans/rust-port-plan.md#open-items-for-the-user) lists the
intentional differences.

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
provider credentials.

### The web app on the real backend

These tests invent nothing: they drive the web app served by the shipped image, on
an empty database, with a scripted model provider. CI runs them in the fresh-image
job. There are two sets:

- `rust/crates/octipus-web-live`, in Rust. New tests go here.
- `tests/web-live`, with Playwright. Nothing is added to it.

Both need Docker and the pinned Rust with the `wasm32-wasip2` target; the Playwright
set also needs `npm ci`:

```bash
rust/scripts/web-live.sh
OCTIPUS_LIVE_RUST_ONLY=1 rust/scripts/web-live.sh   # the Rust set, without Node
OCTIPUS_LIVE_RUST_ONLY=1 rust/scripts/web-live.sh two_users   # one test of it
OCTIPUS_LIVE_RUST_ONLY=1 OCTIPUS_LIVE_NIGHTLY=1 rust/scripts/web-live.sh   # with the long ones
```

The tests named `nightly_*` take minutes, some restart the server, and pull requests
skip them. The [nightly workflow](../.github/workflows/nightly.yml) runs them. It is
also the only one that checks the image with the release profile; CI builds it without
the optimiser.

The Rust set uses the Chromium named in `OCTIPUS_TEST_CHROMIUM`, else the newest in
Playwright's cache. `cargo test` and nextest skip it, because it needs the server the
script starts.

The [script](../rust/scripts/web-live.sh) uses port 3005, because the web app has
the port of its live connection built in, and removes everything it started. The
model's answers are in `tests/web-live/model-script.json`; a request without an
answer there fails and ends up in `test-results/live-model.log`.

### Generated hostile input

`hostile.rs` in a crate gives everything there that reads data from outside cut,
mixed, repeated and changed samples. A reader may refuse them, but not panic, hang or
use up the memory. New readers belong in it.
Pull requests always use the same input (`PROPTEST_RNG_SEED`), the nightly run new
one.

```bash
cd rust
cargo test -p octipus-api --lib -- hostile::                        # as on pull requests
PROPTEST_CASES=3000 cargo test -p octipus-api --lib -- hostile::    # as at night
```

A stack overflow or a full memory ends the test without a message. With
`HOSTILE_LAST=<file>`, its input is the last one in that file.

### Long runs

Twenty invented people work on a database with 100,000 messages, 10,000 notes and 2,000
documents: chats with lost connections, a plugin, uploads, searches, schedules and every
page. Nothing the server uses may keep growing, no answer may be a 5xx, and the log
may show no error. It prints all figures. It needs Docker, runs for an hour every
night, and for a day by hand before a release.

```bash
cd rust
LONG_RUN_MINUTES=10 cargo test -p octipus --test it long_run -- --ignored --nocapture
```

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

**Last updated 2026-12-24.** Checked workflows and the port handoff.
