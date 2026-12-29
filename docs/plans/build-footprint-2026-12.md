# Build, install and runtime footprint (December 2026)

Measured on 2026-12-28 on the main development machine (24 cores, 78 GB RAM,
`jobs = 12`) at `main` 71483ee. The goal is fewer gigabytes on disk and in RAM:
for people who install Octipus, for local development and for CI.

## Measurements

| What | Disk | Time | Peak RAM |
| --- | --- | --- | --- |
| Native install (`scripts/install.sh`), fresh `target/` | 3.1 GB | 9 min 38 s | about 9 GB in one rustc |
| Native install, everything it leaves behind (toolchain, crate sources, clone, `target/`, binaries) | about 5–5.5 GB | | |
| Fresh `cargo test --workspace --no-run` | 34 GB, of which 127 test binaries are 29.4 GB | 6 min 44 s (release deps not shared) | 37 GB, compilers and linkers together |
| Main checkout `rust/target/` after months of work | 87 GB (debug 76 GB, release 9.5 GB) | | |
| Running backend (`octipus serve`) | | | 266 MB RSS, steady |

Where the time and memory go:

- `octipus-api` is 320k lines in one crate. Compiling it alone takes 172 s at a
  peak of 8.7 GB (`-Z time-passes`): crate metadata 76 s, monomorphization 73 s,
  borrow checking 40 s, type checking 35 s. A `cargo check` after a touch takes
  2 min 6 s. Every downstream crate and test waits for it.
- Each integration test file is its own binary that links the whole dependency
  graph: an `octipus-api` test binary is 450–620 MB. 127 binaries make up 29.4 GB
  of a fresh test build, and up to 12 of them link at the same time.
- Cargo never deletes the artifacts of earlier builds. The main checkout holds
  223 large test binaries, 96 of which are stale copies (63.5 GB together), and
  `target/release` is three times the size of a fresh build.
- The release binary is 318 MB: 140 MB code, 95 MB read-only data. The
  read-only data includes the 40 MB Postgres 18 bundle and a 29 MB Postgres 17
  bundle that exists only to import the PGlite clusters of Octipus v0.1 and v0.2.
- The running backend keeps about 170 MB of its 266 MB in nine glibc malloc
  arenas of 10–30 MB each, a fragmentation pattern typical of glibc under a
  multi-threaded Tokio runtime.

The install link exists and the repository is public: the README's native
install pipes `scripts/install.sh` from GitHub. It builds from source, so a
recipient needs Rust, a C toolchain, about 5.5 GB of disk, about 10 GB of RAM
and 10 minutes on a fast machine (30 or more on a 4-core laptop). It installs no
web app unless `OCTIPUS_WEB_DIST` points to a built bundle, so the link as it
stands gives an API without a browser UI. GitHub Releases carry no backend
binaries.

## Plan

The phases are independent; each is one change on `main` with its own check.

### Phase 1: integration tests in one binary per crate (largest local and CI win)

Move each crate's `tests/*.rs` into modules of one test target per crate
(`tests/it/main.rs` with `mod admin_dark; mod agent_tools; ...`, or
`autotests = false` plus one `[[test]]`). One shared `mod common;` per crate
replaces the 77 per-file copies in `octipus-api`.

- Expected: about 127 test binaries become about 20; the 29.4 GB of test
  binaries drops to roughly 5–7 GB, a fresh test build from 34 GB to about
  10–12 GB, and link RAM falls with the number of concurrent links. Each of the
  four CI shards links 20 binaries instead of 127.
- Side effect: one copy of the test helpers per crate fixes the Postgres test
  container name clash (each copy had its own sequence counter).
- Work: `mod common;` becomes `use crate::common;` (or `super::`) in each file;
  cross-crate `#[path]` includes stay valid because outline-module paths are
  relative to the including file. Rewrite the `binary_id(...)` filters in
  `rust/.config/nextest.toml` to `binary_id(<crate>::it) & test(/^<module>::/)`
  so the serial groups keep working. Docs and handoffs that quote
  `--test <name>` become `--test it <module>::`.
- Risk: under plain `cargo test` the modules share one process, so tests that
  change process-wide state (environment, current directory) could interfere.
  The gate is nextest, which runs every test in its own process, so CI behaviour
  is unchanged. Check: a full `cargo nextest run --workspace` before and after
  with the same pass count.

### Phase 2: prebuilt release binaries (largest win for people who install)

Build `octipus` and `octipus-mcp` for Linux x86_64 and arm64 (and macOS) in the
release workflow, together with the built web bundle, and attach them to the
GitHub Release with SHA-256 sums. `install.sh` downloads the archive for the
platform by default and keeps building from source behind `--from-source` (and
as the fallback where no archive matches).

- Expected: an install goes from about 5.5 GB, 10 GB RAM and 10–40 minutes to
  about 0.4 GB and under a minute, with no Rust toolchain, and the web UI works
  out of the box. This is what makes the link shareable.
- Work: a matrix job in `release.yml`, an archive layout, the download and
  checksum step in `install.sh`, a README update. The pinned Postgres bundle
  stays inside the binary (decision D1 is unchanged).

### Phase 3: stale artifacts and binary size

- Add `rust/scripts/target-trim.sh`: when `rust/target` exceeds a threshold
  (default 40 GB), run `cargo clean` for the debug profile. Brings the main
  checkout from 87 GB to the size of one fresh build. A tool such as
  `cargo-sweep` would keep the warm cache but adds a dependency; take it only if
  full rebuilds after a trim become a nuisance.
- Move the Postgres 17 legacy bundle behind a cargo feature that the release
  and install builds enable only while v0.1/v0.2 imports are still supported, or
  drop it once those releases are out of support. Saves 29 MB per binary and the
  download and copy in `build.rs`.
- Keep symbols in release builds for readable panic backtraces; stripping would
  save about 50 MB of file size but nothing at runtime.

### Phase 4: runtime memory

- Start the backend with `MALLOC_ARENA_MAX=2` (start script and Docker image)
  and compare RSS after an hour against the 266 MB baseline. If the saving is
  real but small, try `mimalloc` as the global allocator instead, which also
  helps throughput.
- `/api/models/usage` runs two full aggregates over `cost_log` (223k rows,
  about 60 ms each) at every phone poll. The two queries now run concurrently;
  next, let the phone pass `since` or cache the answer per user for 60 s.

### Phase 5: split `octipus-api` (root cause of build time and compiler RAM)

Extract self-contained route groups into their own crates behind the shared
`AppState` and pipeline types, starting with the largest leaf groups. Each
extracted crate compiles in parallel with the rest and is only rebuilt when it
changes, which cuts both the 172 s critical path and the 8.7 GB single-process
peak. This is several days of work and is planned separately: first measure
which modules are the largest and have the fewest inbound dependencies.

**Outcome of the first cut (2026-12-29): not merged.** A trial moved 43.5k lines
(14 %) of `octipus-api` into a new `octipus-api-core` crate behind a `Host`
trait (`AppState = dyn Host`), including about 35 database-only route groups,
and registered their 134 handlers inside the new crate. Measured A/B against
`main` 36534662d on the same machine:

| Step | `main` | Split | Change |
| --- | --- | --- | --- |
| `cargo check -p octipus-api` after a touch | 76 s, 4.6 GB | 70 s, 4.3 GB | −8 % |
| `cargo build -p octipus-api` | 163 s, 200 s CPU, 8.87 GB | 158 s, 181 s CPU, 7.76 GB | −3 % wall, −9.5 % CPU, −12.5 % RAM |
| `cargo build -p octipus` after a touch | 166 s, 8.69 GB | 153 s, 7.77 GB | −8 % wall, −11 % RAM |

That fell short of the 20 % bar set for the change, so the branch was dropped.
Cost does not follow line count: the moved code costs about 15 s and 1.6 GB on
its own, and removing it saves only about 20 s of CPU and 1.1 GB from
`octipus-api`. The remaining 180 s and 7.7 GB come from the code that stays:
the domains that use most of `AppState` (gateway, agents, channels, voice,
plugin host, tasks) and their roughly 350 handlers, where generic and async
instantiation dominates (monomorphization 73 s and crate metadata 76 s in
`-Z time-passes`). Touching a file in the extracted crate still rebuilds all
of `octipus-api`, since it depends on that crate. A worthwhile split would have
to cut out those heavy domains behind narrow traits, so that `octipus-api` no
longer needs to be rebuilt when they change; a dynamic `Host` indirection over
the light domains alone does not pay for itself.

### Separate track: the mobile start screen

Tracked in the mobile repository: shorten the LAN probe connect timeout (up to
15 s away from home), stop awaiting the WebSocket before the home screen, show
the cached thread list instead of a spinner that waits for five requests, start
push setup after the first frame, keep the token in memory, bundle the fonts,
resize the background image, and ship per-ABI builds instead of a 172 MB
universal APK.

## Expected result

| What | Today | After |
| --- | --- | --- |
| Install for a new user | about 5.5 GB, 10 GB RAM, 10–40 min, no web UI | about 0.4 GB, under a minute, web UI included |
| Fresh test build | 34 GB, 37 GB peak RAM | about 10–12 GB, lower link peak |
| Main checkout `target/` | 87 GB and growing | bounded at about one fresh build |
| Backend RSS | 266 MB | to be measured with `MALLOC_ARENA_MAX=2` |
