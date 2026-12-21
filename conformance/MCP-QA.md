# Item 22 MCP QA — 2026-11-25

Implementation inspected and tested at `7c8b2678`, local `rust-port`.
Scope: all 88 MCP tools and the agent bridge client. No backend route was
made native. No Node reference source, web code or baseline was changed.

## Added tests

- `mcp-server/handler-edges.test.mjs`: four black-box integration tests, run
  against both MCP binaries. Invalid schema inputs do not dispatch REST calls
  and a later valid call succeeds; artifact slugs encode Unicode and reserved
  URL delimiters; settings preserve JSON scalars, containers and own
  `__proto__` properties, with non-JSON strings retained; malformed hook JSON
  cannot dispatch a partial update. Every fixture uses its own loopback server
  and MCP process, closed through test teardown.
- `mcp-server/bridge-client.test.mjs`: two shell-client tests. A 302 cannot
  send the parent capability or arguments to the redirect target. JSON
  argument values survive unchanged and exit status follows JavaScript
  truthiness, including truthy empty arrays and falsy null/false/zero/empty text.
- `../rust/crates/octipus-mcp/src/groups.rs`: two unit tests covering the
  complete ASCII encoding oracle captured from Node, UTF-8 width boundaries,
  empty input, and UTF-16 truncation before/inside/after an astral pair.

## Verification

All commands below exited **0**, without retries. Paths are relative to the
repository root. The initial existing suites ran before new tests were added:
`cargo test` (141 passed), `npm test` in `conformance/` (156 passed),
`npm test` in `mcp-server/` (35 passed, builds with `tsc` first), and
`npm run test:mcp-server` in `conformance/` (63 passed on each target).

| cwd | Final command | Evidence |
| --- | --- | --- |
| `rust/` | `cargo fmt --check` | no diagnostics |
| `rust/` | `cargo clippy --all-targets --all-features -- -D warnings` | finished successfully |
| `rust/` | `cargo test` | 143 passed, zero failed; MCP crate 31 passed |
| `rust/` | `cargo deny check` | `advisories ok, bans ok, licenses ok, sources ok` |
| `conformance/` | `npm test` | `tests 156`, `pass 156`, `fail 0` |
| `conformance/` | `npm run lint` | 35 files checked; no fixes |
| `conformance/` | `npm run typecheck` | no diagnostics |
| `conformance/` | `npm run test:mcp-server` | `tests 69`, `pass 69`, `fail 0` |
| `conformance/` | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run test:mcp-server` | `tests 69`, `pass 69`, `fail 0` |
| `conformance/` | `npm run coverage` | MCP 88/88; HTTP 111/796; WS 4/26 and 6/24; native groups none |
| `conformance/` | `MCP_SERVER_BIN=../rust/target/debug/octipus-mcp npm run compare` (twice) | both identify `rust/target/debug/octipus-mcp`; both report `No differences from the baseline` across 30 recordings |

Focused command `node --test mcp-server/handler-edges.test.mjs` exited 0 on
both targets (4 passed each). `cargo fmt` exited 0 while formatting added
unit tests. No failed test or lint run occurred during this QA.

The existing diagnostic benchmark ran in the final black-box suite: 32
sequential health calls, 37.24 ms Node and 36.88 ms Rust. These are single-run
observations, not a statistically established performance claim; tests assert
response correctness and cached authentication, with no flaky timing threshold.

No dedicated Docker listing tool was exposed by discovery; registered shell
was used for cleanup verification. Both commands exited 0 with empty stdout:

```sh
docker ps -a --filter label=octipus-conformance=1 --format "{{.ID}} {{.Names}}"
docker ps -a --filter label=octipus-rust-test=1 --format "{{.ID}} {{.Names}}"
```

No push, GitHub action or arena-container operation occurred.

## Limits and existing deviations

No new bug was exposed by these tests. Existing deviations from the
implementation handoff remain unresolved; zero diff describes recorded
scenarios, not every possible input. In particular:

- Eight embedding/media tools have real-backend coverage only of their disabled
  gate. Their enabled handlers are compared against the stub golden, not a
  configured real embedding/media lane. Four write calls record approval gates.
- Undefined-text protocol compatibility covers missing `content[0].text`, not
  every wrong backend result type.
- Settings JSON accepted by V8 but rejected by serde (very deep objects or
  overflowing numbers) is still sent as text by Rust.
- Bridge connection-failure wording differs between reqwest and Node.
- Existing 2d-1 deviations remain as recorded in the plan. Date-dependent
  trajectory paths remain tracked by item `9469b78f`; these compares ran on
  the baseline's 2026-11-25 UTC day and needed no baseline change.
- Recorded backend scenarios still contain the known Node assertion failures
  listed in `README.md`; comparison success means parity with those answers.
  It does not mean those backend assertions passed.
- npm emits `npm warn Unknown env config "store-dir". This will stop working
  in the next major version of npm. See \`npm help npmrc\` for supported config
  options.` Commands still exit 0.
- Coverage is contract-invocation coverage; no line or branch coverage was
  measured. The original Node suite uses internal functions; its Rust
  equivalent is the adapted black-box suite in `conformance/mcp-server/`.
- Full-stack web E2E, root reference suite and Rust-front comparison were
  not rerun: this QA is limited to item 22 and changes only tests.

Proxy table unchanged: all contract HTTP/WS groups still proxied; native
`/health`, `/metrics` and static serving remain as previously implemented.
