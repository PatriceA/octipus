# 4a-4 Pull upstream main (#626, #627) into rust-port and check wasm manifest parity (item bf16ff4d)

## Upstream merge

Merge commit `4c7549cf` ("Merge upstream main (#624–#627) into rust-port")
merges upstream `main` at `5b562861` into the lane, the same way as
`bb2d3c8b`. It contains:

- #626 `5b562861`: Node's manifest schema accepts `runtime: "wasm"`.
- #627 `a5b9da11`: transitive `unzipper` 0.12.5 in the root `package-lock.json`
  (GHSA-2756-j7rr-9464).
- #625 `9b4a5b6a` (root) and #624 `f5bf41e8` (web): dependabot minor and patch
  bumps that sit between them on `main`.

The merge had no conflicts. `conformance/package-lock.json` and
`mcp-server/package-lock.json` are unchanged, and neither resolves `unzipper`,
so no conformance lockfile needed a refresh. Nothing was pushed. No PR or
GitHub action was taken.

`git merge-base --is-ancestor 5b562861 HEAD` exited 0, and so did the same
command for `a5b9da11`.

## Closed follow-up from ec6e44b3: Node/Rust wasm manifest parity

`rust/crates/octipus-core/tests/plugin_runtime_parity.rs` uses the same
pattern as `classification.rs`. It builds 31 manifests from Node's echo-plugin
fixture (`src/plugins/packages/fixtures/echo-plugin/octipus-plugin.json`) and
varies only the runtime fields. The Node peer
(`tests/plugin-runtime-peer.ts`) passes each manifest to `parseManifest`.
`runtime_problems` must return exactly the same list of problems as Node, and
an accepted manifest must give `[]` on both sides. The cases are:

- accepted: `wasm` with all package fields, `wasm` with a nested entry, `wasm`
  without the optional fields, `package` (implicit and explicit), and
  `in-process`
- `wasm` with `server` (refused), without `entry`, with a `.mjs` or `.js`
  entry, without `tools`, and with these problems combined
- entry path rules: `..` segments, a leading `./`, an absolute path, `.WASM`,
  `.wat`, an empty entry, 300 and 301 characters, and 301 characters together
  with `server`
- type failures: `entry` set to `null`, a number or an array, and `runtime`
  set to `null`
- `in-process` with a `.wasm` entry, `package` with an entry, and an unknown
  runtime

The first run showed four differences, all on the Rust side. Commit
`a5c63422` fixes them in `plugin_runtime.rs`:

1. After a failed string check on `entry` (regex, length, `..`), zod still
   runs the cross-field `superRefine`. For example, `echo.WASM` gives both the
   shape problem and `entry: for runtime "wasm" a .wasm component`. Rust
   returned early. Now only a type failure (an `entry` that is not a string)
   skips the cross-field checks, as in zod.
2. An entry over 300 characters now gives zod's text
   `Too big: expected string to have <=300 characters`. Rust measures the
   length in UTF-16 code units, as zod does.
3. An `entry` that is not a string now gives
   `Invalid input: expected string, received <type>`. This replaces the
   `entry: expected a string` text chosen in ec6e44b3's Address Review.
4. An unknown or `null` runtime now gives
   `Invalid option: expected one of "package"|"in-process"|"wasm"`.

Items 2–4 are zod's built-in messages. Node's `parseManifest` adds the field
path only to messages without a `:`, so these three reach the user without
the field name. Rust now matches that exactly. See the known-issue candidate
below. `plugin_runtime_edges.rs` and the unit tests now expect these texts.
After the fix, the parity test passes with zero difference.

The parity test covers only the runtime part (`runtime`, `entry`, and the
rules that depend on the runtime). Type checks for `server`, `tools` and the
other fields belong to the full manifest parser, which has not been ported
yet. This item does not change that scope.

## Verification

Commit under test: `a5c63422` (lane HEAD before this handoff).

| Command | Cwd | Exit | Evidence |
| --- | --- | ---: | --- |
| `git merge-base --is-ancestor 5b562861 HEAD` | root | 0 | — |
| `git merge-base --is-ancestor a5b9da11 HEAD` | root | 0 | — |
| `npx vitest run src/plugins/packages/manifest.test.ts` | root | 0 | Passed |
| `npx vitest run` of `manifest.test.ts`, `authoring/authoring.test.ts` and `marketplace.test.ts` | root | 0 | 3 files, 59 passed |
| `npm run audit:all` | root | 0 | root, web and mcp-server: "found 0 vulnerabilities outside the accepted exceptions" |
| `cargo nextest run -p octipus-core --test plugin_runtime_parity` (before the fix) | `rust/` | 100 | 4 vector differences, listed above |
| `cargo nextest run -p octipus-core` | `rust/` | 0 | 41 passed, 0 skipped |
| `cargo fmt --all --check` | `rust/` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` | `rust/` | 0 | — |
| `cargo deny check` | `rust/` | 0 | — |
| `cargo nextest run --workspace --no-fail-fast` via `scripts/gate-run.sh start`, run `20261211T143618Z-1415240-3306` | `rust/` | 0 | `2232 tests run: 2232 passed (3 slow), 44 skipped`, 668.7 s; `state=success exit=0 cleanup=ok` |

Setup in this lane:

- The worktree's root `node_modules` was a symlink to the main checkout's
  install, which still has the versions from before the bump. The symlink was
  removed, and `npm ci --ignore-scripts --no-audit --no-fund` (exit 0) created
  a lane-local install. `unzipper` resolves to 0.12.5.
- In `mcp-server/`, `npm ci --ignore-scripts` (exit 0) and `npm run build`
  (exit 0) built the CLI tool bridge that the Rust oracle tests need.

No Docker container carries this run's label (`octipus-gate-run=…`, count 0).
No process has this worktree as its cwd or in its command line.

The conformance suite was not run. This item changes no route, contract or
baseline. The native-route registry and the proxy table are unchanged.

## Gate record

- HEAD: `a5c63422` (source and tests; this handoff commit adds documentation only)
- `cargo fmt --all --check`: exit 0
- `cargo clippy --all-targets --all-features -- -D warnings`: exit 0
- `cargo deny check`: exit 0
- `cargo nextest run --workspace --no-fail-fast`: exit 0, 2232 passed, 44 skipped
- `npm run audit:all`: exit 0

## Known-issue candidates

- `src/plugins/packages/manifest.ts` `parseManifest`: zod's built-in messages
  contain a `:`, so the field path is not added to them. Users see
  `Too big: expected string to have <=300 characters`,
  `Invalid input: expected string, received null` or
  `Invalid option: expected one of …`, and none of these says which field is
  wrong. Rust copies this text for parity. Fix both sides together, for
  example by always adding the path.

## Parked follow-ups

- The main checkout's shared root `node_modules`, which other lanes reach
  through a symlink, still has the dependency versions from before the bump.
  After this merge lands, run `npm ci` in `/home/patrice/Github Rep/octipus-rust`
  before Node-backed gates run there (#625 bumps `pi-codemode` 1.6.1→1.8.0,
  `openai`, `postgres` and others).

## Independent testing — 2026-12-11

Baseline HEAD was `e51dad0367323d08e26d5c5ff62c47785d0528c6`. The lane
was clean. Both upstream ancestry checks exited 0 again. Baseline Node
manifest tests passed (13 tests), and the Rust core suite passed (41 tests).

### Regression findings and fixes

Added two differential tests (81 new vectors) in
`rust/crates/octipus-core/tests/plugin_runtime_parity.rs`, plus three direct
regression tests in `rust/crates/octipus-core/tests/plugin_runtime_edges.rs`.
The original differential test contains **30**, not 31, vectors. Total is
now 111 vectors. Tests isolate each manifest value, use no network or
shared mutable data, and compare complete ordered diagnostics against
Node's real `parseManifest` through the existing child-process peer.

The first expanded differential run exited 101: 1 test passed, 2 failed.
It found three medium-severity diagnostic parity defects, fixed in
`rust/crates/octipus-core/src/plugin_runtime.rs`:

1. Invalid `runtime` plus invalid `entry` lost the entry diagnostics.
   Reproduce with `runtime: "deno", entry: null`: Node reports both enum
   and string-type errors; Rust previously returned only the enum error.
   Rust now collects both field results in schema order and skips only
   the object refinements after a type failure.
2. `.wasm` and `dir/.wasm` produced an extra wasm-runtime error, or omitted
   the in-process-runtime error. `Path::extension()` treats dotfiles
   differently from Node's string suffix check. Rust now uses the same
   case-sensitive suffix check, with a narrowly documented Clippy allow.
   The independent path-shape check still rejects these paths.
3. Astral Unicode entry names produced an extra length error. Contrary to
   the implementation-stage note above, the installed Zod version counts
   Unicode code points, not UTF-16 units (`node_modules/zod/v4/core/checks.js`).
   Rust now uses `chars().count()`. Tests cross both the UTF-16 300-unit
   threshold and the actual 300/301-code-point boundary. Invalid Unicode
   path characters remain rejected by the separate path-shape check.

Additional differential boundaries cover all three runtimes, ten versus
eleven path directories, dot segments, empty path segments, NUL, LF, CR,
CRLF, Unicode line separators, safe numeric/underscore prefixes, and
multiple invalid field types. No Node reference source was changed.

### Commands and evidence

Commands below ran in this lane. Rust commands use `rust/`; conformance
commands use `conformance/`; Node manifest and audit commands use root.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `git merge-base --is-ancestor 5b562861 HEAD` | 0 | Upstream #626 present |
| `git merge-base --is-ancestor a5b9da11 HEAD` | 0 | Upstream #627 present |
| `npx vitest run src/plugins/packages/manifest.test.ts` | 0 | 13 passed |
| `cargo nextest run -p octipus-core` (baseline) | 0 | 41 passed, 0 skipped |
| `cargo test -p octipus-core --test plugin_runtime_parity -- --nocapture` (regression before fix) | 101 | 1 passed, 2 failed |
| `cargo test -p octipus-core --test plugin_runtime_parity -- --nocapture` (after behavioral fix) | 0 | 3 passed; 30 + 57 + 24 vectors, zero differences |
| `cargo nextest run -p octipus-core` (final source) | 0 | 46 passed, 0 skipped |
| `cargo test -p octipus-core --test plugin_runtime_edges manifest_validation_benchmark -- --nocapture` | 0 | 1 passed; 10,000 validations in 19.731828 ms (debug, informational) |
| `cargo fmt --all --check` | 0 | No output |
| `cargo clippy --all-targets --all-features -- -D warnings` (two interim runs) | 101 | Case-sensitive suffix lint; 101/100 function lines |
| `cargo clippy --all-targets --all-features -- -D warnings` (final source) | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm run audit:all` | 0 | root, web, mcp-server: 0 vulnerabilities outside accepted exceptions |
| `npm test` (conformance) | 0 | 447 tests: 446 pass, 0 fail, 1 TODO |
| `npm run lint` (conformance) | 0 | 105 files; informational Biome schema 2.6.9 versus CLI 2.6.10 notice |
| `npm run typecheck` (conformance, before local install) | 1 | TS2307: missing `@modelcontextprotocol/sdk/client/index.js` and `client/stdio.js` |
| `npm ci --ignore-scripts --no-audit --no-fund` (conformance) | 0 | 101 packages installed locally; lockfile unchanged |
| `npm run typecheck` (conformance, after local install) | 0 | No type errors |
| `npm run coverage` (conformance) | 0 | HTTP 712/797 (89.3%); WS c2s 26/26, s2c 24/24; MCP 88/88; native-group gate passed |
| `git diff --check` | 0 | No whitespace errors |

The conformance batch's codemode wrapper timed out after 60000 ms. Actual
command exits and output were recovered with `get_agent_activity` (events
1045482–1045485): `npm test` completed normally in 62853 ms with exit 0.
The displayed assertion failure belongs to the existing TODO
`qa-audit-labels.test.ts` cross-snapshot case, owned by `f4c12844`; it is not
a new unexpected failing test. No test was retried to hide a failure.
`run_test_container` was absent from registered tools; permitted host
installation restored this lane's missing conformance dependencies.

The existing informational benchmark has no machine-dependent time limit.
No instrumented Rust line/branch coverage was collected. Scenario coverage
above is contract-operation coverage, not code coverage. No API route,
native-route registry, proxy table or conformance baseline changed, so
route-level Node/Rust compares were not rerun for this item.

An initial full workspace run `20261211T145447Z-1754148-2365` was explicitly
stopped after the Clippy findings, before the final source was fixed:
command exit 143, cleanup ok; `scripts/gate-run.sh stop` exited 0. Its
replacement run is `20261211T145709Z-1829871-9694`.

That replacement also required an environment correction. Its detached
process inherited the initiating shell command's private `TMPDIR`, which
was removed after the shell command returned. Fourteen `octipus` binary,
embedded and process tests failed at `tempfile::tempdir()` with
`Os { code: 2, kind: NotFound, message: "No such file or directory" }` under
`/tmp/octipus-owned-temp-1000/run-drjJ5g/files/`. The incomplete run was
explicitly stopped (command exit 143, cleanup ok; stop helper exit 0), not
reported as a green gate. Run `20261211T150647Z-2145687-17772` attempted
to set `TMPDIR`, `TEMP` and `TMP` through the shell tool's `env` argument.
The tool replaced those values with a new private directory, and the same
14 failures recurred under `run-yP9RJN/files/`. That incomplete run was
also stopped (command exit 143, cleanup ok; stop helper exit 0).

Using an explicit `env` executable in the command, after the shell tool
sets up its environment, fixes the lifetime mismatch. With all three temp
variables pointing to this lane's `rust/target/qa-tmp`,
`cargo nextest run -p octipus --no-fail-fast` passed 27/27, exit 0,
cleanup ok (run `20261211T150852Z-2250051-9275`). This includes every
previously affected binary/process/embedded test. No runner or out-of-scope
product code was changed. Full workspace replacement run:
`20261211T151050Z-2262152-4137`.

Exact launch commands, from `rust/` (after `mkdir -p` for the temp directory):

```sh
env TMPDIR="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" TEMP="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" TMP="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" scripts/gate-run.sh start -- cargo nextest run -p octipus --no-fail-fast
env TMPDIR="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" TEMP="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" TMP="/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/target/qa-tmp" scripts/gate-run.sh start
```

The second command runs `cargo nextest run --workspace --no-fail-fast`.
Start helpers exited 0; `wait <run-id> 45` exited 124 while work was still
running, which is the documented polling status, not the test command's
exit. Final command exits must be read from each run's retained `exit` file.

The lane-local path solved the lifetime problem but was too long for Unix
domain sockets. Run `20261211T151050Z-2262152-4137` reported Chromium
`Socket path too long` and tsx `listen EINVAL` for paths under
`rust/target/qa-tmp`. `indexes_a_plain_directory` also returned 0 instead of
1 there. This run was stopped (command exit 143, cleanup ok; stop helper
exit 0). Its failures remain in the retained log.

The short, persistent OS temp root `/tmp` fixes those launch constraints.
Each test still creates isolated temporary directories. The following
targeted check passed, exit 0, 6 passed / 2275 filtered or ignored tests,
cleanup ok (run `20261211T151608Z-2509848-8369`):

```sh
env TMPDIR=/tmp TEMP=/tmp TMP=/tmp scripts/gate-run.sh start -- cargo nextest run --workspace --no-fail-fast -E 'test(shutdown_reaps_a_browser_that_cannot_acknowledge_close) | test(polling_releases_every_remote_handle) | test(an_exited_browser_is_dead_before_the_handler_notices) | test(indexes_a_plain_directory) | (binary(cli_agent_parity) & test(rust_matches_node)) | (binary(browser_parity) & test(actionability_waits_for_stable_replacement_like_node))'
```

Full workspace launch, final environment (run
`20261211T151630Z-2512650-21086`):

```sh
env TMPDIR=/tmp TEMP=/tmp TMP=/tmp scripts/gate-run.sh start
```

Use this explicit command prefix for detached gates from the workstation
shell tool; its ordinary `env` argument is overwritten for temp variables.
Avoid a `TMPDIR` under Git-ignored build output and keep socket paths short.

## Gate record

- Source/test commit: `d2847bb9f020f470fef6d9e915e2143324aae267`
  (`Match Node manifest diagnostics at invalid-field boundaries`).
- The gate was launched on `e51dad03` with the exact source/test working
  tree subsequently committed as `d2847bb9`. No source or test changed
  during the final run. `git diff --exit-code HEAD -- rust` exited 0 after
  the source commit. The following handoff commit changes documentation only.
- `cargo fmt --all --check`: exit 0.
- `cargo clippy --all-targets --all-features -- -D warnings`: exit 0.
- `cargo deny check`: exit 0, advisories/bans/licenses/sources ok.
- `cargo nextest run --workspace --no-fail-fast`: **exit 0; 2237 passed,
  44 skipped**, 654.735 s. Final run
  `20261211T151630Z-2512650-21086`; retained `exit=0`, `state=success`,
  `cleanup=ok` read back using filesystem tools.
- `npm run audit:all`: exit 0 (root, web, mcp-server).
- `npx vitest run src/plugins/packages/manifest.test.ts`: exit 0, 13 passed.
- `cargo nextest run -p octipus-core`: exit 0, 46 passed, 0 skipped.
- Runtime manifest differential coverage: **111 vectors, zero differences**
  (30 original + 57 path/runtime boundaries + 24 combined invalid fields).

Final conformance checks after installing its own dependencies:

| Command (cwd `conformance/`) | Exit | Evidence |
| --- | ---: | --- |
| `npm test` | 0 | 447 tests: 446 passed, 0 failed, 1 existing TODO; 12722.707 ms |
| `npm run lint` | 0 | 105 files; same informational schema-version notice |
| `npm run typecheck` | 0 | No type errors |
| `npm run coverage` | 0 | HTTP 712/797 (89.3%), WS 26/26 and 24/24, MCP 88/88; native-group gate passed |

The final `npm test` ran through
`env TMPDIR=/tmp TEMP=/tmp TMP=/tmp "/home/patrice/.octipus/worktrees/lane-bf16ff4d-414fd898/rust/scripts/gate-run.sh" start -- npm test`
from `conformance/`, run `20261211T152525Z-2786991-5095`.
Its retained `exit=0`, `state=success`, `cleanup=ok` were also read back.
This rerun checks the installed dependency state; the existing audit-label
TODO still belongs to `f4c12844`. No instrumented Rust code coverage was run.

Merge acceptance checks were reverified: both ancestry commands exited 0;
`git diff 4c7549cf^1 4c7549cf -- conformance/package-lock.json mcp-server/package-lock.json`
exited 0 with no output. Root lockfile resolves `unzipper` 0.12.5.
`test ! -L node_modules` exited 0, confirming a lane-local install.
The merge commit remains `4c7549cf`; the `ec6e44b3` runtime-wasm parity
follow-up is closed with the expanded tests and exact ordered messages.
All five acceptance criteria for this item are met.

Cleanup verification: `docker ps -a --filter label=octipus-gate-run=<id>`
(with ID/name output) exited 0 and returned no containers for **each of all
eight stage run IDs** listed above. A `/proc` scan for this worktree's cwd
or command-line references, excluding the scanner's ancestors, returned
`{"worktree_processes": []}` (exit 0). The stage-owned `rust/target/qa-tmp`
directory was removed after its runs stopped. No arena container was touched.
`OCTIPUS_LANE_ID` was unset; the gate runner's per-run labels identify ownership.

No push, GitHub action, main-checkout edit, Node source change, native-route
change or baseline re-record occurred. Review can reuse this final gate
record for the unchanged source state under D11; run only format, Clippy
and changed-crate checks unless source changes or a specific finding
requires more verification.
