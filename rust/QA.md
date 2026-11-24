# Phase 1a independent QA — 2026-11-24

Scope: workspace/core and the executable at implementation commit `5a49330f`.
No reference files under `src/`, `mcp-server/` or `web/` changed. No container
was created or removed by this stage. Migration, proxy, static serving and
Rust-front differential conformance remain later items.

## Commands and evidence

All Cargo commands ran in `/home/patrice/Github Rep/octipus-rust/rust`.

| Command | Exit | Evidence |
| --- | --- | --- |
| `cargo test` (baseline) | 0 | 6 binary + 11 core tests passed |
| `cargo test -- --nocapture` (first new regressions) | 101 | 26 passed, 4 failed; failures listed below |
| `cargo test -- --nocapture` (first fixes and process tests) | 0 | 32 passed, 0 failed |
| `cargo test -- --nocapture` (final expanded suite) | 0 | 34 passed, 0 failed |
| `cargo fmt --check` (before and after final fixes) | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` (before and after final fixes) | 0 | `Finished dev profile` |
| `cargo test` (final gate) | 0 | 11 binary + 2 process + 11 core + 10 config integration tests; 0 failed |
| `cargo deny check` (before and after final fixes) | 0 | `advisories ok, bans ok, licenses ok, sources ok` |

`cargo fmt` ran twice, exit 0 both times. Repository `git diff --check` exited 0.

## Tests added

- `crates/octipus-core/tests/config_edges.rs` (10 tests): numeric lower/upper
  bounds, overflow and malformed values; empty env precedence; cwd-relative file
  selection; literal dollar expressions; duplicate keys; quotes, export,
  multiline, BOM and CRLF; error redaction; 31/32/33 secret lengths and UTF-16;
  rejection/redaction of credentials in upstream origins; config benchmark.
- `bin/octipus/src/server.rs` (5 tests): query decoding and bearer precedence;
  204/302/503 upstream status handling; bounded response to a hanging upstream;
  Prometheus content type, status/histogram counts and isolated registries;
  scrape benchmark. Mock upstream tasks are aborted and joined after use.
- `bin/octipus/tests/process.rs` (2 tests): executable error exit and aggregate
  field reporting; real HTTP listener and JSON logs, SIGTERM and SIGINT while a
  health request is in flight, successful draining and process exit. Child
  processes are killed/reaped by a guard on failure; parent environment is
  cleared and no developer env file is loaded.

All fixture data is synthetic and private to each test. Benchmarks report
elapsed time without timing-based pass thresholds. Latest debug run:
10,000 config validations in 66.149312 ms; 1,000 scrapes in 27.379045 ms.
These are local microbenchmarks, not production throughput measurements.

## Defects and fixes

First regression run reproduced four failures:

1. **High — config error disclosure.** Parse an unterminated quoted value
   containing `test-only-sensitive-marker`; dotenvy included the input in
   Display/Debug errors. File parse errors now contain only line number and
   path, with a typed I/O/parse source.
2. **Medium — literal values changed.** Load `QA_BASE=base` and
   `QA_LITERAL=${QA_BASE}/$QA_BASE`; observed `base/_BASE`, expected literal
   expression. Replace expansion-based parser with a literal parser.
3. **Medium — valid Node quoting rejected.** A double-quoted value containing
   literal backslash-t failed with `LineParse`. Preserve backslashes except
   Node's double-quoted backslash-n conversion; support backtick/multiline
   quoting. Duplicate definitions use the last value in the file, as verified
   with Node `util.parseEnv`, before existing process variables take precedence.
4. **Medium — incorrect file location.** Supply a relative `ENV_FILE` with a
   separate cwd argument; previous loader searched the process cwd instead.
   Resolve it against the supplied cwd.

Additional hardening covers JavaScript UTF-16 secret length semantics and
rejects credentials in upstream URLs without including their value in errors.
The removed dotenvy dependency is absent from the updated lockfile.

## Coverage and limits

34 tests pass, including 17 new tests. No instrumented line/branch coverage
percentage was collected: `cargo --list` has no llvm-cov command and
`rustup component list --installed` has no llvm-tools component. No numeric
coverage claim is made. Node reference suites and differential conformance
were not rerun for this Rust-only item. No Postgres test is claimed: the
database crate and migrator belong to Phase 1b.

Logging intentionally retains the implementation's documented Node
`LOG_FORMAT`/TTY behavior. No decision D1–D5 was reopened; D6 remains open.
