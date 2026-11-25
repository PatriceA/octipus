# Repository foundation and seeds QA — 2026-11-25

Scope: pipeline item 26, implementation 427cd297, local branch rust-port.
No push or GitHub action. No live database access.

## Deliverable

Four unit tests cover queue-score integer limits, raw/JSON payload boundaries,
UTF-16 canonical key ordering, and preservation of explicit null/false/empty
user fields during preset backfill.

Seven new integration tests in
rust/crates/octipus-db/tests/storage_edges.rs use independently migrated,
throwaway Postgres containers:

- 24 concurrent claims have exactly one winner, increments do not lose updates,
  and concurrent takes return the value once.
- Expired counters restart without TTL; malformed bigint and overflow errors
  leave stored values intact; expired claims can be replaced; missing keys and
  closed pools preserve their documented results/errors.
- Queue dueBy is inclusive, equal-score jobs retain sequence order, and a
  transaction-locked head is skipped without deleting it.
- 24 consumers receive 24 different jobs; clear/pop do not affect another queue.
- Pub/sub spills above 7000 UTF-8 bytes, with 7000/7001-byte multibyte inputs,
  and retains Node's raw-string-to-JSON semantics.
- Missing/expired spill pointers are skipped and unsubscribe stops delivery.
- A missing presets table reports database code 42P01 without blocking later
  seeds (16 roles, 23 skills, 53 assignments). Restoring it and reseeding twice
  recovers three presets. Closed-pool seeding reports all four step failures.

One explicit manual benchmark exercises 100 checked set/get/push/pop cycles
(400 DB round trips). It has no machine-dependent time assertion.

## Issue fixed

Low severity, QA harness: storage_interop's Rust-to-Node subscriber previously
used blocking stdout reads and child.wait without deadlines. A peer failing
to emit ready/messages or exit could stall the suite indefinitely. Reads and
wait now use Tokio with 30-second deadlines; kill_on_drop is enabled.
Tokio's process feature is a dev-dependency only. Successful interop was
re-run; a deliberately hung Node peer was not injected.

No product defect was exposed by the executed cases. Production behavior
and Node reference directories were not changed.

## Commands and evidence

Working directories below are relative to
/home/patrice/Github Rep/octipus-rust. All foreground commands listed exited 0.

| Cwd | Exact command | Evidence |
| --- | --- | --- |
| rust | cargo test -p octipus-db --test storage_interop | Baseline: 3 passed, 0 failed |
| conformance | npm test | Baseline and final: 160 passed, 0 failed; security child: 14 passed |
| rust | cargo test | Baseline exit 0; final: 272 passed, 0 failed, 2 ignored across test binaries |
| rust | cargo build --release --bin octipus | Release build completed |
| conformance | npm run seeds | Baseline and final: fresh/second boot/drift/cross all zero diff |
| rust | cargo test -p octipus-db --test storage_edges --test storage_interop | Initial added cases: 6 passed, 1 ignored; interop: 3 passed |
| rust | cargo test -p octipus-db --test storage_edges benchmark_storage_round_trips -- --ignored --nocapture | 1 passed; 400 round trips in 1.84196556 s (excludes container/migration startup) |
| rust | cargo test -p octipus-db --lib --test storage_edges | 23 unit tests + 7 integration tests passed; 1 benchmark ignored |
| rust | cargo fmt --check | No formatting changes required |
| rust | cargo clippy --all-targets --all-features -- -D warnings | Exit 0 before and after final test additions |
| rust | cargo deny check | advisories ok, bans ok, licenses ok, sources ok |
| conformance | npm run lint | Checked 39 files; no fixes applied |
| conformance | npm run typecheck | Exit 0 |
| conformance | npm run coverage | Coverage ratchet passed; numbers below |

cargo fmt was run twice while writing tests; both exited 0. An initial
background cargo test launch returned a running PID without an exit code;
it is not used as validation evidence. Foreground baseline and final cargo
test runs above both returned exit 0.

Short final stdout evidence:

    test result: ok. 7 passed; 0 failed; 1 ignored
    test result: ok. 3 passed; 0 failed; 0 ignored
    fresh: zero diff
    second boot: zero diff
    drift: zero diff
    cross: zero diff

The default Rust suite ignores the new manual benchmark and the pre-existing
security CPU benchmark. The new benchmark was run explicitly as shown above.
npm emitted its existing Unknown env config "store-dir" warning; commands
still returned exit 0.

## Coverage and limits

Contract coverage: HTTP 112/796 (14.1%), client WS 4/26 (15.4%), server WS
6/24 (25.0%), MCP 88/88 (100%). Native coverage group remains notifications.
These are contract-operation counts, not Rust line/branch coverage; no
instrumented code-coverage run was made. This item's seed snapshot comparator
checks four rounds of Node/Rust parity; no new route group was made native.
Full HTTP/WS compare and web E2E were not run for this storage-only QA item.
The benchmark reports local latency only; it does not prove Node/Rust
performance parity.

Proxy table unchanged: /health, /metrics and the three registered notifications
operations remain native; remaining API groups and WebSockets remain proxied.
Static serving is unchanged.

Existing deviations remain: runtime pool connect timeout, no Rust background
kv sweeper until lifecycle cutover, Node spill message ordering versus Rust,
Subscriber pool lifetime, seed hash exponent formatting, and normalized seed
timestamps. Node subscriber read deadlines are now addressed.

Container cleanup and clean-commit verification are recorded in the plan
handoff; no octipus-arena-* container was operated on.

Cleanup commands (repository root, exit 0 and empty stdout each):

    docker ps -a --filter label=octipus-rust-test=1 --filter label=octipus-rust-test=1 --format "{{.Names}}"
    docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"
    docker ps -a --filter name=octipus-rust-db-test- --format "{{.Names}}"
    docker ps -a --filter name=octipus-contract --format "{{.Names}}"

Reference guard: git diff --exit-code 427cd297 -- src mcp-server web
returned empty stdout, exit 0. git diff --check also exited 0.
