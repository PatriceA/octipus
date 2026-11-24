# Phase 0a QA — 2026-11-24

Scope: the contract capture committed in `d6ca6ec4`, on local `rust-port`.
Phase 0b and Rust implementation gates are outside this stage.

Run from the repository root:

```sh
npm run contract:check
npm run contract:test
```

The test command uses a dedicated Vitest config. It requires the existing Node
dependencies and host Docker with `pgvector/pgvector:pg16` available. Its integration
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
