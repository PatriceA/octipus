# Phase 0a QA — 2026-11-24

> Historical verification record. The capture commands below ran in the former Node checkout. See the [contract README](README.md) for current usage.

Scope: the contract capture committed in `d6ca6ec4`, on local `rust-port`.
Phase 0b and Rust implementation gates are outside this stage.

Run from the repository root:

```sh
npm run contract:check
npm run contract:test
```

The test command uses a dedicated Vitest config. It requires the existing Node
dependencies and host Docker with `pgvector/pgvector:pg18` available. Its integration
test runs `npm run contract:capture` twice against separate disposable databases,
rewrites the generated contracts, and compares all 17 SHA-256 hashes with the
pre-run snapshot. Run only one full capture at a time in a checkout.

## Added coverage

- `test/capture.test.ts`: nested key ordering, array ordering, input immutability,
  null/false/zero/empty values, undefined fields, Unicode ordering, prototype-like
  JSON keys, invalid CLI arguments, and HTTP operation/auth/validation counts.
- `test/capture.integration.test.ts`: complete real-interface capture and migration
  repeatability, plus seven vault fixture decryptions through the reference Node
  implementation. Each ciphertext rejects a changed authentication tag; a v2 user
  ciphertext rejects a wrong owner. Crypto/config state stays in a child process.
- Both test files and the Vitest config are included in the contract TS/lint gates.

No instrumented line/branch coverage run was performed. These tests do not claim
HTTP endpoint execution coverage or Phase 0b conformance coverage.

## Findings fixed

1. Medium: `sortKeys` assigned JSON keys into a normal object, losing an own
   `__proto__` key through the inherited setter. Null-prototype output now retains
   that key. Reproduce with the `preserves prototype-like JSON keys` unit test.
2. Low: CLI step validation used `in`, accepting inherited `toString`, `constructor`
   and `__proto__` entries before crashing in `node:path` with
   `ERR_INVALID_ARG_TYPE`. `Object.hasOwn` now produces the intended unknown-step
   error. Reproduce with the three corresponding CLI regression cases.

## Executed checks

| Command | Exit | Evidence |
| --- | --- | --- |
| `npm run contract:check` (baseline and twice after changes) | 0 each | Initially 7, then 9, finally 10 files linted; TS succeeded. |
| `npm run contract:capture` (baseline) | 0 | 796 operations/639 paths; WS 26/24; MCP 88/24; 145 tables, 213 journal entries. |
| `npx vitest run --config contract/vitest.config.ts` (initial regressions) | 1 | 13 passed, 3 failed: inherited step names bypassed validation. |
| `npm run contract:test` (first integration attempt) | 1 | 17 passed, 1 failed: test snapshot traversal raised `EISDIR: illegal operation on a directory, read`. Fixed test helper to recurse into plugin-manifest fixtures. |
| `npm run contract:test` (final) | 0 | 18 passed in 2 files. |
| `npm run contract:capture` (inside final integration test, twice) | 0 each | All 17 SHA-256 hashes unchanged against pre-run snapshot and each other. |
| `git diff --check` | 0 | No whitespace errors. |
| `git diff --exit-code -- contract/README.md contract/counts.json contract/openapi.json contract/ws-messages.schema.json contract/mcp-tools.json contract/db-schema.sql contract/fixtures` | 0 | Generated output unchanged from committed contract. |

The full-capture diagnostic benchmarks were 23,839 ms and 27,205 ms on this host.
No timing assertion is used, so host load cannot cause a performance-test flake.
`docker ps -a --filter name=octipus-contract-pg- --format {{.Names}}` exited 0
with empty output after verification; no capture containers remained. No unrelated
container was modified.

All npm invocations emitted the existing warning:
`npm warn Unknown env config "store-dir". This will stop working in the next major version of npm.`

The floating Postgres image tag remains an existing reproducibility limitation;
this run used PostgreSQL 16.13. Root backend tests and Rust gates were not run in
this contract-only stage. No reference files under `src/`, `mcp-server/` or `web/`
were modified.

## Review fixes — 2026-11-24

1. `http.ts`: a route declared with `body: t.Optional(…)` was emitted with
   `requestBody.required: true`. The generator now reads TypeBox's `OptionalKind`;
   11 operations changed to `required: false`, matching the 11 route-level
   `body: t.Optional(` declarations in `src/api/routes`.
2. `lib.ts`: `applyContractEnv` only overlaid five values, so ambient backend
   configuration reached the generators (`GATEWAY_MAX_FRAME_BYTES=10` aborted the
   capture with a config validation error). It now reduces `process.env` to a
   plumbing allowlist (PATH, HOME, temp dirs, Docker, XDG_RUNTIME_DIR) plus
   `CONTRACT_ENV` (now also `TZ=UTC`); `capture.ts` and `db.ts` apply it too.

| Command | Exit | Evidence |
| --- | --- | --- |
| `npm run contract:check` | 0 | TS ok; 10 files linted. |
| `npm run contract:test` | 0 | 21 passed in 2 files (two full byte-identical captures included). |
| Same tests with the pre-fix scripts and `openapi.json` restored | 1 | Exactly the 3 new tests failed, 18 passed; files restored afterwards. |
| `npm test` (root, 440 s) | 1 | 15091 passed, 13 failed, all under `src/`/`scripts/`, none importing `contract/`. 4 pass with `LC_ALL=C` and without the run's `TMPDIR`/`GIT_CONFIG_GLOBAL`; the other 9 depend on this clone's install state (codemode store patch absent from `node_modules`) and socket-path length. |

## Root `npm test` environment — 2026-11-24

The root Vitest suite (`src/`, `scripts/`) is the Node reference and is not
changed by the port. In this clone it exits 0 with the following documented
environment. No file under `src/`, `mcp-server/` or `web/` was modified.

### Install step

`node_modules` in this clone had not run the `postinstall` patches, so the
codemode store serialization fix was missing
(`scripts/patch-codemode-store.test.ts`, `src/tools/codemode.boundaries.test.ts`
failed). Install with scripts enabled (`npm ci`), or apply the patches to an
existing install; both scripts are idempotent:

```sh
node scripts/patch-botbuilder-zod4.mjs
node scripts/patch-codemode-store.mjs
```

### Command

```sh
env -u GIT_CONFIG_GLOBAL -u GH_CONFIG_DIR LC_ALL=C TMPDIR=/tmp npm test
```

Each setting and the tests it affects:

| Setting | Reason | Affected tests |
| --- | --- | --- |
| `LC_ALL=C`, `-u GIT_CONFIG_GLOBAL` | Host locale is `de_DE.utf8`; agent shells may inject a global git config. The Phase 0a run found these four pass with both settings; the per-setting split was not isolated. | `workspace-mounts`, `child-env`, `git-identity`, `space-github.isolation` (partly) |
| `-u GH_CONFIG_DIR` | An agent shell exports the host's `gh` config dir; the test expects personal sessions to inherit none. | `src/core/spaces/space-github.isolation.test.ts` |
| `TMPDIR=/tmp` | Egress proxy sockets must fit `sun_path` (`MAX_SOCKET_PATH = 100` in `src/security/egress-proxy.ts`). A long run-scoped `TMPDIR` makes `socketDirFor` skip the requested parent, which the tests assert against. | `src/plugins/packages/network.test.ts` (2), `src/security/shell-egress.test.ts` |

### Resolved flake in the reference suite

Resolved by upstream PR #589 (`d021652f`), merged into `rust-port` as
`ad9d3a19`. The reference command no longer carries retry flags. The account
below is kept as history.

Verification on 2026-11-24 at `ad9d3a19`, repository root unless noted:

| Command | Exit | Evidence |
| --- | --- | --- |
| `env -u GIT_CONFIG_GLOBAL LC_ALL=C TMPDIR=/tmp npx vitest run --retry=0 src/plugins/packages/host-mail-calendar.isolation.test.ts` (5×, consecutive) | 0 each | `Tests 26 passed (26)` each run. |
| `npm run test:reference` (no retry flags) | 0 | Test Files 1233 passed, 22 skipped (1255); Tests 15107 passed, 247 skipped (15354); 419 s. |
| `conformance/: npm run compare` | 0 | "No differences from the baseline", scenarios through `29-swarm-flow`. |
| `conformance/: CONFORMANCE_TARGET=rust npm run compare` | 0 | "No differences from the baseline". |

The first run of `npm run test:reference` without the retry flags exited 1:
`scripts/reference-env.test.ts` still expected the retry arguments in the
shipped command. Its expectation was updated to the new command. No other test
failed. The merge also brought upstream #579, which changes `web/`; the
conformance recording does not serve `web/dist`, and both compares show no
differences.


`src/plugins/packages/host-mail-calendar.isolation.test.ts` › calendar ›
"a bad event is refused before the provider; the user's rule on the provider
refuses" fails on a fast host with `rate_limited` instead of `denied_by_rule`.
The preceding calendar tests drain the in-process host API bucket for
`plugin-host:mailer:<user>` (`src/api/routes/plugin-host.ts`, capacity 60,
refill 10/s); `beforeEach` does not call `_resetRateLimits()`. An immediate
retry (`--retry=1`) fails the same way; a retry after 1 s passes because the
bucket has refilled. Verified: 4 of 4 isolated runs failed the first attempt
and passed on the delayed retry. The fix belongs in the upstream test
(reset the buckets in `beforeEach`), not in this frozen clone.

Upstream fix prepared 2026-11-24 (plan item `7ad419d1`): a three-line
`beforeEach` addition calling `_resetRateLimits()`, saved as
`docs/plans/upstream/calendar-rate-limit-isolation.patch` against upstream
`main` 9f45b3bf. It was verified in a throwaway detached worktree of the
upstream repository, which was removed afterwards. Unpatched, with
`npx vitest run --retry=0 <calendar file>`, 1 of 2 runs failed
(`expected 'rate_limited' to be 'denied_by_rule'`). Patched, 5 of 5 runs
exited 0 with `Tests 26 passed (26)`.

Upstream record, authorized by the owner on 2026-11-24: issue
https://github.com/PatriceA/octipus/issues/588 and pull request
https://github.com/PatriceA/octipus/pull/589 (branch
`fix/calendar-test-rate-limit-isolation`, commit `517e9180` on `main`
9f45b3bf). On that branch, five `--retry=0` runs of the calendar file exited 0,
and `npm run typecheck` and `npm run lint` exited 0. The pull request awaits
the owner's review and merge. Until it is merged and pulled into this clone,
the delayed-retry flags above stay in place.

### Executed checks

| Command | Exit | Evidence |
| --- | --- | --- |
| `node scripts/patch-codemode-store.mjs` | 0 | "codemode: corrected prototype-like store key serialization" (first run); idempotent rerun 0. |
| `node scripts/patch-botbuilder-zod4.mjs` | 0 | Already applied. |
| `env -u GIT_CONFIG_GLOBAL LC_ALL=C TMPDIR=/tmp npm test` | 1 | 15102 passed, 2 failed: `space-github.isolation` (`GH_CONFIG_DIR` from env), `host-mail-calendar.isolation` (`rate_limited`). |
| same with `-u GH_CONFIG_DIR` and `--retry=1` | 1 | 15103 passed, 1 failed: calendar test, immediate retry also `rate_limited`. |
| `npx vitest run --reporter=verbose --retry.count=1 --retry.delay=1000 <calendar file>` (4×) | 0 each | "26 passed"; target test "(retry x1)" each time. |
| documented command above | 0 | `Test Files 1232 passed \| 22 skipped (1254)`, `Tests 15104 passed \| 247 skipped (15351)`, 425 s. |

`docker ps -a` after the run showed no new containers.

## Independent root-suite QA — 2026-11-24

Scope: plan item a2779104-2110-4ca7-b89c-0a218536d929 only.
Verified implementation commit `9b35cf8c` on local `rust-port`.

| Exact command (repository root) | Exit | Observed evidence |
| --- | --- | --- |
| `env -u GIT_CONFIG_GLOBAL -u GH_CONFIG_DIR LC_ALL=C TMPDIR=/tmp npm test -- --retry.count=1 --retry.delay=1000` | 0 | Test Files 1234 passed, 20 skipped (1254); Tests 15115 passed, 236 skipped (15351); 447.63 s. |
| `env -u GIT_CONFIG_GLOBAL -u GH_CONFIG_DIR LC_ALL=C TMPDIR=/tmp npm test -- scripts/patch-codemode-store.test.ts src/tools/codemode.boundaries.test.ts src/plugins/packages/network.test.ts src/security/shell-egress.test.ts` | 0 | 4 files, 89 tests passed; 5.57 s; no retries configured. |
| `node scripts/patch-botbuilder-zod4.mjs` | 0 | Silent successful rerun on existing install. |
| `node scripts/patch-codemode-store.mjs` | 0 | Silent successful rerun on existing install. |
| `npm run typecheck` | 0 | tsc --noEmit. |
| `npm run lint` | 0 | Checked 1982 files; no fixes applied. |
| `npm run catalog:check` | 0 | Catalog is current. |
| `git diff --name-only 9b35cf8c^..HEAD -- src mcp-server web` | 0 | Empty output before documentation update. |
| `git diff --exit-code eba1b5f1 -- src mcp-server web` | 0 | Empty output after full suite. |

Both acceptance criteria met: root test command exited 0 in documented environment,
and reference directories match base commit. Counts above are fresh observations;
earlier run counts are retained as historical evidence, not copied as this result.

Existing tests cover patch idempotence, upstream implementation drift, installed
patch presence, codemode boundary/error cases, and egress policy/socket behaviour.
No test source added: this item changes environment documentation only; existing
regressions exercise its fixes directly. Full suite also passed existing terminal
performance test: a 5,000-message transcript streams and scrolls under 16 ms per
frame at 200x60. No new latency benchmark or instrumented coverage was run.

Known calendar rate-bucket flake remains a reference-suite limitation; delayed
retry command does not prove flake removal. Added separate pipeline follow-up
`7ad419d1-f3b2-48b9-897a-f7696cd78f7f` for upstream isolation repair without
changing frozen source here. npm again warned about unknown env config
`store-dir`; tests also emitted Node's experimental localStorage warning.

Initial background verification attempt was interrupted because that tool discards
stdout (`/dev/null`); it provides no pass/fail evidence. Completed run captured
stdout and shell exit status under ignored `.git/root-qa.log` and
`.git/root-qa.exit`. An exploratory `.octipus` directory listing returned ENOENT;
no deliverable depended on that path. No containers were created in this stage.
Pre-existing untracked `conformance/` remains untouched.

## Root `npm test` re-green — 2026-11-24

Scope: plan item 1bb38dea-f646-4579-b40a-260d9d2f4a5c. The documented environment
above is now the root script `npm run test:reference` (POSIX `env`), so it no
longer depends on retyping. `npm test` itself is unchanged.

### Plain `npm test` in an agent shell (host locale `de_DE.utf8`)

Exit 1: Test Files 7 failed, 1225 passed, 22 skipped (1254); Tests 8 failed,
15096 passed, 247 skipped (15351); 425 s. Seven failures are environmental;
the calendar failure is an upstream test-isolation defect, as classified below.

| Test | Exact error | Cause (isolated per setting) | Class |
| --- | --- | --- | --- |
| `src/tools/shell/workspace-mounts.test.ts` › unmounted parent directories reject writes | `expected 'mkdir: das Verzeichnis „/home/octipus…' to match /read-only\|permission denied/i` (received "… Das Dateisystem ist nur lesbar") | Localised coreutils message; passes with `LC_ALL=C` alone, fails with only `-u GIT_CONFIG_GLOBAL` | Environment (locale); English-only assertion is an upstream test fragility |
| `src/security/child-env.test.ts` › git environment configuration is dropped as a unit | `expected [ 'GIT_CONFIG_GLOBAL' ] to deeply equal []` | Agent shell exports `GIT_CONFIG_GLOBAL`; passes with `-u GIT_CONFIG_GLOBAL` alone, fails with `LC_ALL=C` alone | Environment |
| `src/tools/shell/git-identity.test.ts` › sandboxed gate can commit using personal Git identity (#65) | `AssertionError: Identität des Autors unbekannt` (exit 1 ≠ 0) | Injected `GIT_CONFIG_GLOBAL` hides the personal identity; passes with `-u GIT_CONFIG_GLOBAL` alone, fails with `LC_ALL=C` alone | Environment |
| `src/core/spaces/space-github.isolation.test.ts` › personal sessions keep the host's gh | `expected '/home/patrice/.config/gh' to be undefined` | Agent shell exports `GH_CONFIG_DIR` | Environment |
| `src/plugins/packages/network.test.ts` › socket directory goes under the parent it is given | `expected false to be true` | Run-scoped `TMPDIR` too long for `sun_path` (`MAX_SOCKET_PATH = 100`) | Environment |
| `src/plugins/packages/network.test.ts` › sandboxed server: network off, files read-only | `expected false to be true` | Same `TMPDIR` length | Environment |
| `src/security/shell-egress.test.ts` › proxy socket is not under the workspace root | `expected false to be true` | Same `TMPDIR` length | Environment |
| `src/plugins/packages/host-mail-calendar.isolation.test.ts` › calendar › bad event refused before the provider | `expected 'rate_limited' to be 'denied_by_rule'` | Shared in-process rate bucket not reset between tests | Upstream test defect, tracked by item 7ad419d1-f3b2-48b9-897a-f7696cd78f7f; delayed retry is the workaround |

The Phase 1b review observation that `workspace-mounts` passes only under
`LC_ALL=C` is confirmed; its earlier grouping with `child-env` and `git-identity`
was imprecise — those two depend on `GIT_CONFIG_GLOBAL`, not on the locale.

### Executed checks

| Command (repository root) | Exit | Evidence |
| --- | --- | --- |
| `npm test` | 1 | 8 failures listed above. |
| `LC_ALL=C npx vitest run <file>` / `env -u GIT_CONFIG_GLOBAL npx vitest run <file>` for the three locale/git files | — | Split as in the table (5/5 vs 4/5; 7/8 vs 8/8; 1/2 vs 2/2). |
| `env -u GIT_CONFIG_GLOBAL LC_ALL=C npx vitest run` (same three files) | 0 | 15 passed. |
| `npm run test:reference` | 0 | Test Files 1232 passed, 22 skipped (1254); Tests 15104 passed, 247 skipped (15351); 426.81 s. Log `.git/root-ref.log`. |
| `npm run lint` | 0 | No diagnostics. |
| `git diff --exit-code eba1b5f1 -- src mcp-server web` | 0 | Reference directories unchanged. |

## Independent root re-green QA — 2026-11-24

Scope: item `1bb38dea-f646-4579-b40a-260d9d2f4a5c`, starting at `936ffb8d`.
Vitest is the existing root runner. The Node reference directories remain frozen.
This verification does not implement the Phase 1c proxy.

### Fresh failure inventory

Commands below ran from `/home/patrice/Github Rep/octipus-rust`. The default
locale emitted German coreutils messages. Git/gh-config failures recorded by the
implementation stage did not recur in these fresh runs.

| Failing test (source path and line) | Exact assertion error | Run | Classification |
| --- | --- | --- | --- |
| `src/tools/shell/workspace-mounts.test.ts:100`, unmounted parent directories reject writes instead of losing them on exit | `AssertionError: expected 'mkdir: das Verzeichnis „/home/octipus…' to match /read-only\|permission denied/i` | Default only | Environment: English-only stderr assertion. Received `Das Dateisystem ist nur lesbar`. Passing under `LC_ALL=C` isolates locale. |
| `src/security/shell-egress.test.ts:170`, the proxy socket is not under the workspace root, which other sandboxed commands mount | `AssertionError: expected false to be true // Object.is equality` | Default and C | Environment: long run-scoped temporary root. Passes with only `TMPDIR=/tmp` changed. |
| `src/plugins/packages/network.test.ts:245`, the socket directory goes under the parent it is given; one too long for a socket path is not used | `AssertionError: expected false to be true // Object.is equality` | Default and C | Same temporary-root boundary. |
| `src/plugins/packages/network.test.ts:343`, with a sandbox, direct network stays off, the files are read-only, and only the data dir and proxy socket are writable | `AssertionError: expected false to be true // Object.is equality` | Default and C | Same temporary-root boundary. |
| `src/plugins/packages/host-mail-calendar.isolation.test.ts:569`, a bad event is refused before the provider; the user's rule on the provider refuses | `AssertionError: expected 'rate_limited' to be 'module_off' // Object.is equality` | Default | Upstream shared rate-bucket defect; existing item `7ad419d1-f3b2-48b9-897a-f7696cd78f7f`. |
| Same calendar test, line 567 | `AssertionError: expected 'rate_limited' to be 'denied_by_rule' // Object.is equality` | Clean environment, no retry | Same upstream item; environment cleanup alone does not fix it. |
| `src/api/routes/notes.isolation.test.ts:349`, ?archived=only lists the archived notes alone; restore brings one back; cross-tenant restore is 404 | `AssertionError: expected 1 to be less than 0` | C only | Upstream ordering/test nondeterminism; added item `d0a7d185-cee1-4c1a-a15e-f64615bb0c76`. Passes in default and clean runs. Equal archive/update timestamps are a hypothesis, not a confirmed cause. |

The archive test demands strict order after two sequential archive calls.
`note-repository.ts` sorts by archive and update timestamps without a final
unique key. Follow-up must capture timestamps or construct a deterministic
reproduction before choosing a fix. No source change or normalisation hides it.
Both upstream test defects are medium severity for verification reliability;
no production data loss or tenant-boundary failure was demonstrated.

### Executed checks

| Exact command | Exit | Actual stdout evidence |
| --- | --- | --- |
| `npm test` | 1 | `Test Files 4 failed \| 1230 passed \| 20 skipped (1254)`; `Tests 5 failed \| 15110 passed \| 236 skipped (15351)`; 433.99 s. |
| `LC_ALL=C npm test` | 1 | `Test Files 3 failed \| 1231 passed \| 20 skipped (1254)`; `Tests 4 failed \| 15111 passed \| 236 skipped (15351)`; 435.84 s. |
| `env -u GIT_CONFIG_GLOBAL -u GH_CONFIG_DIR LC_ALL=C TMPDIR=/tmp npm test` | 1 | `Test Files 1 failed \| 1234 passed \| 20 skipped (1255)`; `Tests 1 failed \| 15117 passed \| 236 skipped (15354)`; 420.64 s. Calendar is the only remaining failure, attributed above. |
| `npm run test:reference` | 0 | `Test Files 1235 passed \| 20 skipped (1255)`; `Tests 15118 passed \| 236 skipped (15354)`; 417.02 s. This command enables one delayed retry; it does not establish first-attempt determinism. |
| `npx vitest run scripts/reference-env.test.ts` | 0 | `Test Files 1 passed (1)`; `Tests 3 passed (3)`; test body 68 ms. |
| `env TMPDIR=/tmp npx vitest run src/plugins/packages/network.test.ts src/security/shell-egress.test.ts` | 0 | `Test Files 2 passed (2)`; `Tests 29 passed (29)`. |
| `npm run lint` | 0 | `Checked 1994 files in 273ms. No fixes applied.` |
| `npm run typecheck` | 0 | `tsc --noEmit`; no diagnostics. |

New `scripts/reference-env.test.ts` exercises the shipped `test:reference`
command against an isolated disposable runner executable: absent optional
settings, injected Git/gh configuration plus German locale and an overlong temp
path, argument forwarding including spaces, and propagation of exit 23. It
passes no host credentials or user configuration to the subprocess. Fixtures
are removed after each test. The tests do not invoke retries or alter source.
The first two full runs discovered tests before this file was added; the clean
run includes its three cases.

Coverage: behavioural command coverage only; no instrumented percentage or new
benchmark claimed. Existing `tests/tui/frame-time.e2e.test.ts` benchmark in the
reference run reported `stream p95 0.54 ms, scroll p95 1.96 ms` for a
5,000-message transcript at 200x60, below its 16 ms frame limit.
All full runs include existing unit,
embedded-database integration and terminal suites; 236 tests remain skipped.
No containers were created by this stage.

Raw logs and actual process exit markers are `.git/qa-item6-{default,c,clean,reference}.log`
and corresponding `.exit` files (local, ignored). Initial synchronous codemode
wrapper returned `Error: Execution timed out after 300000 ms`; its shell call
continued and wrote default exit `1`. Later runs used the background runner and
explicit exit markers. Two exploratory `rg` probes used nonexistent paths;
recovered by locating and reading `src/db/repositories/note-repository.ts`.
The npm warning `Unknown env config "store-dir"` did not change recorded exits.

## Item 14 independent QA — 2026-11-24

Verified implementation commit `75f79757` on local `rust-port`, which includes
the upstream calendar bucket reset from `ad9d3a19`. No GitHub API calls or
pushes were made. `git ls-remote origin refs/heads/rust-port` exited 0 with
empty stdout; `git branch -r --list origin/rust-port` also returned no ref.

Commands below ran at the repository root unless marked `conformance/`.

| Exact command | Exit | Actual evidence |
| --- | --- | --- |
| `env -u GIT_CONFIG_GLOBAL LC_ALL=C TMPDIR=/tmp npx vitest run --retry=0 src/plugins/packages/host-mail-calendar.isolation.test.ts` (five consecutive runs) | 0, 0, 0, 0, 0 | `Tests 26 passed (26)` in each run; durations 5.07, 4.50, 4.47, 5.62, 4.64 seconds. |
| `npm run test:reference` (before QA test changes) | 0 | `Test Files 1235 passed \| 20 skipped (1255)`; `Tests 15118 passed \| 236 skipped (15354)`; 427.19 seconds. |
| `npm run test:reference` (after QA test changes) | 0 | `Test Files 1235 passed \| 20 skipped (1255)`; `Tests 15120 passed \| 236 skipped (15356)`; 409.22 seconds. |
| `npm run test:reference -- scripts/reference-env.test.ts` | 0 | `Tests 5 passed (5)`; test body 131 ms. |
| `npm run lint` | 0 | `Checked 1996 files in 275ms. No fixes applied.` |
| `npm run typecheck` | 0 | `tsc --noEmit`, no diagnostics. |
| `npm run compare` (`conformance/`) | 0 | All 30 recordings match; `No differences from the baseline`. |
| `CONFORMANCE_TARGET=rust npm run compare` (`conformance/`) | 0 | All 30 recordings match; `No differences from the baseline`. |

Extended `scripts/reference-env.test.ts` to exercise failing exit codes 1,
23 and 255. Each case now requires exactly one runner invocation and the
argument list `['run']`, detecting shell-level retries as well as retry flags.
Existing cases cover absent optional settings, injected host configuration,
locale and temporary-directory overrides, and arguments containing spaces.
Each case uses its own disposable runner and removes its files afterwards.
The calendar integration suite covers successful events, invalid events,
cross-user access, protection-level boundaries and the 20-message send limit.
No new integration suite duplicates those existing checks.

Corrected the stale "delayed retry" description in `AGENT.md`. The shipped
`test:reference` command and the current command in this document have no retry
flags; `vitest.config.ts` contains no retry setting. Historical retry records
above remain historical evidence.

Coverage was not instrumented; no line/branch percentage is claimed. The
existing 5,000-message TUI benchmark passed in the baseline reference run:
stream p95 0.49 ms and scroll p95 2.64 ms against a 16 ms frame limit.
The final reference run also passed: stream p95 0.54 ms, scroll p95 2.14 ms.
Conformance parity includes existing failing reference assertions; zero diff
does not mean every assertion in its underlying legacy suites passes.

Non-fatal runner warnings: npm `Unknown env config "store-dir"` and Node
`ExperimentalWarning: localStorage is not available because --localstorage-file
was not provided.` Both compare runners cleaned up their disposable Postgres
containers; `docker ps -a --filter name=octipus-conformance --format
"{{.Names}}"` exited 0 with empty stdout. No unrelated container was changed.
Logs and exit markers are local, ignored `.git/qa-item14-*.log` and
`.git/qa-item14-*.exit` files. Generated `conformance/runs/` remains ignored.

## Item 16: notes archive ordering (`d0a7d185`)

Investigated in a detached scratch worktree of `db3c311a` (removed afterwards);
`src/`, `mcp-server/` and `web/` in `rust-port` are unchanged. Both touched
files are identical on `origin/main`, so the finding applies upstream.

**Deterministic reproduction.** A probe test archived two notes with the
`Date` clock pinned (`vi.useFakeTimers({ toFake: ['Date'] })`) so both got
`archivedAt = updatedAt = 2026-11-24T12:00:00.000Z`. `?archived=only` returned
`[a, b]` and the strict newest-first assertion failed with exactly the QA
error, `AssertionError: expected 1 to be less than 0`, in 3 of 3 runs. With
every sort key equal, `NoteRepository.list` has no unique final key, so the
order is the storage order and the first-archived note comes first.

**Natural timestamps.** The unmodified test, instrumented to log the two
notes' timestamps, passed 41 of 41 runs (5 sequential, 36 as 12 parallel
`LC_ALL=C` runs). The gap between the two archive timestamps was 4–16 ms; no
natural tie was captured. The failing order requires `a.archivedAt >=
b.archivedAt`. A same-millisecond tie reproduces it exactly; a wall-clock step
back would also produce it. The original failing run's timestamps were not
recorded, so its trigger stays unproven; the missing tie-break is confirmed.

**Upstream fix.** `docs/plans/upstream/notes-archive-order-tiebreak.patch`:
`NoteRepository.list` orders by `id DESC` last, so equal rows keep one order
and a shorter `limit` cuts the same order. The existing test pins the two
archive times 1 ms apart instead of relying on the wall clock. A new test
archives three isolated notes (`Tie alpha/beta/gamma`, filtered by `q=tie`) in
one pinned millisecond and asserts id order at limits 3, 2 and 1.

| Command (scratch worktree) | Exit | Evidence |
| --- | --- | --- |
| `npx vitest run src/api/routes/notes.isolation.test.ts` with the patch | 0 | `Tests 25 passed (25)` |
| Same, repository change reverted and test change kept | 1 | `× notes archived in the same millisecond list in one stable order, whatever the limit`; `AssertionError: expected [ …(3) ] to deeply equal [ …(3) ]` |
| `LC_ALL=C npx vitest run src/api/routes/notes.isolation.test.ts`, 3 runs | 0, 0, 0 | `Tests 25 passed (25)` each |
| `npx vitest run src/db/repositories src/core/knowledge` | 0 | `Test Files 30 passed \| 3 skipped (33)`; `Tests 346 passed \| 27 skipped (373)` |
| `npx biome lint` on both files | 0 | `Checked 1 file … No fixes applied.` |
| `npm run typecheck` | 0 | `tsc --noEmit` clean |
| `git apply --check docs/plans/upstream/notes-archive-order-tiebreak.patch` (rust-port) | 0 | Applies cleanly; `--3way` check also clean |

The logged `No model mapped to topic "embedding"` errors appear in passing
runs and come from the test's missing embedding model, not from this change.
No upstream issue or pull request has been opened; this needs the owner's
approval, as the calendar fix (#589) did.

### Item 16 independent QA — 2026-11-24

Started from clean `rust-port` commit `72257353`, using a detached worktree
inside the clone. The unchanged notes API suite passed first (24 tests), then
the supplied upstream patch passed (25 tests). QA found a weakness in the
regression fixture: three randomly generated UUIDs can already be in descending
insertion order, so the unfixed query can satisfy the expected order by chance.
This is medium severity for regression reliability, not a new production bug.

Strengthened the test in `docs/plans/upstream/notes-archive-order-tiebreak.patch`.
Three fixed ascending UUIDs are inserted in an isolated workspace fixture,
archived through the API under a pinned Date clock, and removed in `finally`.
The test proves both `archivedAt` and `updatedAt` equal the exact pinned
millisecond before asserting descending UUID order. It checks limits 0/1/2/3/4,
empty active listing, other-workspace and cross-tenant exclusion, invalid
`archived` input (422), and 20 repeated capped requests. The fixed IDs make
the expected order oppose the observed unfixed storage order. No new `any`
types or sleeps are added.

Commands below ran from `.qa-item16-worktree/`, except where indicated.

| Exact command | Exit | Evidence |
| --- | --- | --- |
| `npx vitest run src/api/routes/notes.isolation.test.ts` before applying the patch | 0 | `Tests 24 passed (24)` |
| `npx vitest run src/api/routes/notes.isolation.test.ts` with the original patch | 0 | `Tests 25 passed (25)` |
| `npx vitest run src/api/routes/notes.isolation.test.ts` with the strengthened regression and fix | 0 | `Tests 25 passed (25)` |
| `npx vitest run src/api/routes/notes.isolation.test.ts` after `git restore --source=HEAD -- src/db/repositories/note-repository.ts` | 1 | `Tests 1 failed \| 24 passed (25)`; only the equal-timestamp regression fails. Expected UUID suffixes `163,162,161`; received `161,162,163`. Exact error: `AssertionError: expected [ …(3) ] to deeply equal [ …(3) ]`. |
| `npx vitest run src/core/knowledge/notes.test.ts src/api/routes/live-notes.isolation.test.ts src/api/routes/task-note-links.isolation.test.ts src/api/routes/notes.isolation.test.ts` after restoring the fix | 0 | `Test Files 4 passed (4)`; `Tests 78 passed (78)`; 10.54 s. |
| `npm run typecheck` | 0 | `tsc --noEmit`; no diagnostics. |
| `npm run lint` | 0 | `Checked 1996 files in 292ms. No fixes applied.` |
| `npm run catalog:check` | 0 | `Catalog is current.` |
| `git diff --check` | 0 | Empty stdout. |
| `git apply --check docs/plans/upstream/notes-archive-order-tiebreak.patch` (rust-port) | 0 | Empty stdout; strengthened patch applies cleanly. |
| `git diff --quiet origin/main HEAD -- src mcp-server web` (rust-port) | 0 | Empty stdout; Node reference remains unchanged. |

The related-suite run printed `archive tie benchmark: 3 rows, 20 API lists,
19.64 ms`. This is a diagnostic for a tiny embedded fixture, not a capacity
claim or latency budget. No instrumented coverage percentage was measured.
Natural timestamps from the original failing locale-C run remain unavailable;
the deterministic tie reproduction does not prove that historical trigger.

Warnings observed in focused runs: npm `Unknown env config "store-dir"`, Node
`ExperimentalWarning: localStorage is not available because --localstorage-file
was not provided.`, and the existing `No model mapped to topic "embedding"`
errors. Initial scratch runs also warned `mcp-server/dist is missing and
mcp-server has no node_modules: the CLI suites will fail.` Before the full
suite, the existing local MCP build was copied and its installed dependencies
linked into the disposable worktree; no dependency installation or container
was required for the notes tests.

Full default `npm test` exited 1: `Test Files 3 failed | 1232 passed | 20
skipped (1255)`; `Tests 4 failed | 15117 passed | 236 skipped (15357)`;
422.95 s, start 21:36:11. The notes regression passed. All four failures are
the previously documented host-environment assertions above: network tests
at lines 245 and 343, shell egress at line 170, and German shell diagnostics
in workspace mounts at line 100. The first three report exactly
`AssertionError: expected false to be true // Object.is equality`. The last
reports `AssertionError: expected 'mkdir: das Verzeichnis „/home/octipus…'
to match /read-only|permission denied/i`; the actual diagnostic says
`Das Dateisystem ist nur lesbar`.

`npm run test:reference -- src/plugins/packages/network.test.ts
src/security/shell-egress.test.ts src/tools/shell/workspace-mounts.test.ts`
exited 0: `Test Files 3 passed (3)`; `Tests 34 passed (34)`; 3.93 s. This is
the repository's existing short-temp-root / C-locale command, not a source
change or retry workaround. These failures rediscover the already documented
environment boundary; no new out-of-scope defect or plan item was created.

Final full `npm run test:reference` exited 0 without retries: `Test Files
1235 passed | 20 skipped (1255)`; `Tests 15121 passed | 236 skipped (15357)`;
413.93 s, start 21:43:18. The strengthened notes regression passed within this
full C-locale run. Its diagnostic benchmark printed 38.92 ms for three rows
and 20 requests; the separate focused-suite measurement above remains
19.64 ms. The existing 5,000-message TUI benchmark passed with stream p95
0.57 ms and scroll p95 2.43 ms against its 16 ms budget.

Both full-run logs are retained locally as ignored
`.git/qa-item16-default-test.log` and `.git/qa-item16-reference-test.log`, with
matching `.exit` files. The disposable worktree was removed after verification.
Only the upstream patch, this QA record and the plan handoff are committed;
no push, upstream PR, Node reference change, conformance normalization change
or baseline re-recording was performed.
