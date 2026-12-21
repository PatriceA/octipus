# Item #73 independent QA — CLI tool bridge

Input: `e05b1782`, local `rust-port`. Scope: bridge library and MCP bridge
integration only; worker wiring belongs to 3i-3.

## Regression and fix

Severity: medium, differential contract mismatch. Send a `POST /call` body with
`clientRequestId` before at least two other argument properties, for example:

```json
{"name":"write","arguments":{"clientRequestId":"same","obj":{"z":1,"a":2},"arr":[1,2]}}
```

The Rust bridge used `Map::remove`, which swaps the last property into the
removed property's position with serde_json's insertion-ordered map. Node's
`delete` preserves the remaining properties' order. The scripted executor
serializes its arguments into text, so the returned text differed:

- Node: `{"name":"write","args":{"obj":{"z":1,"a":2},"arr":[1,2]}}`
- Rust before fix: `{"name":"write","args":{"arr":[1,2],"obj":{"z":1,"a":2}}}`

`args.shift_remove(RETRY_KEY)` preserves insertion order. This does not change
fingerprint canonicalization or key ownership by tools that declare the field.

The new regression command failed before the fix with exit 101 and
`QA scenario "nested-fingerprint-and-tool-scope"`; after the fix it exited 0:

`cargo test -p octipus-tools --test cli_tool_bridge_parity retry_keys_and_validation_boundaries_match_node`

## Tests added

`rust/crates/octipus-tools/tests/cli_tool_bridge_parity.rs`:

- Three new Node/Rust differential scenarios: nested object key ordering and
  array order conflicts, retry-key isolation between tools, retry after an
  unexpected executor fault, raw JSON validation key order, null arguments,
  successful requests after refusals. Assertions check executor counts,
  `executed: false`, refusal status, and sanitized 500 body.
- 500-entry retry cache boundary: fill 501 entries, replay the oldest surviving
  and newest keys, retry evicted keys, and assert exactly 503 executions on each
  backend. Replaying an entry must not refresh its insertion position.
- Explicit ignored-by-default loopback HTTP benchmark, with 20 warmups and 200
  measured requests per backend, fixed results, isolated bridge instances, and
  no machine-dependent timing assertion.
- Trace diff now rejects unequal trace counts instead of silently truncating
  the comparison through `zip`.

## Command evidence

Rust commands below run from `rust/`; npm commands run from `conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo test -p octipus-tools --test cli_tool_bridge_parity` before edits | 0 | 1 passed; existing 25-scenario live Node/Rust and recorded-fixture comparison |
| `cargo test -p octipus-mcp --test agent_bridge_rust` before edits | 0 | 2 passed |
| `cargo test -p octipus-tools --test cli_tool_bridge_parity retry_keys_and_validation_boundaries_match_node` before fix | 101 | 0 passed, 1 failed; argument order mismatch above |
| Same regression command after fix | 0 | 1 passed |
| `cargo test -p octipus-tools --test cli_tool_bridge_parity` after fix | 0, 0, 0 | Three consecutive runs: 3 passed, 0 failed, 1 ignored; 32.71 s, 33.09 s, 33.64 s |
| `cargo test -p octipus-mcp --test agent_bridge_rust` after fix | 0 | 2 passed; real client CLI and stdio MCP against Rust bridge |
| `cargo test -p octipus-tools --test cli_tool_bridge_parity benchmark_bridge_round_trips -- --ignored --nocapture` | 0 | 1 passed; Node median 11.717874 ms, p95 15.692938 ms; Rust median 9.967602 ms, p95 11.407933 ms |
| `cargo fmt --all --check` | 0 | No format differences |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo test --workspace --no-fail-fast` | 0 | 967 passed, 0 failed, 27 ignored across 90 target summaries, default parallelism |
| `npm test` | 0 | 205 passed, 0 failed, 0 skipped |
| `npm run lint` | 0 | Checked 53 files; no fixes applied |
| `npm run typecheck` | 0 | TypeScript completed without diagnostics |
| `npm run coverage` | 0 | HTTP 212/796 (26.6%), WS 4/26 (15.4%) + 6/24 (25%), MCP 88/88 (100%) |

`cargo fmt --all` ran twice during editing, both exit 0. npm commands emit
`npm warn Unknown env config "store-dir"`; no configuration was changed here.
Expected negative-case diagnostics printed by the conformance harness do not
represent failed tests; its summary is `pass 205`, `fail 0`.

Benchmark is observational and includes a new HTTP client/connection per call.
It does not establish production throughput or a general performance guarantee.
No Rust line/branch coverage instrumentation or full-stack web E2E ran for this
item. Coverage above is contract scenario coverage, not bridge line coverage.

## Boundaries

Previously recorded deviations remain: request-body timeout approximation,
Content-Length versus chunked responses, delivered-hook timing, lone-surrogate
and out-of-range JSON numbers, and Unix-only key source. New tests do not prove
parity outside the tested requests. No route group goes native in this item;
proxy table and native route registry are unchanged. Node reference directories
are untouched. No push or GitHub action is authorized or performed.

Full workspace output: `conformance/runs/qa73-cargo-test.log`; recorded process
exit status: `conformance/runs/qa73-cargo-test.exit` (`0`). These are local ignored
run artifacts. After the run, the labelled container list contains only the 23
pre-existing containers, all created before this stage. No stage-owned container
remains. No arena container was operated on.
