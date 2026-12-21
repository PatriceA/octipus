# Item #50 independent QA — 2026-11-26

Scope: executor core and the personal-workspace filesystem group at
`5049278d5d9447531a88f43b580cd9c9a09ff841`, branch `rust-port`.
No production code or Node reference directory changed.

## Tests added

- `crates/octipus-tools/tests/executor_edges.rs` (six tests): missing/null
  required parameters stop dispatch; falsy supplied values are preserved;
  binary-blob thresholds at 1023/1024/1025 characters; exact 50,000 UTF-16-unit
  output boundary; top-level metadata stripping; failure text; extra-root
  component boundaries and symlinked missing descendants; isolation between
  users and workspace segments; concurrent append integrity (16 distinct
  records, order-independent assertion); 1,000 validated read round trips.
- `crates/octipus-tools/tests/filesystem_parity.rs` (two tests): 15 extra
  Node/Rust calls cover Unicode/CRLF edits, literal JavaScript replacement
  tokens, overlapping matches, falsy encodings, refused copy/move destinations,
  NUL paths, and empty replacement. Responses and resulting trees agree.
  A second regression checks that different invalid UTF-8 bytes remain
  distinguishable in the tree oracle.

Fixtures use private temporary directories. Concurrency assertions compare
record sets rather than scheduling order. Performance timing has no pass/fail
threshold. Existing fake-provider agent-loop integration also ran.

## Issue found and fixed

Medium severity, test oracle: `World::tree` used `String::from_utf8_lossy`, so
binary changes could disappear in parity checks. Reproduce by writing `[0xff]`
and `[0xfe]` to the same fixture file and comparing snapshots: both became
the same replacement character. The oracle now records raw byte vectors.

With the original comparison temporarily restored:

`cargo test -p octipus-tools --test filesystem_parity tree_comparison_preserves_invalid_utf8_bytes`

exited **101**, reporting `0 passed; 1 failed` and
`assertion \`left != right\` failed: binary corruption was normalised away`.
The fixed comparison passes. The recorded Node response fixture was not changed.
No new product defect was found in the exercised cases.

## Verification

Rust commands run from `rust/`; npm commands from `conformance/`.

| Command | Exit | Actual evidence |
|---|---:|---|
| `cargo test` (baseline) | 0 | 590 passed, 0 failed, 9 ignored |
| `cargo test` (final) | 0 | 598 passed, 0 failed, 9 ignored |
| `cargo test -p octipus-tools --test executor_edges --test filesystem_parity --test agent_runtime -- --nocapture` (after oracle fix) | 0 | 6 + 5 + 1 passed, 0 failed |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | `Finished dev profile` |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `npm test` | 0 | 205 passed plus nested security suite 14 passed; 0 failed |
| `npm run lint` | 0 | `Checked 53 files ... No fixes applied.` |
| `npm run typecheck` | 0 | `tsc -p tsconfig.json --noEmit` |
| `npm run coverage` | 0 | HTTP 212/796; WS 4/26 client and 6/24 server; MCP 88/88 |

Both full runs recorded `EXIT_CODE=0` after the Cargo process exited.

Informational read benchmark after the oracle fix: 1,000 complete workspace
read/resolve calls in **38.659065 ms** (debug build). This is not evidence of
performance parity with Node. No instrumented Rust line/branch coverage was
measured. Contract coverage above is scenario-index coverage, not code coverage.

The conformance negative-path tests intentionally print failure-shaped lines
while asserting rejection; runner summaries and exit code were zero. npm also
warned `Unknown env config "store-dir"`; this did not fail any npm gate.

Local, git-ignored evidence logs: `conformance/runs/qa50-baseline-cargo.log`,
`qa50-focused.log`, `qa50-oracle-regression.log`, `qa50-final-cargo.log`.
The focused log predates the additional oracle regression; the final full log
carries the complete test set.

## Acceptance boundary and remaining work

The original 113-call filesystem peer scenario and the 15 new calls agree
with Node. The original calls also match their unchanged recorded fixture.
Two focused parity runs after the added edge cases passed; the full suite
also retains the existing fake-provider agent integration. These are handler
checks, not native HTTP execute-route or middleware checks.

Plan follow-ups were verified via `plan__list_items`:

- `7ed3caee-7e74-4b43-b8dc-6a2f2f8f1194`: 3e-2 executor middleware/native execute.
- `7f70f8dc-ad95-4492-a1bd-13d6b5cc533f`: 3e-3 shell and sandbox/egress semantics.
- `bd859d92-ffa1-4774-b1fc-09a6c4193ea0`: 3e-4 git and git egress.
- `bff8a89d-9231-4314-aa84-b91806c10a54`: 3e-5 tasks/notes/knowledge/profiles.
- `2bea9267-b95a-49c8-955c-8f038270f440`: 3e-6 plan/task-state.

Accept only the documented reduced executor-core/filesystem scope. The full
original wave-1 item is not implemented. `/api/tools*` remains proxied; no route
ownership changed. Network/shell-egress, approval/audit/hooks/spill, remote and
space filesystem behavior remain follow-up work, not passing claims here.

Existing handoff deviations remain open: project-root cache freshness,
process-wide mutation lock, JavaScript/fancy-regex differences, lone UTF-16
surrogates, and birthtime fallback. This stage does not approve them as final
cutover deviations. No live-model eval, full-stack web run or API differential
compare was run for this test-only change.

After both full runs, `docker ps -a --filter label=octipus-rust-test=1 --format
"{{.ID}} {{.Names}}"` and the same command with
`--filter label=octipus-conformance=1` each exited 0 with empty stdout.
Test-created containers were removed by their fixtures; no arena container
was touched. No push or GitHub operation was performed.
