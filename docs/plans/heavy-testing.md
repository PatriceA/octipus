# Heavy testing before the full version

Status, 2026-12-28: **steps 0, 2, 3 and 5 done, steps 1 and 4 built, the checklist of step 6
written**. The 20 clean runs of step 1 come from the nightly runs. The 24 hours of step 4 and
the checklist are open. The figures in "What exists today" come from reading the repository and from earlier recorded runs.

## What we want to know

Octipus has about 3,900 Rust tests and 850 browser tests. They check the parts
well. They say little about five questions:

1. Does the web app work with the real backend?
2. Can one user reach another user's data?
3. What is lost when something crashes?
4. Does it stay healthy for days, with a lot of data and several users?
5. What does it do with hostile or broken input?

## What exists today

| Area | Today | Gap |
|---|---|---|
| Web app | 850 browser tests, every `/api` answer invented in the browser | No test uses the real backend. An older run did (83 tests), but it was part of the Node comparison and went with it in #717 |
| Invented answers | Last compared with the real backend in November: 14 of 59 had drifted | No check since |
| Permissions | Single tests per feature | All operations and agent tools are swept since step 2 |
| Crashes | Clean stop on SIGTERM; restore of a backup; recovery inside pipelines | Tested since step 3 |
| Long runs | One 30-minute run on a copy of the owner's database, 18 December | Every night since step 4 |
| Hostile input | Single cases, such as broken plugin archives | Generated input since step 5 |
| Known issues | 95 entries in [the list](octipus-known-issues.md) | 6 are open or put off, which only shows after reading all 95 rows |

## Rules

- **Find failures, not speed.** Load here looks for errors, hangs and leaks.
  Measuring and tuning performance is separate and not part of this plan.
- **No Node in the backend.** The server under test is the shipped Docker image,
  which has none. New tests need no Node either: the browser tests are written in
  Rust, and the existing Playwright tests are not extended.
- **Pull requests stay fast.** Only a short part of step 1 runs on pull requests.
  Everything long runs at night on `main` or by hand.
- **No real data and no paid models in CI.** The models are played by the scripted
  server the Rust tests already use.
- **Every bug gets a test that fails first,** and its own pull request, unless a new
  test cannot pass without the fix.
- **Leave nothing behind:** the cleanup rules of [AGENTS.md](../../AGENTS.md) hold,
  also for runs that are killed.

## Steps

### Step 0. Sort the known issues (done)

Every entry already had a status; the open ones are now listed at the
[top of the file](octipus-known-issues.md#open). Of the regression tests the two
handoffs name, two were renamed when Node left the tests and the rest exist under
their name. A pipeline that kept an old question after a merge (#91) is fixed. The
limit on builds in parallel worktrees (#92) is in place since 26 December 2026.

### Step 1. The web app on the real backend

Start the shipped image and a fresh database, as `rust/scripts/install-fresh.sh`
does, plus the scripted model server, and drive the web app with nothing invented.
The model server is test code inside `octipus-models` today; it needs a small
program around it so that it can run on its own.

These flows, each checked again after a page reload:

1. First start: create the admin, set up a model, sign out, sign in, wrong password.
2. Chat: a streamed answer, a tool that asks for approval, stop, a lost connection
   during an answer, a long chat.
3. Files: attach, open, download, and one that is too large.
4. Notes, to-dos and calendar: create, change, delete.
5. Plugins: install, enable, use a tool, upgrade, uninstall.
6. Two users: invite, share a space, remove the member, and see that access ends.
7. A pipeline from start to finish with one approval.
8. A schedule that fires, and settings that survive a restart.

Flow 5 installs from a folder. A server refuses to read a store at a private address,
and a test is no reason to change that, so the store part stays with the Rust tests.

New browser tests are written in Rust, in
[`octipus-web-live`](../../rust/crates/octipus-web-live), and need no Node. Nothing is
added to `tests/web-live`.

The invented answers of the existing browser tests were compared with a filled real
server on 2026-12-27 (405 operations recorded, 211 GET routes compared by fields and types).
A few shared answers had drifted and are corrected. One hid a real fault: a secret that an
agent asks for could not be saved, because the web app asked for `/api/api/...`.
[`secrets.rs`](../../rust/crates/octipus-web-live/tests/live/secrets.rs) covers that
flow, and a test in
[`native_registry.rs`](../../rust/crates/octipus-api/tests/native_registry.rs) checks
that every address the web app names exists. The flow also showed that a message was
listed as waiting while it was being answered. Its pull request fixes that too, and
what turned up around it: an unsaved change to a waiting message was lost when the
message went, and one deleted in another tab looked like the end of the running answer.

**On pull requests:** flows 1 to 7, without the long chat. **At night:** the
[nightly workflow](../../.github/workflows/nightly.yml) runs all tests of the Rust set
three times, each on a fresh install. Flows 1 and 2 are in the Playwright set, which
runs on pull requests and on `main`.

Flow 5 exists: [`plugins.rs`](../../rust/crates/octipus-web-live/tests/live/plugins.rs).
It found that a message could go to an old chat instead of the new one; its pull
request fixes that.
With a plugin that has a required setting it found later that no such plugin could be
installed in the web app: the setup did not know the package that was being looked at.

Flow 6 exists: [`two_users.rs`](../../rust/crates/octipus-web-live/tests/live/two_users.rs).
It found nothing: a removed member loses the page that is open and gets 404 for
every address that worked before.

Flow 8 and the long chat exist:
[`nightly_schedule.rs`](../../rust/crates/octipus-web-live/tests/live/nightly_schedule.rs) and
[`nightly_long_chat.rs`](../../rust/crates/octipus-web-live/tests/live/nightly_long_chat.rs).
A schedule goes on after a restart, one that was due while the server was down runs
once, and settings, sign-in and chats stay. They found the following in the web app,
which their pull request fixes:

- A new scheduled task seemed not to be saved: the page showed the empty list of hooks.
- `* * * * *` runs every hour here, which the form did not say.
- The buttons in the list of tasks did not say which task they belong to.

Flow 7 exists: [`pipelines.rs`](../../rust/crates/octipus-web-live/tests/live/pipelines.rs).
It found the following, which its pull request fixes:

- Mission control and the sidebar always said that no approval waits.
- Mission control had no link to a pipeline's run.
- "Turn into… → Pipeline" was offered with a small model, which cannot start one.
- The page of a run that waits did not follow it once the approval was given.

Flows 3 and 4 exist: [`files.rs`](../../rust/crates/octipus-web-live/tests/live/files.rs),
[`notes.rs`](../../rust/crates/octipus-web-live/tests/live/notes.rs) and
[`todos.rs`](../../rust/crates/octipus-web-live/tests/live/todos.rs). Calendar events
need a Google or Microsoft account, so the browser only checks the to-dos due in the
calendar; events stay with the Rust tests. The flows found the following, which their
pull request fixes:

- Typing on while a new note saved itself lost text, or started a second note.
- A document that was too large disappeared without a word.
- A to-do deleted just before the page closed came back.

Flows 1 and 2 exist: [`tests/web-live`](../../tests/web-live), and light threads have a spec there too.
They found that approvals did not appear in an open chat, fixed in #745 in the
meantime, and the following, which their pull request fixes:

- Signing out left the session valid.
- `/stop` waited for the answer to finish, missed an answer that was just starting,
  and never dropped waiting messages.
- The setup guide ended on a page where nothing could be sent.

**Done when** all flows pass 20 times in a row without a retry.

### Step 2. Permissions between users

Create an admin, two normal users, a guest and a signed-out visitor, and give the
first user one of everything. Then call every operation in `contract/openapi.json`
as each of the others, with the first user's ids. The same for the messages of the
`/gateway` socket and the MCP tools.

Each operation gets an expected answer in a table: refused, or allowed and why.
A new operation without an entry fails the test, so the table stays complete.

This is a Rust test and runs with the others.

It exists: [`permissions.rs`](../../rust/bin/octipus/tests/permissions.rs) starts the
shipped server with one row in every table that is Alice's or her shared space's.
Then a stranger, a viewer of the space, a guest, an admin and somebody signed out
send every operation and every `/gateway` message with her ids. The test looks for
her data in each answer, compares her rows before and after, and listens on the
others' sockets for her events. What is meant to be so is in
[`expected.rs`](../../rust/bin/octipus/tests/permissions/expected.rs), each with its
reason; so are the operations that need more than a row, such as a mail server, and
therefore prove nothing here.

**Nobody saw, changed or heard anything of hers.** It found the following, which its
pull request fixes:

- A name or id that is taken was answered with 500. It is 409 now.
- Two saves of the first permission rule of a tool at the same moment failed with 500.

It also found answers of 500 that harm nobody. Fixed since:

- `GET /api/sessions/{id}/model-controls/catalog` for a model that is not available.
- `PUT /api/onboarding/standing-instructions` when two saves meet.
- `PATCH` and `DELETE /api/skills/topics/{id}` with an id that is not a UUID.

`GET /api/agents/{id}/run` for an agent of a shared space stays refused on purpose,
with a message that says so.

The tools an agent can call are swept in the same way, through
`POST /api/tools/{group}/tools/{name}/execute`. The MCP server needs no sweep of its
own: it only calls the web API with the token of the person who uses it.
No tool showed or changed another user's things. But after one tool call through this
API that was cut off, every later call of the same person failed for good.

**Done when** the table covers all operations, and every wrong answer is fixed.

### Step 3. Crashes and failures

Kill the server with SIGKILL in the middle of: a chat answer, a tool call, a file
upload, a plugin install, a pipeline stage, a backup and a migration. Start it again
and check:

- Everything that was confirmed to the user is still there.
- Nothing is stuck as "running", and nothing ran twice, such as a sent mail.
- No process, container or temporary file is left.

Then the same questions while the database restarts, the disk is full, a model
answers half and stops, or a model never answers.

It exists: [`crashes.rs`](../../rust/bin/octipus/tests/crashes.rs) kills the shipped
server during an answer, a command, a pipeline stage, the reading of a document, a
backup and the first migration, breaks off or silences the model, and restarts the
database. It takes about a minute, so it runs with the other tests, not only at night.
The full disk was tried by hand on a small mounted disk, as that needs root; its unit
tests are in [`save.rs`](../../rust/crates/octipus-tools/src/save.rs), and those of an
interrupted plugin upgrade in
[`consent_pg.rs`](../../rust/crates/octipus-plugins/tests/consent_pg.rs).

These cases passed as they were: waiting messages run once, the message that was being
answered is not run again and says so, a pipeline waits and asks before it repeats
work, and a half-written backup does not count. The following did not, which its pull
request fixes:

- With the built-in database, a killed server did not start again, and that database
  did not wait for the disk when it saved.
- A command or CLI agent went on after its server was killed, while a resumed run did
  the same work again.
- A model answer that broke off failed the turn; a refused connection was tried again.
- On a full disk, saving a file first emptied the old one, so its content was lost. A
  failed upload left half a file behind that nobody could see or delete, and the
  message was only "Internal server error".
- A plugin whose upgrade was interrupted stayed broken, with its working files put aside.

**Done when** each case passes, and the state after it is what the docs promise.

### Step 4. Long runs with a lot of data

A generator fills a database with invented data: 20 users, 100,000 messages, 10,000
notes and documents, 200 plugin calls an hour. These numbers are a first guess at
several times a busy install. A scripted crowd then works on it: chats, searches,
uploads, schedules and open web pages that disconnect and come back.

- **One hour every night, 24 hours by hand before a release.**
- Watch memory, open files, database connections, disk use, temporary files,
  queues and log errors. After a warm-up none may keep growing.
- First find out what the 0.74% failed requests of December were.

It exists: [`long_run.rs`](../../rust/bin/octipus/tests/long_run.rs), an hour at night. How to
run it for longer is in [Testing](../TESTING.md#long-runs).

The 0.74% of December were most likely two addresses that failed each time: that run asked
for 271 pages in turn, and two of 271 are 0.74%. Its record names none. The catalogue of
models of a chat failed each time until step 2. The other is not known, and no page answers
with a 5xx today.

The first runs found the following, which its pull request fixes:

- **Every finished run of an agent stayed in the memory** until a restart. The clean-up
  after ten minutes existed, but the Rust server never started it. The list of agents
  asked the database about each of them, and took up to eight seconds after 20 minutes.
- **The Docker image did not know its version.** It took it from a file of the source code
  and said 0.0.0 without it, so the store refused every plugin that needs a newer one. The
  manual behind `/docs` was missing for the same reason, and the page of the local engine
  failed on a server without the source code.

**Done when** 24 hours pass with no crash, no unexplained 5xx and no steady growth.

### Step 5. Hostile and broken input

Generated input for everything that reads data from outside: plugin archives,
manifests and signatures, `/gateway` messages, mail, calendar files, uploaded
documents, model streams, web pages and backup archives.

It uses `proptest`, which runs with the pinned Rust as normal tests, with a small
number of cases on pull requests and many at night. `cargo-fuzz` needs a nightly
compiler and comes later, only for parsers where `proptest` finds something.

It exists: [`octipus-hostile`](../../rust/crates/octipus-hostile/src/lib.rs) makes the
input, and `hostile.rs` in eight crates feeds it to every reader: plugin archives,
manifests, signatures and the store's index, plugin answers, `/gateway` messages and
form fields, mail, web pages, feeds, office documents, sound, model answers and streams,
pictures, SAML, passkeys, collaborative notes, shared skills, repositories and the code
in them, and the agents' code mode. Octipus reads no calendar files, and Postgres' own
program reads the backups. How to run it is in [Testing](../TESTING.md).

It found the following, which its pull request fixes:

- **One mail could stop the server.** An unusual space, such as a vertical tab, in the
  header of the sender check filled the memory. Anyone who knew the address of the mail
  channel could send it.
- **One sign-in answer could end the server** when SAML is set up: thousands of nested
  tags overflowed the stack, before anybody was signed in.
- A document with one line of thousands of `#`, or the export of such an answer to Word,
  kept a processor busy for a quarter of an hour or more.
- The export of an answer with a code block such as "```c#" never ended.
- **A spreadsheet of a few kilobytes** with one value in a far corner, or one long text
  named by many cells, took gigabytes.
- Unclosed or deeply nested tags in feeds, scraped pages, pages of artifacts and mail
  kept a processor busy for minutes to hours; so did deeply nested code in a repository.
- A YAML file with thousands of `- ` in a row, in a repository or a shared skill, ended the
  server at once.
- Merging two versions of a note with thousands of equal lines took most of a minute and
  gigabytes.
- A model provider that never ends a message filled the memory.

**Done when** each reader refuses bad input with an error: no panic, no hang, no
unbounded memory.

### Step 6. Real use

What only a person and real services can show. [One checklist](../QA.md) of about an hour
replaces the manual scenarios that were there:

- Fresh install with Docker, and on Windows through WSL2.
- Upgrade of a copy of the owner's install, then backup and restore on another machine.
- One real model of each kind: an API, a CLI agent and a local one.
- Real mail, calendar and one chat channel.
- Desktop app, and the web app on a phone.
- The plugin store, and the renewal of its key file.

Then the owner uses that version daily for two weeks.

**Done when** the checklist passes and two weeks bring no data loss and no blocker.

## Order

Step 0 and step 1 first: step 1 builds the running system that steps 3 and 4 need.
Step 2 needs nothing and can go in between. Step 6 comes last, on a version that
passed the others.

| Step | Pull requests | Runs |
|---|---|---|
| 0. Known issues | 1 | – |
| 1. Web app on the real backend | 2: the frame with flows 1 and 2, then the rest | pull requests (part), night |
| 2. Permissions | 1, plus fixes | pull requests |
| 3. Crashes | 1 | pull requests |
| 4. Long runs | 1, plus fixes | night, by hand |
| 5. Hostile input | 1 or 2, plus fixes | pull requests (few cases), night |
| 6. Real use | 1 for the checklist | by hand |

## When it is a full version

- Steps 1 to 5 are green for seven nights in a row on `main`.
- No open known issue loses data, leaks data or blocks a user.
- Step 6 is done.

## Decisions for the owner

1. **Data for step 4.** Recommended: invented data only. A copy of the real database
   finds more, but it holds private data, so that run would happen on the owner's own
   machine and only its totals would be shared.
2. **Paid models in step 6.** Recommended: by hand, with the owner's own keys and a
   spending limit. No paid run is planned before that.
3. **A nightly run on `main`.** It adds a scheduled workflow. The repository is public,
   so GitHub's standard runners cost nothing. Recommended: yes, from step 1.
