# C7 Plugin store P7–P8: store worktree, reproducible wasm builds, submit → sign → install → tool call (item cad426ae)

This item merges two plan items. Each one has its own commit, with the
item's id8 in the subject. The store commits are on the local branch
`rust-plugins` of `/home/patrice/Github Rep/octipus-plugins`, in the worktree
`/home/patrice/.octipus/wt/rp`. Nothing was pushed, and no GitHub action was
taken on any repository.

| Absorbed item | State | Commits | Evidence | Owner of the rest |
|---|---|---|---|---|
| 143df253 P7: store worktree, runtime `wasm`, Rust template, reproducible-build check, CI toolchain | done; two recorded deviations below | rust-port lane `ee91673c`; store `fc4800d` | The store tests exit 0 in the worktree: 123 tests, 123 passed (119 before this item plus 4 new ones). `tests/check_build.rs` passes 3 of 3, and the store e2e "a tampered component is refused" passes, so the reproducible-build check rejects a tampered `.wasm`. Both main store checkouts still show an empty `git status --porcelain` and are on their own branches (`main`, `feat/release-and-monitor-plugins`). | Moving `OCTIPUS_REF` to an Octipus `main` commit is an outward step that needs the user. It goes to **bba0f02f** (Final summary & handoff) as a user item. |
| ee70de85 P8: submissions worktree and end-to-end submit → check → sign → index → install → tool call | done against the CLIs and the Rust wasm runtime; installing through the Rust backend API is handed over | store `8a31783` | `tests/wasm.e2e.test.mjs` exits 0 with 4 of 4 passing (log below). Both main checkouts are unchanged. This handoff is the appended note. | Installing through the Rust backend's `plugin-packages` routes and calling the tool through the backend's plugin host goes to **2318598d** (P3r). `octipus-api` does not use `octipus-plugins` yet, and those route groups are still proxied to Node, which keeps a wasm plugin installed but never starts it (`WASM_NODE_PROBLEM`). |

## What was built

### Rust: `octipus plugin build [--check]`, `test --prebuilt` (lane `ee91673c`)

- `octipus_plugins::build::build_with(.., BuildOptions { sdk, sandboxed, cargo_home })`:
  - With `sandboxed`, `cargo build` runs offline (`CARGO_NET_OFFLINE`)
    inside the shell tool's OS sandbox (`SandboxMode::Required`, so it is
    refused where no runner exists).
  - The toolchain's own `cargo`/`rustc` (`<sysroot>/bin`) are used, with
    no rustup proxy.
  - Writable: the staged crate, the target dir and a fresh cargo home.
  - Read-only: the sysroot, the SDK and the SDK workspace's root manifest.
  - `fetch` downloads the locked dependencies before the build, unsandboxed.
    It runs no build script and no proc macro.
- `authoring::check_build(dir, target, sdk)`:
  - Copies the package and points the `octipus-plugin-sdk` dependency of
    the copy at the CLI's pinned SDK.
  - Fetches into a fresh cargo home, builds in the sandbox and compares
    sha256 with the shipped entry.
  - Needs `Cargo.toml`, `Cargo.lock` and the entry.
- `authoring::write_entry`: the author's build. It builds the same staged
  way against the CLI's SDK, writes the entry, and writes `Cargo.lock` if
  there is none.
- CLI:
  - `octipus plugin build <dir>` writes the entry.
  - `--check` prints `{ ok, identical, entry, shipped, built }` and exits 1
    unless identical.
  - `octipus plugin test --prebuilt` runs the shipped entry without
    rebuilding it.
- Measured before relying on it: the component bytes do not depend on
  where the plugin or the SDK is checked out. The SDK path is remapped,
  `strip = true` is set, and the lockfile does not record where path
  dependencies live. Three checks confirmed this:
  - Template builds at two absolute layouts, and with the SDK at an
    absolute path in place of `../sdk`, gave the same sha256 `542c495d…`.
  - An unsandboxed build in place and a sandboxed staged rebuild agreed.
  - The store rebuild in the e2e agreed with the author build.
- `tests/check_build.rs`:
  - The rebuild is identical, and flipping one byte makes it not identical.
  - A build script that probes the network in the store build fails to
    connect (the earlier failing run showed `net=false`), and its write
    does not reach the host.
  - A package without `Cargo.lock` is refused.

### Store (`rust-plugins`, `fc4800d` and `8a31783`)

- `scripts/lib/octi.mjs`:
  - The Rust CLI is started one way only:
    `cargo run --quiet --locked --manifest-path $OCTIPUS/rust/Cargo.toml --bin octipus -- plugin …`.
  - It has the same pin check as the Node CLI (HEAD = `OCTIPUS_REF`, clean
    tree), and `OCTI_CLI` is refused.
  - `rustCli.buildCheck` and `rustCli.testPrebuilt` wrap the two commands.
- `scripts/lib/wasm.mjs`:
  - `RUST_VERSION = '1.96.0'`.
  - `wasmLayoutProblems` reads files as data only.
  - `wasmRebuildProblems` checks the rustc version, then calls `build --check`.
- `check.mjs`, data only: a non-template wasm package must carry
  `Cargo.toml`, `Cargo.lock` and its component (step `wasm source`).
- `test-plugins.mjs`: for runtime `wasm`, the sandboxed rebuild must be
  byte-identical, then the component's contract check runs under wasmtime.
  Other runtimes keep `npm test` and the smoke run.
- `build.mjs`: CI does not pack a wasm version whose rebuild differs.
- `scripts/lib/permissions.mjs`: the index permissions shape accepts
  `runtime: "wasm"`. `SANDBOXED_RUNTIMES = ['package', 'wasm']`, and a move
  between the two does not count as widening.
- `plugins/_template-rust/`: Rust variant with Cargo.toml, Cargo.lock,
  `src/main.rs`, manifest, listing, README and CHANGELOG. Its SDK path is
  `../../../octipus/rust/crates/octipus-plugin-sdk`, which matches the
  store's `$OCTIPUS` default `../octipus`.
- CI:
  - `pr.yml` test job: checks out the pinned Octipus and installs Rust
    `RUST_VERSION` with `wasm32-wasip2`.
  - `build.yml`: installs Rust and bubblewrap.
  - `test.yml`: installs Rust and bubblewrap.
  - Timeouts are raised to 60 min, because the first `cargo run` builds the
    whole `octipus` binary.
- `OCTIPUS_REF` = `ee91673c7ab23ac985370e100d50a016fa93ecdc`. Its checkout
  carries both CLIs.
- Docs updated: CONTRIBUTING.md, README.md (the check and test job
  descriptions) and docs/REVIEW-CHECKLIST.md.
- `tests/fixtures/plugins/wasm-reader/`: `rust/plugins/reader` as its own
  crate (named `wasm-reader`, bin `reader`).
- `tests/octipus.mjs`: the Rust CLI builds into the shared
  `$TMPDIR/octipus-plugins-test-cargo-target`.

## Evidence

Store worktree `/home/patrice/.octipus/wt/rp`, local test environment:

- Node 24.22.2 (the store's `.node-version`; publish refuses any other
  version). It is a verified nodejs.org tarball unpacked to
  `/home/patrice/.octipus/wt/tools/`.
- `OCTIPUS_SOURCE=/home/patrice/.octipus/wt/octsrc`, a `--shared` clone of
  the lane with `refs/heads/main` = `ee91673c` and no remote refs. Reason
  in deviation 3.
- `TMPDIR=/home/patrice/.octipus/wt/tmp`:
  - Same filesystem as the worktree, because Astro's site build renames
    across devices and fails with `EXDEV` otherwise.
  - Outside the repository, because `keys.mjs` refuses key paths inside
    it. That refusal caused the one baseline failure, which was caused by
    the environment.

| Command (cwd) | Exit | Result |
|---|---:|---|
| `npm test` (store worktree, before changes, TMPDIR inside the repo) | 1 | 119 tests: 118 passed, 1 failed (`finding 6`, key path inside the repository: environment) |
| `node --test --test-concurrency=1 tests/wasm.e2e.test.mjs` (store worktree) | 0 | 4 tests, 4 passed: check (data), test job rebuild identical plus contract check, tampered component refused by the test job and CI build, publish → install → tool call |
| `npm test` (store worktree, final) | 0 | 123 tests, 123 passed, 0 failed |
| `cargo nextest run -p octipus-plugins --test check_build --test authoring_edges` (`rust/`) | 0 | 16 run, 16 passed |
| `cargo nextest run -p octipus-plugins -p octipus` (`rust/`, before the amend) | 0 | 81 run, 81 passed |
| `target/debug/octipus plugin build --check` (template plugin, then one byte flipped) | 0, then 1 | `identical:true`, then `identical:false` |

## Deviations

1. **`schema/marketplace.schema.json` is unchanged.** The listing
   (`marketplace.json`) has no `runtime` field, because the runtime comes
   from the manifest through `octi plugin permissions`. The store accepts
   `runtime: "wasm"` in the schema of the index entry it validates,
   `scripts/lib/permissions.mjs` (`permissionsProblems`, `diffPermissions`).
   Adding `runtime` to the listing would duplicate the manifest.
2. **There is one store worktree, not two.**
   `/home/patrice/Github Rep/octipus-plugins-submissions` is a git worktree
   of the same repository (same `.git`, same `origin`
   `PatriceA/octipus-plugins`). A branch can be checked out in only one
   worktree, so the single `rust-plugins` worktree covers both. The
   submission flow is the pull request path inside that repository
   (`check.mjs`, then `test-plugins.mjs`).
3. **`OCTIPUS_REF` names a local rust-port commit.** `ee91673c` is not on
   Octipus `main`. CI would fail to check it out, and `sign.mjs` requires
   `OCTIPUS_REF` to be an ancestor of `origin/main`. The local tests
   therefore use a scratch source whose `main` is that commit. The branch
   must not merge before the Rust CLI is on Octipus `main`, which is an
   outward step that needs the user (bba0f02f). After this lane merges,
   `ee91673c` stays reachable from `rust-port`.
4. **Installing means doing what a host does, through the CLIs.** That
   covers the index sha256, the strict `octi plugin unpack`, the signature
   check, an identical rebuild, then `octipus plugin test --prebuilt`, which
   calls all 4 tools under wasmtime against the testing kit's fake host
   API. Installing through the Rust backend and running the tool there
   belongs to 2318598d.
5. **Changes outside `touches`:**
   - `rust/bin/octipus/src/plugin_cli.rs`: CLI wiring for `build` and
     `--prebuilt`.
   - `rust/Cargo.lock`: `toml` 1.x becomes a direct dependency of
     `octipus-plugins`; it was already in the lockfile, so no new crate.
   - The store repository, which this item's own scope names.
6. **The store's Rust toolchain is pinned by version check, not by
   `rust-toolchain.toml`.** `wasm.mjs` refuses a rustc other than
   `RUST_VERSION` and CI installs that version. A toolchain file would
   make rustup install toolchains on every contributor's machine. During
   this item, `RUSTUP_TOOLCHAIN=1.96.0` installed a duplicate 1.96.0
   toolchain once; it was uninstalled right away, and `rustup toolchain
   list` shows only `stable`.

## Parked follow-ups

- Store CI: `cargo run` builds the whole `octipus` binary, with wasmtime,
  in every job that rebuilds. A prebuilt, pinned Rust CLI artefact, or a
  slim `octipus-plugin` binary, would cut the job time
  (`.github/workflows/{pr,build,test}.yml`).
- `scripts/test-plugins.mjs`: a wasm plugin's own `cargo test` is not run.
  Only the rebuild and the contract check run.
- `check_build` downloads the dependencies into a fresh cargo home on every
  call (`rust/crates/octipus-plugins/src/authoring.rs`). A store-owned
  cache would need its own isolation from the sandboxed build.
- `scripts/publish.mjs`: the key session does not rebuild wasm itself. It
  relies on CI's build record, which already refuses a mismatch.

## Known-issue candidates

None found.

## Leave nothing behind

- No container was created by this item outside the gate run. The gate
  run's cleanup result is in the Gate record.
- The scratch directories `/home/patrice/.octipus/wt/{tools,tmp,octsrc}`
  are test tooling for re-running the store suite. They are outside every
  repository. The worktree `/home/patrice/.octipus/wt/rp` holds the
  `rust-plugins` branch for review.
- The main Octipus checkout `/home/patrice/Github Rep/octipus` was not
  touched. Its 5 local changes are under `src/core/email/` and `.t/`,
  dated 30 Nov to 4 Dec 2026, and were already there.

## Gate record

All runs are on `HEAD` `ee91673c7ab23ac985370e100d50a016fa93ecdc`; this handoff
file is the only later change. rustc 1.96.0.

| Command (cwd) | Exit | Result |
|---|---:|---|
| `cargo fmt --all --check` (`rust/`) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` (`rust/`) | 0 | |
| `cargo deny check` (`rust/`) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `scripts/gate-run.sh start` → `cargo nextest run --workspace --no-fail-fast`, run `20261214T062803Z-3837059-13093` (`rust/`) | 0 | 2556 tests run: 2556 passed (8 slow), 45 skipped; cleanup ok |
| `npm test` (`conformance/`) | 0 | 480 tests: 479 passed, 0 failed, 1 todo (the known `qa-audit-labels` ceiling, f4c12844); plus 14/14 |
| `npm run lint` (`conformance/`) | 0 | 110 files checked |
| `npm run typecheck` (`conformance/`) | 0 | |

`mcp-server/dist` was built first (`npm ci --ignore-scripts && npm run build`
in `mcp-server/`, gitignored output). C6 recorded that a fresh lane needs it
for the CLI-agent parity tests.

After the run, `docker ps -a --filter label=octipus.lane=$OCTIPUS_LANE_ID` and
`docker ps -a --filter label=octipus-rust-test=1` list no container.

## Testing stage — 2026-12-14

Added five public-API integration regressions in
`rust/crates/octipus-plugins/tests/check_build.rs`, committed as
`8fd31b1eac68c07a93224e3695859388cb5db3d9` (143df253):

- Reject missing/non-wasm runtime and missing, non-string, empty, wrong-case
  or wrong-extension entry before creating a build target.
- Reject each missing required input independently.
- Rebuild a nested entry through paths containing spaces, with an explicit
  SDK, without changing any submitted source, lockfile or component bytes.
- Detect changed source against a stale shipped component without replacing
  it; check the returned SHA-256 shape.
- Preserve the submitted tree after a compiler error.

Happy paths, invalid inputs, boundaries and failure paths use isolated
`tempfile` trees. The source-change case also records rebuild time, with no
timing threshold: one observed rebuild took 10.722518485 s for a 130429-byte
component, under concurrent gate load. This is diagnostic timing, not a
performance guarantee. No product code or dependencies changed.

| Absorbed item | Testing result | Evidence / remaining owner |
|---|---|---|
| 143df253 P7 | Local acceptance passes | Store 123/123; all 8 rebuild tests pass in the workspace gate; tampered component rejected by store test and CI-build test. Both store main checkouts remain clean. |
| ee70de85 P8 | CLI flow passes; backend flow remains handed over | Store suite exercises submit/check, sandboxed rebuild, sign/index, download/hash/unpack/signature verification and installed component tool calls. HTTP backend install/tool execution remains owned by pending `2318598d`, as already recorded above. |

The store remains on local `rust-plugins` at
`8a317839fd11662de022aca14ba22dc44a889ac0`; no store files were changed by
Testing. Its `OCTIPUS_REF` remains the local Rust CLI commit `ee91673c`.
Local tests use the documented scratch source, not a proof of hosted CI
availability. Upstream availability remains with `bba0f02f`; no outward
action was taken. Plugin route groups remain proxied; native registry and
conformance baselines are unchanged. No new C7 product defect was established.

## Gate record (Testing)

Tested source HEAD: `8fd31b1eac68c07a93224e3695859388cb5db3d9`.
Only this handoff changes afterwards. Commands below run from the lane's
`rust/` unless another cwd is stated.

| Command | Exit | Actual evidence |
|---|---:|---|
| `cargo nextest run -p octipus-plugins --test check_build --test authoring_edges` (before additions) | 0 | 16 run, 16 passed |
| Same command (after additions) | 0 | 21 run, 21 passed |
| `cargo nextest run -p octipus-plugins --test check_build --success-output immediate source_change_is_detected_without_replacing_the_submitted_component` | 0 | 1 passed, 7 filtered/skipped; benchmark above |
| `cargo nextest run -p octipus-tools --test filesystem_parity` | 0 | 7 run, 7 passed with default command temp storage |
| `cargo fmt --all` | 0 | Formatted added tests |
| `cargo fmt --all --check` | 0 | No output; repeated checks also exited 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile; before/after source commit |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok; before/after source commit |
| `cargo nextest run --workspace --no-fail-fast` via managed background `scripts/gate-run.sh run`, run `20261214T074119Z-1878831-12379` | 0 | **2561 tests run: 2561 passed (3 slow), 45 skipped**, 685.666 s; cleanup **ok** |
| `npm test` (`conformance/`) | 0 | 480 tests: 479 passed, 0 failed, 1 todo; known `qa-audit-labels` ceiling remains explicit |
| `npm run lint` (`conformance/`) | 0 | Checked 110 files, no fixes |
| `npm run typecheck` (`conformance/`) | 0 | tsc completed |
| `npm run coverage` (`conformance/`) | 0 | HTTP 712/797 (89.3%); WS client 26/26, server 24/24; MCP 88/88; native-group gate passed |
| Store command below | 0 | **123 tests, 123 passed, 0 failed**, 428901.833 ms; run `20261214T070455Z-742361-30598`, cleanup **ok** |

Exact store command launched through `scripts/gate-run.sh start --`:

```sh
env PATH=/home/patrice/.octipus/wt/tools/node-v24.22.2-linux-x64/bin:/home/patrice/.cargo/bin:/usr/local/bin:/usr/bin:/bin TMPDIR=/home/patrice/.octipus/wt/tmp OCTIPUS_SOURCE=/home/patrice/.octipus/wt/octsrc npm --prefix /home/patrice/.octipus/wt/rp test
```

Rust line/branch coverage was not collected. Conformance coverage measures
contract operations. No fresh full Node/Rust conformance compare or full-stack
web E2E was run for these test-only additions; neither is claimed here.

### Earlier attempts and runner recovery

Retained logs under `rust/target/gate-runs/` preserve unsuccessful attempts:

| Run | Command / outcome | Retained exit | Cleanup |
|---|---|---:|---|
| `20261214T070441Z-722581-25569` | Default workspace nextest; deliberately stopped before final test additions | 143 | ok |
| `20261214T070719Z-776643-20816` | Default workspace nextest detached from short-lived launcher; inherited temp directory disappeared: `No such file or directory` | 143 (stopped) | ok |
| `20261214T071024Z-949924-7689` | Same command; shell tool's environment handling replaced requested TMPDIR, same missing-directory error | 143 (stopped) | ok |
| `20261214T071132Z-1010092-25109` | Workspace nextest with the long scratch environment specified below; Chromium reported `Socket path too long` | 143 (stopped) | ok |
| `20261214T072059Z-1512723-6482` | Workspace nextest through `env TMPDIR=/home/patrice/.octipus/wt/q7.c0LYBw TEMP=/home/patrice/.octipus/wt/q7.c0LYBw TMP=/home/patrice/.octipus/wt/q7.c0LYBw` | 100: 2559 passed, 2 filesystem parity failures, 45 skipped | ok |

The two completed-run failures were `filesystem_parity::rust_matches_node`
and `rust_matches_the_recorded_fixture`: writes to `abs.txt` used the workspace
root instead of the fixture's recorded session output directory when scratch
lived beneath the project path. Both passed with the default command temp
storage, first in the focused 7-test run, then in the complete green run.
The final invocation used `shell__run_background` with
`scripts/gate-run.sh run`: its waiting parent kept default command temp storage
alive through gate completion. Wait status 124 meant still running, not a
test exit. No fixtures or product behavior were changed to accommodate probes.

Exact long-scratch command launched through `scripts/gate-run.sh start --`:

```sh
env TMPDIR=/home/patrice/.octipus/worktrees/lane-cad426ae-b5202611/rust/target/c7-qa-tmp TEMP=/home/patrice/.octipus/worktrees/lane-cad426ae-b5202611/rust/target/c7-qa-tmp TMP=/home/patrice/.octipus/worktrees/lane-cad426ae-b5202611/rust/target/c7-qa-tmp cargo nextest run --workspace --no-fail-fast
```

### Cleanup and parked follow-up

Final gate reports `cleanup=ok`. Explicit Docker inventories for its run label
and `octipus.lane=$OCTIPUS_LANE_ID` were empty (commands exited 0). A `/proc`
scan of executable, cwd and path arguments found no remaining process referring
to this worktree (`[]`, exit 0). Both store main checkouts and `rust-plugins`
worktree had empty `git status --porcelain=v1`. Testing's two private scratch
directories above were removed; retained gate logs remain ignored evidence.

Parked with existing gate-temp owner `85dff10f`: document/enforce managed
background lifetime for command-scoped temp directories in
`rust/scripts/gate-run.sh`. Avoid project-local temp storage for parity tests
whose expected behavior depends on ordinary system-temp paths. No new plan
item is needed.

## Address Review — 2026-12-14

The code review found two defects in the store's sandboxed rebuild. Both are fixed in `74be857f`.

| Finding | Fix | Regression |
|---|---|---|
| `rust/crates/octipus-plugins/src/build.rs:248`: the sandboxed `cargo` inherited the caller's whole environment, so a submission's build script could read the store process's tokens and secrets | Sandboxed builds clear the environment (`clear_env`). They pass only `PATH`, `LANG` and `LC_ALL`, plus the build's own `CARGO_HOME`, `RUSTC`, `CARGO_NET_OFFLINE` and `CARGO_ENCODED_RUSTFLAGS`. Unsandboxed author builds still inherit the environment, because rustup needs it | `rust/bin/octipus/tests/plugin_build_check.rs` runs `octipus plugin build --check` with the harmless variable `OCTIPUS_TEST_LEAK_SENTINEL` set. The plugin's `build.rs` panics if it sees that variable |
| `build.rs:205` / `:264`: a relative `--target-dir` was resolved inside the sandbox's working directory (the staged copy), so `--check` then hashed a path that did not exist | `build_with` makes `target_dir` absolute (`std::path::absolute`) before using it | The same test passes `--target-dir store-target` relative to its working directory and asserts that the `.wasm` file is written there |

I ran the regression test against the old `build.rs` (fix stashed) and it failed with `leaked: caller environment reached the build`, with the build output going to `.../plugin/store-target`. With the fix in place it passes.

Ownership is unchanged: backend plugin E2E stays with `2318598d`, and upstream CLI availability stays with `bba0f02f`.

## Gate record (Address Review)

HEAD `74be857f41b761dcf86299e47ae8bd30bc4f7abb`.

| Command | Exit | Result |
|---|---|---|
| `cargo fmt --all --check` (`rust/`) | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses and sources ok |
| `cargo nextest run -p octipus-plugins -p octipus --no-fail-fast` | 0 | 87 passed |
| `scripts/gate-run.sh start` (`cargo nextest run --workspace --no-fail-fast`), run `20261214T084904Z-2319909-13210` | 0 | 2562 run, 2562 passed, 45 skipped; cleanup `ok` |
| `npm test` (`conformance/`) | 0 | 14/14 and 480 tests, 479 passed, 0 failed, 1 todo |
| `npm run lint` | 0 | |
| `npm run typecheck` | 0 | |

Leftovers: `docker ps -a` filtered on `octipus.lane=$OCTIPUS_LANE_ID` and on `octipus-gate-run=<id>` both returned 0 containers.
