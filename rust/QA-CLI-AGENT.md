# CLI agent worker process QA — item #68

Implementation reviewed: `866aff474946fba4a0f5140b7c4ac5cf16cf6003` on
`rust-port`. Scope: the CLI launch, parser and subprocess layer, not the
complete agent worker or the CLI tool bridge HTTP server.

## Baseline and regressions

All Cargo commands below run from `rust/`.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo test -p octipus-tools --test cli_agent_parity` before changes | 0 | 4 passed; live Node and recorded fixture agree with Rust across 22 scenarios |
| `cargo test -p octipus-tools --test cli_agent_lifecycle` before the pipe-EOF fix | 101 | 4 passed, 1 failed: `configured timeout must cover process lifetime, even after pipe EOF: Elapsed(())` |
| `cargo test -p octipus-tools --test cli_agent_lifecycle timeout_terminates_descendants_holding_output_pipes` with PID-only signaling | 101 | 1 failed: `descendant inherited pipes must close when the run is stopped: Elapsed(())` |
| `cargo test -p octipus-tools --test cli_agent_lifecycle --test cli_agent_parity` after both fixes, before additional config checks | 0 | 8 lifecycle tests and 4 parity tests passed |
| `cargo test -p octipus-tools --test cli_agent_lifecycle -- --nocapture` with the benchmark added | 0 | 9 passed, 0 failed; 10,000 parser messages in 43.942907 ms, observational |
| `cargo test -p octipus-tools --test cli_agent_lifecycle -- --nocapture` final targeted suite | 0 | 12 passed, 0 failed; 10,000 parser messages in 21.843135 ms, observational |
| `for attempt in {1..10}; do cargo test -p octipus-tools --test cli_agent_parity || exit $?; done` | 0 | 10 consecutive successful invocations, each 4 passed; zero diff in all 22 scenarios |

Two high-severity lifecycle bugs were reproduced and fixed in `run.rs`:

1. Run a CLI that closes stdout/stderr, then remains alive
   (`exec 1>&- 2>&-; exec sleep 600`). Previously the runner left its event loop
   at pipe EOF and waited forever, bypassing its configured timeout. Process
   exit is now polled inside the loop, keeping timeout and escalation active.
2. Run a CLI that spawns a descendant retaining its output pipes
   (`sleep 600 & wait`). Previously SIGTERM/SIGKILL targeted only the parent
   PID; the descendant survived, and the runner could not finish draining its
   pipes. Both signals now target the subprocess's private process group.

The process-group change deliberately strengthens Node's POSIX behavior:
Node's worker and the transcribed peer signal only the parent PID. The
22-scenario parity fixture is unchanged; it does not cover descendants.
Reference backend directories are unchanged.

## Rust quality gates

From `rust/`, these checks exited 0 on the final source and tests:

| Command | Evidence |
| --- | --- |
| `cargo fmt --all --check` | no formatting differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | no warnings |
| `cargo deny check` | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo test --workspace --no-fail-fast` | exit 0; 889 passed, 0 failed, 20 ignored; 659.00 s |

An intermediate `cargo fmt --all --check` exited 1 for the newly added benchmark's
`eprintln!` wrapping. Formatting was corrected, and the final check exited 0.
`cargo fmt --all` also exited 0 during editing.

The initial `cargo test --workspace --no-fail-fast` invocation used the detached
runner, which discarded stdout and did not return an exit status. It is excluded
from the verification verdict. A later invocation captures output and its actual
exit code under the ignored `target/qa-item68/` directory.
The captured final execution exited 0. Its log includes the new 12-test target
and the existing 4-test CLI parity target, both passing.

## New checks

`crates/octipus-tools/tests/cli_agent_lifecycle.rs` adds 12 independent checks:

- Configured timeout after both streams close.
- Timeout cleanup of descendants holding streams, with failure-path group cleanup.
- Five-second SIGTERM-to-SIGKILL escalation for a CLI that ignores SIGTERM.
- Fail-closed handling of a permission request without a permission handler.
- Explicit empty success and cleanup of isolated runtime paths.
- Missing executable errors.
- Complete JSON at EOF without a trailing newline.
- Exact stderr tail (8,192 characters) and failure diagnostic (1,000 characters) bounds.
- A parser benchmark asserting all 10,000 answers while reporting elapsed time
  without a performance threshold.
- Native `octipus-mcp` launch configuration for Claude, Codex and Antigravity,
  with empty launch arguments and executable paths containing spaces; Claude
  config permissions are checked as `0600`.

Each check owns a temporary directory and explicit child environment. No test
uses a vendor CLI login, shared database, model provider or production service.
Lifecycle watchdogs distinguish a hung runner from a failed assertion. The
native launch checks validate configuration; they do not claim an end-to-end
vendor-to-HTTP-bridge tool call.

## Conformance gates

Commands run from `conformance/`; each exited 0:

| Command | Evidence |
| --- | --- |
| `npm test` | 205 passed, 0 failed; negative-case diagnostics are expected |
| `npm run lint` | 53 files checked, no fixes |
| `npm run typecheck` | no type errors |
| `npm run coverage` | HTTP 212/796 (26.6%); WS client 4/26 (15.4%), server 6/24 (25.0%); MCP 88/88 (100%); native-group gate passed |

All four npm commands emitted the pre-existing configuration warning:
`npm warn Unknown env config "store-dir".` The warning says this setting will
stop working in the next major npm version and points to `npm help npmrc`.

No instrumented Rust line/branch coverage was collected. The counts above
measure checks, differential scenarios and contract operations, not Rust code
coverage. No HTTP/native route ownership, baseline or normalization changed.
Full backend comparisons and full-stack Playwright were not rerun for this
subprocess-only item; they remain phase gates.

After the workspace runs, `docker ps -a --filter name=octipus-rust --format
"{{.ID}} {{.Names}}"` exited 0 and returned exactly the same 19 pre-existing
container IDs observed before the final run. No container from this stage
remains. Existing containers, including `octipus-arena-*`, were not modified.
The registered tool inventory exposed no Docker tool; this read-only inventory
used the authorized host Docker CLI through `shell__run`.

## Remaining scope

The existing follow-up items remain necessary: 3i-2 is the CLI tool bridge HTTP
server; 3i-3 is full worker wiring, including session/resume handling, steering,
budget/accounting and credential masking; 3i-4 is the remaining adapters and
shell guard. Launch/config parity plus the existing MCP client do not establish
that the entire original “workers and their MCP bridge” deliverable is complete.
