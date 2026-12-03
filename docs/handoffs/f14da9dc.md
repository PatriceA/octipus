# Durable long-running Rust gate execution (item #55)

## Completed scope

`rust/scripts/gate-run.sh` runs a long gate detached from the calling shell, so a foreground runner limit (the 1,800,000 ms SIGKILL seen in item #65 QA) no longer loses the result or leaks test resources.

- `start [-- CMD...]` starts the run in a new session (`setsid -f`) and prints its id. The default command is `cargo nextest run --workspace --no-fail-fast` (D11).
- `wait ID [SECONDS]` returns the run's real exit code, 124 while it still runs, and 125 when the supervisor died without recording a result. It can be called repeatedly, each call staying under the runner limit.
- `status ID` prints the state, and `stop ID` interrupts the run.
- `rust/target/gate-runs/<id>/` (ignored, per worktree) holds `log` (stdout and stderr together), `state` (`success`, `failed`, `interrupted` or `lost`), `exit` (written last and atomically) and `cleanup.log`.

Ownership: the run's `PATH` starts with a generated `docker` shim that adds `--label octipus-gate-run=<id>` to `run`, `create`, `container run|create`, `network create` and `volume create`. At the end of every run (success, failure or interruption) and on `stop`, the supervisor does two things. First it kills the processes in its own session, which includes the process groups that tests create with `setpgid`: SIGTERM, then SIGKILL after 10 s. Then it removes the containers (`rm -f -v`), networks and volumes that carry its own label. Another run's session and label are never matched. If the supervisor itself is killed with SIGKILL, `stop` still finds the processes by session id and the resources by label, and records `lost` with exit 137.

No test code changed. The existing `octipus-rust-test=1` labels and Drop cleanups stay as they are; the shim adds a second, per-run label.

`AGENTS.md` gained a "Long gate runs" section.

## Verification

- `rust/scripts/gate-run.test.sh` exited 0 with 25/25 checks passing, run twice. It covers success (exit 0), failure (real exit 3), a run still running (`wait` returns 124), interruption by `stop` (state `interrupted`, exit 143), a supervisor killed with SIGKILL (`lost`, `wait` returns 125, `stop` cleans up), and two concurrent runs. In each case it checks that the owned container is removed and that a grandchild in its own process group is killed. Stopping run A left run B's container and grandchild alive, and A's `cleanup.log` does not name B.
- Full workspace suite through the runner, at `HEAD` `7cf20369`: `scripts/gate-run.sh start` returned run `20261203T025929Z-2013570-24069`. The first `wait … 580` returned 124 while the run was still going. The second returned 100, the actual nextest exit code. The log is complete and ends with `Summary [790.768s] 1434 tests run: 1428 passed (135 slow), 6 failed, 41 skipped`. Afterwards `docker ps -aq --filter label=octipus-gate-run=<id>` returned 0 containers.
- The 6 failures are not caused by the runner. Running the 5 binaries directly with `cargo nextest run` and no runner: `tasks_parity` (2) and `cli_agent_parity`/`cli_agent_worker_parity` (2) failed the same way, while `artifacts_tool_parity` and `websearch_parity` passed. Details below.
- `bash -n` passes on both scripts. `shellcheck` is not installed and was not run. No Rust source changed, so fmt, clippy and deny were not rerun.

## Known-issue candidates

These are pre-existing and unrelated to this item. They are recorded here, not fixed.

1. `octipus-api::tasks_parity` `rust_matches_the_recorded_fixture` and `rust_matches_node` fail at `7cf20369` with or without the runner. Op 5 (`list_tasks` `view: next`) returns a different order or set than recorded, and the second test reports "Node no longer gives the recorded answers". The cause looks date-dependent (fixture tasks with due dates from 2020 and leases).
2. `octipus-tools::cli_agent_parity` and `cli_agent_worker_parity` (`*_matches_node`) fail in a lane worktree because `mcp-server` is not built there (`CLI tool bridge is not built. Run npm run build --prefix mcp-server.`). This is an environment precondition of the worktree.
3. `octipus-tools::artifacts_tool_parity` `rust_matches_node` is flaky under full-suite load: the `bundles` arrays have the same two entries in a different order. The comparison should sort them.
4. `octipus-tools::websearch_parity` `rust_matches_node` is flaky under full-suite load, with a `#15 {"tool":"#log"}` difference. It passes when run alone.

## Testing stage — item #55, 2026-12-03

Tested implementation commit `b0218bdc` in the assigned lane worktree. The existing self-check contains 24 checks (the implementation report's 25 was a counting error). Added 24 checks in `rust/scripts/gate-run.test.sh`: network/volume cleanup after success, interruption and supervisor loss; preservation of concurrent resources; repeated wait/stop; zero and invalid timeouts; exact stdout and argument preservation including empty arguments/newlines/literal shell text; exit 255; invalid and unknown IDs. The existing success/failure/child-process/container checks remain.

Found and fixed a medium-severity input validation defect: `gate-run.sh status .` and `status ..` accepted the run-root and parent directory as run IDs. `run_dir` now rejects both before filesystem lookup. Regression tests failed before the fix and pass afterwards.

### Gate record (runner-only scope)

Base HEAD: `b0218bdc`; tested working changes are committed with this note. Commands run from `rust/`:

| Command | Exit | Evidence |
| --- | --- | --- |
| `bash scripts/gate-run.test.sh` (baseline) | 0 | 24 `ok` lines, `0 failure(s)` |
| `bash scripts/gate-run.test.sh` (new regressions before fix) | 1 | `48 checks, 2 failure(s)`; only `.` and `..` failed |
| `bash -n scripts/gate-run.sh scripts/gate-run.test.sh` | 0 | No output; run twice during this stage |
| `bash scripts/gate-run.test.sh` (intermediate) | 2 | Test-file edit during execution caused `Syntaxfehler beim unerwarteten Symbol »(«`; test-stage mistake, rerun below |
| `bash scripts/gate-run.test.sh` (final) | 0 | `48 checks, 0 failure(s), 66s elapsed` |

`git diff --check` from the repository root exited 0. No line/branch coverage instrumentation was run; 48 is a check count, not a coverage percentage. The 66 s observation is a runner self-check timing, not a Rust/backend performance benchmark.

Acceptance: simulated success/failure/interruption and cross-run isolation pass, including cleanup of created containers, networks, volumes and checked child processes. A full workspace run exceeding foreground limits was not repeated here; the implementation-stage run above remains the only full-workspace evidence and exited 100, not 0. No Rust source or Node reference changed, so no Rust/conformance gates were rerun under this item's explicit runner-only testing instructions. This is not a green full-workspace gate record.

Known-issue candidates already have pipeline items: tasks date normalization `a073ff11`, artifact bundle order `7ce54713`, lane dependency/build setup `3343bdc0`, websearch determinism `6ff2ef31`. No duplicate items or shared-plan-file edits made. The documented Docker global-option labeling limitation remains; added bounded follow-up `00893955-034d-4caa-92e3-895f96e3c52d` to cover labeling and cleanup on the selected Docker endpoint. No pushes or GitHub actions performed.

## Address Review stage — item #55, 2026-12-03

The code review of `7b5a61ec` found one blocking defect: `cleanup_docker` swallowed Docker listing and removal failures (the `{ ...; true; }` group always succeeded), so a failed removal left containers behind while the run still reported a clean end, and `stop` could not retry because it did nothing once the `exit` file existed. Fixed in `rust/scripts/gate-run.sh`:

- `cleanup_docker` now tracks every `ps`/`ls`/`rm` failure, logs a retry hint to `cleanup.log`, writes `cleanup` = `ok` or `failed` and returns non-zero on failure. The command's exit code in `exit` is never changed by cleanup.
- `status` prints `cleanup=<ok|failed|unknown>`; `wait` keeps returning the command's exit code and warns on stderr when cleanup failed.
- `stop` on a completed run whose cleanup is not `ok` retries the Docker removal only (no session kill: the supervisor already killed the run's processes before writing `exit`, and its pid may be reused by another session). `stop` exits 1 while cleanup still fails.

Regression in `rust/scripts/gate-run.test.sh` (12 new checks, plus `success cleanup ok`): a mock `docker` refuses `rm` while a flag file exists; the run exits 5, `cleanup=failed`, `wait` warns, the container remains, `stop` exits 1; after the flag is removed `stop` exits 0, `cleanup=ok`, the container is gone, and `state=failed`/exit 5 are preserved.

### Gate record (runner-only scope)

Base HEAD `7b5a61ec`; changes committed with this note. Commands from `rust/`:

| Command | Exit | Evidence |
| --- | --- | --- |
| `bash -n scripts/gate-run.sh scripts/gate-run.test.sh` | 0 | no output |
| `bash scripts/gate-run.test.sh` | 0 | `60 checks, 0 failure(s), 90s elapsed` |
| `docker ps -aq --filter label=octipus-gate-run \| wc -l` | 0 | `0` leftover containers |

`shellcheck` is not installed on this host, so no shellcheck run. No Rust source changed, so cargo fmt/clippy/nextest were not rerun; the full workspace gate is still not green (last full run exited 100, see above). No pushes or GitHub actions performed.
