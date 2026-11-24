# Phase 0b independent QA — 2026-11-24

Scope: conformance harness only, branch `rust-port`. The frozen reference
directories `src/`, `mcp-server/` and `web/` were not edited. D1–D5 remain
accepted; D6 and all Rust implementation gates remain outside this stage.

## Regression tests and fixes

`test/qa.test.ts` adds 12 deterministic tests. Provider tests use a fresh
loopback server per test; filesystem cases use separate runtime temporary
directories removed in `finally`. Tests cover happy paths, invalid inputs,
missing recordings, data preservation and scenario inventory boundaries.

| Finding | Severity | Reproduction before fix | Fix |
|---|---|---|---|
| Missing scenario accepted | High | Baseline contains boot + auth; run contains matching boot only. `compareDirs` returned 0. | Compare union of baseline and run filenames; missing run files fail. |
| JSON key lost | High | Normalize `JSON.parse('{"__proto__":{"value":"alpha"}}')`; serialization omitted the own key, hiding changes. DB rows had the same defect. | Construct normalized objects with `Object.fromEntries`. |
| DB row mutated | Medium | Normalize a session row with `afterConcurrent:true`, then normalize the same input sequentially. Concurrent path removal had changed the input. | Clone row before deleting nested paths. |
| Provider errors absent from recordings | High | GET/POST/DELETE an unknown provider route or send malformed JSON. HTTP failed but `unmatched` stayed empty. | Record route/parse errors in both log and unmatched list, preserving HTTP errors. |
| LiteLLM probes unsupported | Medium | Full model scenario sent `/v1/model/info` and `/v1/health/liveliness`; old fake returned unrecorded 404s. | Serve deterministic model metadata and liveness responses; record both requests. |

The initial added regression suite failed with exit 1 before fixes. Example:
`AssertionError [ERR_ASSERTION]: Expected values to be strictly equal: 0 !== 1`.
After making unknown-route errors visible, `npm run compare` exited 1 with
`04-models.json: 4 difference(s)` and `1 recording(s) differ from the baseline`.
Those differences exposed the two previously unrecorded LiteLLM calls; they
were not masked. The Node baseline was regenerated for the completed provider.
No normalization rule was added or broadened.

## Commands and evidence

All commands below run from `conformance/` unless stated otherwise.

| Command | Exit | Evidence |
|---|---|---|
| `npm test` before changes | 0 | `tests 64`, `pass 64`, `fail 0` |
| `npm run baseline` before changes | 0 | All recordings regenerated; `git diff --stat` empty |
| `npm run compare` before changes | 0 | `No differences from the baseline` |
| `npm test` with initial regression tests before fixes | 1 | Missing recording, JSON key, row mutation and provider error regressions failed |
| `npm test` after initial fixes | 0 | `tests 74`, `pass 74`, `fail 0` |
| `npm test` after model discovery support | 0 | `tests 75`, `pass 75`, `fail 0` |
| `npm test` after fixes | 0 | `tests 76`, `pass 76`, `fail 0`, no skipped/cancelled/todo |
| `npm run lint` (three invocations during fixes) | 0 each | `Checked 12 files`, `No fixes applied` |
| `npm run typecheck` (three invocations during fixes) | 0 each | `tsc -p tsconfig.json --noEmit` |

The new tests verify all 27 reference E2E suite names map exactly once, plus
the two conformance-owned scenarios. The recorded reference assertions include
known backend failures listed in README; parity does not claim those tests pass.

## Coverage and benchmark limits

Exact instrumented command, exit 0:

```sh
../node_modules/.bin/tsx --tsconfig ../tsconfig.json --test --experimental-test-coverage --test-coverage-include="**/conformance/src/**" test/*.test.ts
```

Evidence: `tests 76`, `pass 76`, `fail 0`. V8 reported 93.25% lines,
87.06% branches and 92.86% functions across the five loaded source modules:
`compare.ts`, `coverage.ts`, `fake-provider.ts`, `normalize.ts`, `scenarios.ts`.
This excludes unloaded runner, recorder, database and MCP modules; it is not
whole-harness or reference-backend code coverage. Full recordings exercise
those components separately against throwaway Postgres.
An earlier invocation of the same instrumented command also exited 0 with
74 tests, before the two LiteLLM endpoint tests were added.

The observational benchmark normalizes and diffs 1,000 nested API records and
asserts content equality. Normal test invocations measured 8.96–15.29 ms during
this QA run. There is no wall-clock assertion: load changes timing, so this is
a reproducible workload, not a product performance guarantee. Existing swarm
scenarios also exercise concurrent fan-out and check overlap.

## Final recording and cleanup gates

| Command | Exit | Evidence |
|---|---|---|
| `npm run baseline` after completed provider | 0 | `Recorded into .../conformance/baseline`; only `04-models.json` differs from prior committed recordings |
| `npm run compare` — first final run | 0 | 30 matching recording files; `No differences from the baseline` |
| `npm run compare` — second consecutive final run | 0 | 30 matching recording files; `No differences from the baseline` |
| `npm run coverage` (before and after regeneration) | 0 each | HTTP 88/796, WS c2s 4/26, WS s2c 6/24, MCP 15/88; committed ratchet unchanged |
| `git check-ignore conformance/runs/node/00-boot.json` (repo root) | 0 | `conformance/runs/node/00-boot.json` |
| `docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"` (repo root) | 0 | Empty stdout after final run |
| `docker ps -a --filter name=^/octipus-conformance-node-2255810$ --format "{{.Names}}"` (repo root) | 0 | Empty stdout; original leftover absent |
| `git diff --exit-code eba1b5f1 -- src/ mcp-server/ web/` (repo root) | 0 | Empty stdout; frozen reference unchanged |

Recordings were run sequentially because startup removes all labelled
conformance containers. `runs/qa-*.log` and sibling `.exit` files contain
transient raw output and actual exit codes; they are ignored run evidence,
not deliverables. The baseline and coverage ratchet are tracked in Git.

There are 29 scenarios / 159 reference assertions: 142 pass, 17 fail across
nine scenarios, with no crashes or unmatched provider requests. README lists
the known failures; they remain the Node behaviour to reproduce. Only the
models recording changed after adding deterministic LiteLLM responses and
their provider log entries. Normalization, comparison fixes and row cloning
required no baseline masking changes.
