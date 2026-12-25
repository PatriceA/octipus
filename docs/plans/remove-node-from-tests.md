# Remove Node from the backend tests

Status: steps 0 to 2 are done (2026-12-22). Step 3 is done for `octipus-tools`,
`octipus-agent` and `octipus-api` (2026-12-23), `octipus-models`, `octipus-memory`,
`octipus-rag`, `octipus-db`, `octipus-core`, `octipus-plugins`, `octipus-artifacts`,
`octipus-collab`, `octipus-cli` and the `octipus` binary (2026-12-24), so step 3 is
complete. Step 4 is done (2026-12-24): the old backend is no longer in the
repository, and this plan is complete.

**Goal:** `cargo nextest run --workspace` passes on a machine without Node, and
CI no longer prepares the frozen Node backend. Afterwards the Rust tests define
how Octipus behaves, not the old code.

**Not in scope:** the web app, desktop app and TypeScript clients. They are built
with Node tools and are not the backend.

## Where Node is used today

Before step 1, about 320 of 3,600 Rust tests, in 101 test binaries, called Node.
After step 2 about 222 did (groups B1 and B2, one test from D, one from E), and
about 135 did after the tools tests of step 3. Since step 3 was finished none do.
The numbers come from tracing each test's code. For `octipus-agent` it was checked against a real
run without Node: no test was missed, and up to 9 of 49 were false alarms.

| Group | Tests | What replaces Node |
|---|---|---|
| A. Live copy of a test that already checks saved answers | 40, now 0 | Nothing: delete the live copy |
| B1. Live comparison, in a file that can already record answers | 141, now 0 | Save the answers, check against them |
| B2. Live comparison, no recorder yet | 79, now 0 | Add a recorder, then as B1 |
| C. Uses the TypeScript fake model server | 26, now 0 | A fake model server in Rust |
| D. Runs Node beside Rust on one database | 19, now 0 | Mostly keep the Rust half (see step 1) |
| E. Loads sample plugins from the old source tree | 15, now 0 | Copy the samples into `rust/`, servers rewritten (see step 2) |

Outside the Rust tests, until step 4:

- `conformance/` (207 files, 23 MB) records and compares whole-backend runs. It
  is written in TypeScript and is not run by CI.
- `rust/scripts/upgrade-from-node.sh` and `upgrade-embedded-from-node.sh` start
  the old backend to test an upgrade. CI does not run them either.
- CI installs Chromium for the browser tests with `npx`.

## What it does for CI time

Less than expected. In the CI run of #652:

| Part | Time |
|---|---|
| Rust image job, the slowest job; about 25 of its 26 minutes build the image | 26 min |
| Each of the 4 test jobs: compiling | 10-12 min |
| Each of the 4 test jobs: running tests | 7-13 min |
| Preparing Node, per test job | about 20 s |

The Node tests take 36% of the test-running time, so removing every one of them
would save at most 3 to 5 minutes per test job. Converted tests still take some
time, so expect less. **Pull requests
also waited for the image job**, which is why step 0 exists.

## Steps

Each step is one pull request and leaves CI green.

### Step 0. Make the image job faster (done 2026-12-22)

On pull requests the image job builds the backend without the optimiser. The job
took 20 to 26 minutes before and 9 in its first run after. `main` still builds
the optimised image, so a problem that only appears there shows up after merging.

The Rust test jobs are now the slowest. #661 brought them from 17 to 25 minutes
down to 15 to 20.

### Step 1. Delete what needs no replacement (A, D) (done 2026-12-22)

**A: all 40 live copies are deleted.** Six of them checked something the saved
answers did not, so that was recorded first, twice, with the pinned commit and
Node 26.15.1:

| Test file | Was only checked live | Now in |
|---|---|---|
| `data_parity` | tool registration | `data-registration.json` |
| `tasks_parity` | tool schemas | `tasks-schemas.json` |
| `executor_parity` | files left behind | `executor-tree.json` |
| `filesystem_parity` | files left behind | `filesystem-tree.json` |
| `git_parity` | repositories left behind | `git-tree.json` |
| `shell_parity` | host service options | `shell-host-services.json` |

The saved test in `data_parity` also skipped itself on every machine outside
Berlin's time zone, CI included. It now runs everywhere.

**D: most of these tests were worth keeping.** Without Node they still check that
several workers never do the same job twice, or that Rust writes the right rows.

- 15 were kept and renamed, now without Node. Where they compared rows or requests
  with Node, those are saved (`cron-*.json`, `reminders.json`,
  `task-notifications.json`, `backup-manifest.json`).
- 2 were deleted, both in `cron_interop`, because they only described Node:
  `node_with_workers_on_consumes_the_same_topic` (its one Rust check, that a stale
  claim loses, is in `due_boundary_and_millisecond_claim_are_exact`) and
  `node_start_reports_a_taken_port_as_a_collision`.
- 1 moved to step 3, `alternating_credentials_match_node_without_cross_call_leaks`:
  it is a live comparison (B1), not a shared database.
- 1 never used Node:
  `export_binds_distinguish_missing_and_null_without_cross_artifact_reads`.

The 16 Node scripts that nothing starts any more are deleted. The workspace went
from 3,614 to 3,573 tests: 42 fewer, and one new for the shell options.

### Step 2. Replace the helpers (C, E) (done 2026-12-22)

**C:** `octipus-models/tests/common/fake_provider.rs` replaces the TypeScript
server for `octipus-models`, `octipus-agent` and `octipus-tools`. Before it was
written, the old server's answers to 169 requests were recorded twice; the new one
gives the same bytes, log and unmatched requests (`fake_provider_server.rs`).
Embedding numbers are compared by value. `embed_parity` uses it too, but still
compares live with Node (step 3).

**E:** four sample plugins are now in `octipus-plugins/tests/fixtures/`. Copying was
not enough: three of them started `node server.mjs`. Their servers are now small
Python scripts, like the other stand-in servers in the tests. `inproc-plugin` keeps
its `.mjs` file, because the tests check that it never loads.

One test counted under E moved to step 3:
`the_reader_runs_through_the_registry_and_answers_as_nodes`. It compares the Rust
Reader live with the Node Reader in `plugins/reader`. Since step 3 it is
`the_reader_and_a_sandboxed_package_run_through_the_registry`.

### Step 3. Save the remaining answers (B1, B2)

Largest step: about 222 tests. Split by crate: tools, then agent and api, then the rest.
For each test:

1. Give it fixed inputs. A random or time-based case needs a fixed seed or clock.
2. Record Node's answer with the pinned commit and Node 26.15.1, as CI does.
   Record twice; both must be equal.
3. The Rust test must pass against the saved answer **before** the live
   comparison is deleted.
4. Where Rust differs on purpose, save the Rust answer and say why in the test.

Drop a test instead of saving it when it only describes a Node quirk that nobody
depends on. List every dropped test in the pull request.

**`octipus-tools` (done 2026-12-23).** 88 tests started the old backend; none do
now. The new answers are in `tests/fixtures/node-answers/`, one file per tool and
one entry per case, read through `tests/common/saved.rs`. Both recordings were
equal although the second ran in another time zone and temporary folder.

Seven tests are gone:

| Test | Why |
|---|---|
| `cli_agent_run_parity::rust_run_matches_node` | Live copy of a test that checks saved answers |
| `cli_agent_worker_parity::rust_worker_matches_node` | Same |
| `knowledge_parity::vector_searches_match_node_with_a_fake_embedding_model` | Same |
| `knowledge_parity::vector_searches_match_node_on_two_controlled_dates` | Same |
| `monitor_parity::rust_created_event_monitor_misses_events_until_nodes_refill` | Only described Node's event subscriber |
| `octipus-cli` `peer_stdout` (2 tests) | Only tested a Node helper program that is deleted |

Two values are now checked less strictly. The run fingerprints of the CLI agents
were compared exactly with Node; five of Node's values are pinned in
`session_store.rs` instead. Token counts that depend on the length of the
checkout's path are masked in the CLI agent run, as they already were in its
saved answers.

The SSH tests in `environment_runtime_parity` needed `node` on the machine until the
product stopped starting it (see "Found on the way").

**`octipus-agent` and `octipus-api` (done 2026-12-23).** No test in these crates
starts the old backend, checked by running the converted tests with a trap in place
of `node`. That includes nine tests that started the whole Node backend. The 282 new
answers were recorded twice, the second time in another time zone and temporary
folder. Values that depend on the run (a temporary path, the to-do sort order, the end
date of a rejected proposal) are masked or fixed in the test.

Three tests and one part of a test are gone:

| Test | Why |
|---|---|
| `swarm_collect_parity::node_answer_above_pipe_buffer_arrives_whole` | Only tested the Node helper program |
| `tasks_parity::node_answer_above_pipe_buffer_arrives_whole` | Same |
| `prompt_sources::constants_match_the_node_sources` | `prompt_snapshots` pins the same text |
| Part of `pipeline_pg::dark_filed_notification_publishes_no_hub_event_like_node` | Only described Node; the check of Rust stays |

`pipeline_walk_parity::walker_matches_node` was marked `#[ignore]`, so CI never ran
it. It runs now. Five of its 108 scenarios keep Rust's answer on purpose: a decision
or a deferral holds only its own item (known issues #3, #7 and #43).

**`octipus-models` (done 2026-12-24).** The 9 tests that started Node, in seven test
files and `src/js.rs`, now check saved answers. Both recordings were equal, the second
in another time zone and temporary folder. The crate passes with a trap in place of
`node`, and every saved file was corrupted on purpose to see its test fail.

- `resolve.json` holds the answers to 20,774 cases as 48 tables, because many users
  get the same answers.
- `numbers.json` holds the 345 boundary numbers as text and the 200,000 seeded ones
  as one SHA-1 per 1,000.

One test is gone: `local_engine::manifest_copy_matches_node`. It compared the list of
local models with the old backend's copy, and the Rust list is now the only one.

**`octipus-memory` and `octipus-rag` (done 2026-12-24).** The 8 tests that started
Node, in four test files, no longer do. Both recordings were equal, the second in
another time zone and temporary folder, and both crates pass with a trap in place of
`node`.

- Three were live copies of tests that already checked saved answers, and are gone:
  `rust_recalls_like_node`, `rust_writes_like_node` and `rust_ranks_like_node`. Only
  they checked the exact times of a row, so the saved answers now hold each time as
  hours from the test's start instead of `<set>`.
- `chunk_boundaries_match_node` is now `generated_chunk_boundaries_match_node`. Its
  other half, the hand-written documents, was already saved.
- The reads in `index_rows_match_node` now run over the rows Rust wrote, not Node's.
  The test first checks that both are equal.

**`octipus-db`, `octipus-core` and `octipus-plugins` (done 2026-12-24).** No test in
eight test files starts Node any more. Two of them, `package.rs` and `registry.rs` of
`octipus-plugins`, were missing from the earlier count: they ran the Node Reader inside
the sandbox. Both recordings were equal, the second in another time zone and temporary
folder. All three crates pass with a trap in place of `node`, and each of the 23 saved
entries was corrupted on purpose to see its test fail.

- **Upgrading a database Node made** stays tested, also while Node is still migrating.
  A small Rust stand-in does what Node's migrator did: a test compares its SQL,
  statement by statement, with what Postgres logged from the real one. The list of the
  214 migrations Node applied is saved too, so changing one of them fails a test.
- **Vector indexes:** the saved answers hold what each step changed, not the whole
  schema, so a new migration does not break them.
- **Plugin service:** the Reader's content hash is masked, because it changes with every
  edit of that plugin. The sample plugin's hash is compared exactly.
- **Programs in the sandbox:** `fixtures/host-plugin`, a small Python server, replaces
  the Node Reader. The WebAssembly Reader is checked against Node's saved answers.

No whole test is gone. These parts are:

| Part | Why |
|---|---|
| Node half of `pool_queues_acquisitions_beyond_the_connection_timeout_like_postgres_js` | Only described Node's database library |
| Node runs on Rust's indexes in `vector_indexes_pg` | Only checked Node |
| The recorder in `manifest_parity` | Its answers were already saved |

#### `octipus-artifacts`, `octipus-collab`, `octipus-cli` and the `octipus` binary

**Done** (2026-12-24). The last five test files, and `cases/edge_cases.rs`, which used
Node through its parent file, now compare with saved answers. Nothing in `rust/` starts
Node in a test any more, so `node_reference.rs` and `node_command` are deleted.

- **Artifact bundles** are run, not compared as text: QuickJS runs each of the 27, with a
  memory and time limit, and must do what esbuild's bundle did in Node.
- **Shared documents:** Rust must read what Node wrote, and write the exact bytes Node
  read back. A newly seeded document is compared with the saved one, except for its
  random client id.
- **Vault keys:** the rows Node encrypted are saved and must still open, so a database
  Node left stays readable.
- **`octipus` commands** (`status`, `stop`, `logs`, `doctor`, `setup`…): ports, home folder
  and process ids are masked. The tests run in their own project folder.

These parts are gone:

| Part | Why |
|---|---|
| `rust_artifacts_like_node`, `rust_toolbox_like_node` | Their answers were already saved, and a second test compares Rust with them |
| `worker_scripts_are_nodes` in `octipus-api` | Compared the voice scripts with Node's copies; passed silently without them |
| Node half of `documented_prototype_lookup_deviation_is_explicit` | Only described Node |
| Node reading the rows Rust re-encrypted | Checked live one last time; Rust reads its own and Node's rows |
| Node's refusal of equal keys and its rerun in `maintenance_parity` | Only checked Node |

### Step 4. Remove the reference

**Done** (2026-12-24).

- **Recordings:** the Rust tests used about 120 KB of seven large recordings. Those
  parts are now in `octipus-api/tests/fixtures/node-recordings/`,
  `octipus-artifacts/tests/fixtures/node-pages.json` and
  `octipus-agent/tests/fixtures/default-script.json`.
- **Upgrade:** `rust/bin/octipus/tests/upgrade_from_node.rs` replaces the two upgrade
  scripts, and CI runs it. It loads a database the last Node version made (one user with
  a note, a task, a secret and an API token), runs `migrate`, `seed` and a first start,
  and checks that every row is kept, column by column. Only the text of the shipped
  skills may change, which `seed` updates. The user's session, API token
  and password must work, and the secret must decrypt. Embedded installs stay covered by
  `embedded.rs`, the update command by `scripts/install_test.py`.
- **Example plugins:** the Node Reader and Research are deleted. Their pages, which only
  existed there, are now part of the Rust plugins in `rust/plugins/`.
- **Page scripts:** the move showed that Octipus refused to install a WebAssembly plugin
  with a script in its page folder. That is fixed.
- **CI:** the test jobs have no Node setup, no full-history checkout and no `npx`.
  Chromium is downloaded directly, with a fixed version and checksum.
- **Guard:** CI runs the tests through `rust/scripts/without-node.sh`. It puts stand-ins
  for `node`, `npm`, `npx` and similar programs on the `PATH`, and fails if one is called.

#### The last comparison

Run once on 2026-12-24 with `main` at `64b08e28` (release build), then deleted.

| Run | Result |
|---|---|
| Node against its own recordings | 55 of 59 equal. The other four: the name of the test machine, one test request that is now larger, and a store key file this machine could not download |
| Rust against the recordings | All 59 differ, as at the end of the port. Every difference is listed below |
| Database seeds, Node and Rust | Equal except the text of the plugin-writing skill, which #676 changed on purpose |
| Decision sets | Rust answers 30 of 31 as expected, the same as Node |
| Browser tests against the Rust backend | 91 passed, 32 skipped, 45 failed. The 45 need data that only the simulated API has, or a page this empty install had not set up (Knowledge, Mail). They were newer than the skip list. None showed a fault in the backend |

Every Rust difference is one of these:

- **Accepted at the end of the port:** the list under "Rust compare: every delta" in
  [`ad09077b.md`](../handoffs/ad09077b.md).
- **Added or changed since:** the tool that offers a schedule (#688), full traces and
  their settings (#659), the plugin templates (#676), sign-in to MCP servers (#703), the file
  tools shown to local models (#667), a table of files per session, one more
  internal event listener, a larger event limit, and store data Rust could download.
- **Numbering only:** ids and hashes that shift because of the above.

#### What is gone

| Part | Why, and what still checks it |
|---|---|
| Whole-backend comparison (59 scenarios) | Needs the old backend. Rust tests cover the routes with saved answers |
| Contract coverage count (797 HTTP operations, 88 MCP tools) | Counted scenarios. `octipus-api/tests/native_registry.rs` still checks the route list |
| Black-box tests of `octipus-mcp` | Compared with Node's MCP server. `octipus-mcp` has its own tests |
| Browser tests against a real backend (91 passing tests) | Used the harness. The same specs still run in CI with a simulated API. **Three ran only there and are gone:** quick capture of a to-do, two sessions in the launcher, and the background work list |
| Decision sets through the harness | `octipus eval decisions` and a Rust test run the same 31 cases |
| Seeds from both sides | The saved database has Node's seeds; `seed` must keep them |
| Rust's keys and tokens read by Node | Only checked Node |
| `fixture_matches_the_conformance_baseline(s)` (3 tests) | Compared a fixture with the recording it was cut from |
| 10 snapshot and address tests in `rust/scripts/install_test.py` | Tested helpers only the old upgrade script used. `upgrade_from_node.rs` tests its own comparison |
| `make-pglite-fixture.sh`, `make-pglite17-fixture.sh` | Need Node. The two fixtures stay |

No test starts the web app against the real Rust backend any more. CI never ran
those tests, but they were the only such check.

## Risks

- **Saved answers freeze Node's mistakes too.** They are easy to change on purpose
  later, which a live comparison is not.
- **The old backend is out of the repository.** Its last commit,
  `1375058221fc9d4b766ced6450cf7d1bac20226f`, is not in `main`'s history but belongs to
  merged pull request #634, which GitHub keeps:
  `git fetch origin refs/pull/634/head` brings it back.
- **A lost check is silent.** Compare the list of test names before and after each
  step, and explain every one that is gone.

## Decisions

1. **Whole-backend comparison:** decided 2026-12-22. Run `conformance/` one last
   time, record the result, then delete it in step 4.
2. **Image job:** decided 2026-12-22. It runs on every pull request, without the
   optimiser (step 0).

## Found on the way

`run_skill_script` started `node` for a skill's `.js` file when the host had it.
Fixed on 2026-12-22: JavaScript skill scripts are refused, only Python runs.

In a "Remote machine" (SSH) environment, the Rust backend ran its commands and file
operations on that machine through `node -e`. Fixed on 2026-12-23: it now starts only
the remote account's `sh`, and the logic is in Rust (`environment.rs`, `remote_fs.rs`).
Node's saved answers for SSH stay the check; `tests/remote_fs.rs` adds the edges.

The five templates an agent starts a plugin from (`plugin_dev__plugin_template`) and
the skill "Write an Octipus plugin" made Node servers. Fixed on 2026-12-23: the
templates are Python with the standard library only, and the skill says so.

Work items deferred to the same time woke in random order. Fixed on 2026-12-23: the
first in plan order is named. A finished temporary folder could also be left half
deleted when a command ended at the same moment; it is now renamed first.
