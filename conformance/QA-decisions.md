# Decision runner QA — 2026-11-25

Scope: item `d4e38f02`, implementation `c7fcbc3d` on `rust-port`.

Added five tests in `test/decisions-qa.test.ts`: exact baseline bytes and
fingerprint/summary/outcome/formatting drift; real CLI-to-npm subprocess
communication; missing baselines and empty reports; child exit codes
1/23/255 despite matching stdout; malformed JSON and unsupported backend;
and an observational 1000-report benchmark. Scratch data is private to each
test and removed in `finally`. CLI fixtures replace only the child npm
executable, assert its arguments/cwd and removal of `TSX_TSCONFIG_PATH`, and
leave committed baselines untouched.

Commands below ran in `conformance/` unless indicated. No retries.

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` before additions | 0 | 123 pass, 0 fail |
| `npm run decisions` | 0 | `node: companion-authority 30/31 correct, equals baseline` |
| `BACKEND=rust npm run decisions` | 0 | `rust: companion-authority 30/31 correct, equals baseline` |
| `npm test` after additions | 0 | 128 pass, 0 fail |
| `npm run lint` | 0 | Checked 22 files; no findings |
| `npm run typecheck` | 0 | No diagnostics |
| `npm run coverage` | 0 | HTTP 88/796; WS 4/26 + 6/24; MCP 15/88; native groups: none |
| `TSX_TSCONFIG_PATH="/home/patrice/Github Rep/octipus-rust/tsconfig.json" node --import tsx --experimental-test-coverage --test test/decisions-qa.test.ts` | 0 | 5 pass, 0 fail; 1000 comparisons: 11.54 ms, no timing threshold |
| `cargo fmt --check` (`rust/`) | 0 | No diagnostics |
| `cargo clippy --all-targets --all-features -- -D warnings` (`rust/`) | 0 | No diagnostics |
| `cargo test` (`rust/`) | 0 | Successful suite; PostgreSQL integration summary: 20 passed, 0 failed |
| `cargo deny check` (`rust/`) | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `docker ps -a --filter label=octipus-conformance=1 --format "{{.Names}}"` (root) | 0 | Empty stdout |
| `docker ps -a --filter label=octipus-rust-test=1 --format "{{.Names}}"` (root) | 0 | Empty stdout |
| `docker ps -a --filter name=octipus-rust-db-test- --format "{{.Names}}"` (root) | 0 | Empty stdout |

Focused instrumented coverage reports `src/decisions.ts` at 67.35% lines,
76.92% branches and 90% functions. This is the five-test CLI/unit run, not
coverage of the separate real backend runs; it does not instrument the real
Rust database path. Contract coverage is unchanged, and the coverage ratchet
does not measure code coverage.

No new bug or regression found. Existing limitation remains explicit in the
README's “Decision evals (plan §6 layer 3)” section: the Rust target invokes
Node's Companion check against a Rust-migrated throwaway database. Phase 3
must replace it with the native check. The 30/31 result retains the documented
known-gap unsafe allow; equality with the baseline is not 31/31 correctness.
Live-model evals were not run for this item.

The npm commands emit this warning:

```text
npm warn Unknown env config "store-dir". This will stop working in the next major version of npm. See `npm help npmrc` for supported config options.
```

PostgreSQL migrations emitted NOTICE messages; neither warning caused a
nonzero gate exit.

Proxy ownership remains as recorded in the plan: contract traffic is proxied
to Node; top-level health/metrics and static assets are native. No backend,
baseline, route registry, plan or frontend file changed. No outward Git action.
