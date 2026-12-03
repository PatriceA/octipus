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
