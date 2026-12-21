# Item 67: codemode cancellation QA

Scope: D2 codemode on local `rust-port`, starting at `7ac9a30a`. The earlier
codemode implementation and six independent QA tests were already committed;
this stage adds one missing host-boundary regression. Worker/WS wiring remains
outside this item.

## Added regression

`crates/octipus-tools/tests/codemode_boundaries.rs` adds
`cancellation_drains_pending_host_calls_and_rolls_back_storage`:

- A private host fixture blocks a nested call until explicitly released.
- Notifications establish dispatch before cancellation, without sleeps. Polling
  the cancelled execution must remain pending until the host finishes.
- Both a successful late call and a fatal late host error are exercised.
- Completed host effects remain; cancelled script storage writes roll back.
- Fatal host errors propagate verbatim, overriding the cancellation wrapper.
- A fresh cancellation token lets the same handler read its original storage.
- A ten-second outer watchdog bounds hangs; no shared DB, network or credentials
  are involved in this regression.

Existing tests retain happy-path dispatch, invalid/routed arguments, alias
collisions, VM isolation, UTF-8 source boundaries, output/storage/heap limits,
timeouts, cancellation, untrusted media, and the 20-start VM benchmark. The
43-case Node fixture is unchanged. No production implementation changed.

## Executed checks

Commands below ran from `rust/` unless prefixed with `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test codemode_boundaries` before edits | 0 | 19 passed, 0 failed |
| `cargo test -p octipus-tools --test codemode_boundaries cancellation_drains_pending_host_calls_and_rolls_back_storage` | 0 | 1 passed, 0 failed, 19 filtered out |
| `cargo fmt --check` initially | 1 | Formatter requested multiline formatting for one new assertion |
| `cargo fmt` | 0 | Applied requested formatting |
| `cargo fmt --check` after formatting | 0 | Clean |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --no-fail-fast -- --test-threads=1` | 0 | 863 passed, 0 failed, 20 ignored across 76 target summaries; codemode 20/20, browser parity 9/9 |
| `env PATH=/nonexistent ./target/debug/deps/codemode_boundaries-4413abc8839d4495 --test-threads=1` | 0 | 20 passed, 0 failed; includes 43-case Node fixture comparison |
| Restricted-PATH offline compilation (exact command below) | 0 | Recompiled octipus-tools in 6.31 seconds; cached dependencies reused |
| `conformance/`: `npm test` | 0 | 205 passed, 0 failed; nested security process: 14 passed, 0 failed |
| `conformance/`: `npm run lint` | 0 | Checked 53 files; no fixes |
| `conformance/`: `npm run typecheck` | 0 | No type errors |
| `conformance/`: `npm run coverage` | 0 | Coverage ratchet passed |
| `git diff --check` from repository root | 0 | No whitespace errors |

All four npm commands emitted the existing warning:

> npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See `npm help npmrc` for supported config options.

Expected negative-case diagnostics in the harness output do not represent
failing tests; its runner reported zero failures.

Offline compilation command (line wrapping only):

```sh
/usr/bin/env \
  PATH=/home/patrice/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin \
  RUSTC=/home/patrice/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc \
  /home/patrice/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/cargo \
  rustc --offline -p octipus-tools --lib -- -C debuginfo=1
```

Captured output and exit record: `target/qa67-codemode-node-free-build.log`
and `target/qa67-codemode-node-free-build.exit` (`0`). This recompiles the
library with existing dependencies; it is not a clean build of all dependencies.
An earlier background launch with PATH changed on the launcher returned no PID
or captured exit result. Its log read failed with
`ENOENT: no such file or directory, open '/home/patrice/Github Rep/octipus-rust/rust/target/qa67-codemode-node-free-build.log'`.
That launch is excluded from verification. The successful launch above applies
the restricted environment to the compiler child using `/usr/bin/env`.

## Coverage and scope limits

Fresh contract inventory: HTTP 212/796 (26.6%), client WS 4/26 (15.4%), server
WS 6/24 (25.0%), MCP 88/88 (100%). These measure conformance scenarios, not Rust
line/branch coverage. Instrumented Rust coverage was not collected. Recorded
Node fixture comparison covers 43 cases; no new live Node baseline was recorded.
Full-stack web E2E and agent-worker integration were not run for this library
item. Proxy table and native-route registry are unchanged.

The direct binary test proves codemode runs without Node/npm on PATH. The
vendored JavaScript prelude remains embedded using `include_str!`, as D2
requires. This does not claim the still-proxied backend is Node-free.

Existing implementation deviations remain unchanged: uncatchable OOM handling,
serde_json wording for option JSON errors, the 128-level argument nesting limit,
and lone-surrogate replacement with U+FFFD. Worker integration, including
embedding ranking through `CodemodeHost::rank_tools`, remains a separate item.

## Final gate and cleanup

The full workspace command above completed without filtering any target. Raw
output is `target/qa67-codemode-workspace.log`; its captured exit record is
`target/qa67-codemode-workspace.exit` (`0`). All four Rust quality gates passed
against the added regression. No product failure was found in these checks.

Registered dedicated Docker tools were not exposed to this worker; the cleanup
audit used the registered shell tool. From the repository root,
`docker ps -a --filter name=octipus-rust --format "{{.ID}} {{.Names}} {{.CreatedAt}}"`
exited 0. Only the same 13 pre-existing Rust test containers remained: six
`2403948-*`, six `cron-3843810-*`, and `cron-4169882-0`, all created before this
stage. No stage fixture container remained. No arena container was changed.

Deliverable changes are the regression and this report. Node reference
directories, web/TUIs, proxy table, native-route registry and D1–D5 are unchanged.
No push, GitHub action, plugin-store work or main Octipus checkout access occurred.
