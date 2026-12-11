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
