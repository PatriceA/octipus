# Remove Node from the backend tests

Status: proposed 2026-12-22. Nothing in it is built.

**Goal:** `cargo nextest run --workspace` passes on a machine without Node, and
CI no longer prepares the frozen Node backend. Afterwards the Rust tests define
how Octipus behaves, not the old code.

**Not in scope:** the web app, desktop app and TypeScript clients. They are built
with Node tools and are not the backend.

## Where Node is used today

About 320 of 3,500 Rust tests, in 101 test binaries, call Node. The number comes
from tracing each test's code. For `octipus-agent` it was checked against a real
run without Node: no test was missed, and up to 9 of 49 were false alarms.

| Group | Tests | What replaces Node |
|---|---|---|
| A. Live copy of a test that already checks saved answers | 40 | Nothing: delete the live copy |
| B1. Live comparison, in a file that can already record answers | 141 | Save the answers, check against them |
| B2. Live comparison, no recorder yet | 79 | Add a recorder, then as B1 |
| C. Uses the TypeScript fake model server | 26 | A fake model server in Rust |
| D. Runs Node beside Rust on one database | 19 | Mostly delete: that setup no longer exists |
| E. Loads sample plugins from the old source tree | 15 | Copy the samples into `rust/` |

Outside the Rust tests:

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
time, so expect less. **Pull requests stay at about 26 minutes until the image
job is faster**, which is why step 0 exists.

## Steps

Each step is one pull request and leaves CI green.

### Step 0. Make the image job faster (independent)

The Dockerfile compiles the whole backend from nothing on every run. Cache the
Docker layers and the Cargo build between runs. If that is not enough, run the
job on pull requests only when the Dockerfile, install scripts, migrations or
dependencies change, and always on `main`.

Trade-off of the second part: a broken image could be noticed after merging.

### Step 1. Delete what needs no replacement (A, D)

- **A:** delete the live copy and its Node script. First check that the saved
  answers cover the same cases.
- **D:** delete tests about sharing a database with a running Node backend. Where
  such a test also checks a Rust result, such as the rows a reminder writes, keep
  that part with saved answers.

### Step 2. Replace the helpers (C, E)

- **C:** port `conformance/src/fake-provider.ts` (395 lines) to one shared Rust
  test helper. Several Rust tests already have a small one of their own; start
  from those. The ported server must first pass the same tests as the original.
- **E:** copy the sample plugins used by `octipus-plugins` into its fixtures.

### Step 3. Save the remaining answers (B1, B2)

Largest step: 220 tests. Split by crate: tools, then agent and api, then the rest.
For each test:

1. Give it fixed inputs. A random or time-based case needs a fixed seed or clock.
2. Record Node's answer with the pinned commit and Node 26.15.1, as CI does.
   Record twice; both must be equal.
3. The Rust test must pass against the saved answer **before** the live
   comparison is deleted.
4. Where Rust differs on purpose, save the Rust answer and say why in the test.

Drop a test instead of saving it when it only describes a Node quirk that nobody
depends on. List every dropped test in the pull request.

### Step 4. Remove the reference

- Move the few files Rust tests still read (seven `conformance/baseline/`
  recordings and `scenarios/default.json`) into `rust/`.
- Delete `conformance/`, the Node test scripts, `node_reference.rs`, the CI steps
  "Setup Node" and "Prepare the frozen Node reference", and the full-history
  checkout. Install Chromium without `npx`.
- Replace the two upgrade scripts with a test that upgrades a saved database from
  the last Node version.
- Update `AGENTS.md` (the last sentence of D14), `AGENT.md`, `docs/TESTING.md`
  and `contract/README.md`.

**Done when** the full test run passes with no `node` on the `PATH`, and a CI
check fails if a Rust test starts Node again.

## Risks

- **Saved answers freeze Node's mistakes too.** They are easy to change on purpose
  later, which a live comparison is not.
- **No going back after step 4** to ask the old backend a new question. Tag the
  pinned commit (`1375058221fc9d4b766ced6450cf7d1bac20226f`) first; it is not in
  `main`'s history, so without a tag it could disappear.
- **A lost check is silent.** Compare the list of test names before and after each
  step, and explain every one that is gone.

## Decisions for the owner

1. **Whole-backend comparison:** delete `conformance/` in step 4? It is the only
   check of all HTTP routes against the old backend, but it is manual and needs
   Node. Recommended: run it one last time, record the result, then delete it.
2. **Image job:** may it run only on relevant pull requests, or on all of them
   with caching? Recommended: caching first, then decide.

## Found on the way, not part of this plan

`run_skill_script` (`rust/crates/octipus-api/src/skill_script.rs`) runs a skill's
`.js` file with `node` when the host has it, inside the offline sandbox. The
Docker image has no Node, so there it answers "not installed". That is backend
code starting Node at runtime, which D14 forbids. Either refuse JavaScript skill
scripts or run them in the QuickJS sandbox.
