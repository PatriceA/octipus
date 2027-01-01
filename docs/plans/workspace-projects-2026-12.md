# Workspaces as projects (2026-12)

Date: 2026-12-23
Status: phases 0, 1, 1b, 2, 3a, 3b, 3c and 3d, M1 and M2 built, the rest proposed. Checked by reading the code at `906f86c`; no
tests or app runs were done for this plan.

## Goal

Open a personal workspace, tell Companion what you want in one message, and
follow the resulting threads until each is done. The model is Projects in
[Claude Code](https://code.claude.com/docs/en/claude-projects.md): one
coordinator, many threads, shared instructions, memory, files and repositories.
It works the same on the web and in the mobile app, and changing project takes
two taps at most.

## Decisions

1. **A personal workspace is the project.** No `projects` entity. Files, notes,
   tasks, sessions, memory and Companion are already scoped to a workspace, and
   Companion has one controller per user and workspace
   (`companion_settings_scope_idx`).
2. **A thread is a light Companion goal with one session.** It reuses links,
   actions, events, claims and budgets instead of adding a second supervisor.
3. **Notes and to-dos stay separate per workspace.** This is an assumption, see
   [open questions](#open-questions).
4. **Shared spaces become projects in [phase 6](#phase-6-shared-projects).** The
   phases before it are for personal workspaces: Companion accepts nothing else
   (`assert_scope`, `routes/companion.rs`). The switchers still list spaces.
5. **The mobile app is part of the plan.** Flutter work happens in
   `PatriceA/mobile-octipus`; this repository supplies the API. The app gets the
   switcher first, then the project screens.
6. **A process, such as how merge requests are made, is a skill.** Octipus gets
   no merge request rules or settings. A skill applies to everything or to one
   workspace, like a memory fact.

## Where it stands

Paths are under `rust/crates/octipus-api/src/` unless they start with another
folder.

| Part | Exists | Missing |
|---|---|---|
| Home | Project home (`web/components/dashboard/project-home.tsx`), fed by `GET /api/companion/threads` | – |
| Threads | Goals, session links, queued actions (`routes/companion.rs`, `companion_dispatch.rs`) | A goal needs an outcome and criteria, and completes only with passed verification evidence |
| Setup | Repo registry, Companion standing instructions, workspace instructions, a repo list, model settings and skills per workspace | – |
| Parallel work | Worktrees for lanes and swarm children (`octipus-agent/src/swarm/worktree.rs`), checkout claims | A worktree per session |
| Schedules | `hooks.workspace_id` column | The create route never fills it; scheduled sessions use the default workspace |
| Switching | Web picker in the header (`web/components/workspace-picker.tsx`) | A count of what needs you elsewhere, a shortcut, and links that open the right workspace |
| Mobile app | Projects, Companion, to-dos, notes, alerts, and a separate Spaces area | Any choice of personal workspace: sessions and Companion always use the default one |
| Pull requests | `pr_create`, `pr_checks`, `pr_review_threads` tools | A stored link between a thread and its pull request |

### Three findings that shape the order

- **A chat's project folder does not reach its own turns.** A CLI root starts in
  the workspace files folder (`cli_host.rs:462`). Native tools read
  `projectPath` only when an execution environment is selected
  (`turn_tools.rs:1863`). The handoffs `43887d76` and `48067d3b` record this as
  unported. Without it, a worktree per thread would have no effect.
- **A repository row belongs to one workspace at a time.** `workspace_repos` is
  unique on user and path, and a scan from another workspace moves the row
  (`routes/workspace.rs:622`). Its `workspace_id` cannot mean "repositories of
  this project".
- **Claims already allow parallel worktrees.** `checkout()` in
  `companion_supervisor/maintenance.rs` stops at the nearest `.git`, which a
  worktree has. Two worktrees of one repository are different resources.

The gateway already accepts a workspace when a client connects
(`?workspace=`, `gateway/ws.rs`), and every personal API route reads
`X-Octipus-Workspace`. The mobile app needs no new protocol to work in another
workspace.

## Phase 0: use the session's project folder

Status: built. See [Project folder of a chat](../MULTI-REPO.md#project-folder-of-a-chat).

Prerequisite for phases 3, 4 and 5.

- Add one resolver for a personal session's `projectPath`. It accepts only
  paths inside the workspace files or the configured additional paths, and
  refuses a missing folder with a clear error.
- Use it for the CLI root's working directory, native tool context and the
  folder listing in the prompt. A swarm child's or lane's own worktree still
  wins.
- Allow `projectPath` on `spawn_agent` schedules, which fail today
  (`schedule_actions.rs:764`).

**Done when** a CLI root and a native root, both without an environment, create
a relative file in the chosen repository; a path outside the allowed folders
is refused; a chat without a project behaves as before.

## Phase 1: project home

Status: built. See [Project home](../WORKSPACE_DESK.md#project-home).

- Turn the desk into two parts: the Companion conversation, and the thread list.
  On a phone they are tabs.
- Add `GET /api/companion/threads`. Leave the `/api/sessions/desk` response
  unchanged, since other views use it. Share the state
  logic between both.
- Group threads as follows. The server decides the group.

| Group | Rule, first match wins |
|---|---|
| Done | The thread or goal is completed or cancelled |
| Needs you | Pending approval or question, failed or blocked run, or `needs_decision` |
| Working | Running agent or pipeline, or a queued action (shown as "Queued") |
| Paused | Paused by the owner, or its last run was stopped |
| Ready for review | The last run finished after the owner last reviewed the thread |
| Idle | Everything else |

- The composer sends to Companion. "Save for later" stays as a second action.
- With Companion off, show one setup card (model, then **Coordinate**) and keep
  the thread list usable.
- The default workspace keeps today's home screen. Other personal workspaces
  open on the project home.

Existing goals appear as threads, so this phase is useful before phase 2. The
workspace's own chats that belong to no goal are threads too, so the list also
works with Companion off.

`companion_goals.reviewed_at` and `POST /api/companion/threads/{id}/reviewed`
moved here from phase 2, because nothing else records a review. Chats have no such
mark, so a finished chat is Idle.

A goal that needs a decision opens the goal, not a session. `POST /api/chat` tells a
turn that did not succeed and finishes it without its client, so a message to
Companion is neither lost nor done twice.

**Done when** each group has an API test, a pending approval moves a thread to
Needs you, and the browser suite covers desktop, phone and Companion off.

## Phase 1b: switch workspaces quickly

Status: built. See [Switching workspaces](../WORKSPACE_DESK.md#switching-workspaces)
and the [API reference](../API.md#workspace-overview). Shared spaces have no
threads, so their counts are `null`. The overview takes a fixed number of queries
instead of one, because it reads threads with the code of the thread list.

Used by the web and the mobile app, so the server part comes first.

**Server.**

- `GET /api/me/workspaces/overview` returns each personal workspace and space
  the user can open, with how many threads need them, how many are working, and
  the last activity. One query, no per-workspace requests from the client.
- `GET /api/me/sessions/{id}/workspace` answers which workspace holds a session
  the user can open. Anything else is a 404.
- Notifications, approvals and push messages carry the workspace id and name.

**Web.**

- The picker shows the counts and puts the most recently used workspaces first.
  Rename, transfer and create move below the list.
- A keyboard shortcut opens it with the search field focused. The launcher finds
  workspaces by name too.
- Links to a session carry its workspace. Opening one from another workspace
  switches first and says so.

**Done when** counts match the thread groups in every workspace, a user never
sees another user's workspace, and a link from project B opens in B while A is
selected.

## Phase 2: light threads

Status: built. See [Project home](../WORKSPACE_DESK.md#project-home) and the
[API reference](../API.md#companion-threads). What differs or was left open here:

- Marking a thread done names the last result the owner saw (`through`). Newer or
  unfinished work refuses it.
- Only the owner promotes a thread; Companion has no tool for it. It can cancel
  one on the owner's words, as for a goal.
- The session is not pinned until the thread becomes a goal. Open threads are safe
  from the cleanup anyway.
- A thread refuses a token budget, also later.

**Data.** Migration on `companion_goals`: `kind` (`goal` or `thread`, default
`goal`). Outcome and criteria may be empty only for a thread, enforced by a
CHECK. `reviewed_at` exists since phase 1.

**API.** `POST /api/companion/threads` with `requestKey`, `title`, `request` and
an optional `projectPath`. One transaction creates the goal, session, link and
queued action. Repeating a request key returns the same thread. Add actions to
mark a thread done or cancelled.

**Companion tool.** `start_thread` does the same with a `basis` quote. "Fix the
login bug and look into slow search" becomes two calls, each quoting its own
part. The controller prompt gets three rules:

- answer quick questions directly;
- start one thread per independent task;
- send a follow-up to the existing thread instead of starting a new one.

**Rules that stay.**

- Companion can start threads only with supervision on and autonomy at
  coordinate or repair. The owner's own **New thread** button works without it,
  because owner actions carry no supervisor authority.
- Background check-ins cannot create threads.
- A thread has no token budget of its own at first. The dispatcher holds any
  goal with an explicit budget (`companion_dispatch.rs`), so it would never run.
- Only the owner marks a thread done. A finished run means Ready for review,
  never Done. Full goals keep their evidence rule.
- A thread can be promoted to a goal by adding an outcome and criteria.

**Concurrency.** The limit stays at the configured 2 (maximum 8). Queued threads
say what they are waiting for.

**Done when** one message with two tasks gives two threads, a retry creates no
duplicate, observe mode refuses the tool, and existing goal tests still pass.

## Phase 3: workspace setup

**Data.** Two tables, both deleted with their workspace:

- `workspace_projects`: `workspace_id`, `instructions` (up to 16,000
  characters), `revision`, `updated_at`.
- `workspace_project_repos`: `workspace_id`, `root_path`, `base_branch`,
  `is_default`. It stores the path, so one repository can be in several
  projects.

**Instructions.**

- Add them as a session-tier block in `compose_root`
  (`octipus-agent/src/service/compose.rs`), shown in the context inspector as
  "Workspace instructions".
- Swarm children and pipeline stages get the same block, or they would miss
  rules the root follows.
- Order: security preamble, role, persona, workspace instructions. They grant no
  permissions. Companion also sees them, next to its standing instructions.
- The static prompt is frozen per conversation (`freeze_drift`), so an edit
  applies to new sessions. The settings page says so.
- Only the owner edits them. An agent can suggest a change, not save it.

**First turn.** `POST /api/chat` and the gateway's `chat.send` accept a
`projectPath` but ignore it without saying so (`routes/chat.rs`,
`gateway/protocol.rs`). A client that creates a chat with its first message
needs it, so either honour it through the phase 0 resolver or refuse it.

**Repositories.** New threads start in the default repository. Companion sees
the project's list and names the repository when several exist. Paths are
checked again at every start.

**Model.** See [phase 3b](#phase-3b-model-settings).

**Memory.** Recall with a workspace already returns that workspace's rows plus
the global ones. Add a test that a fact saved in project A does not appear in
project B, and show on the memory page whether a fact is global.

**Done when** a new chat, a thread and a worker all receive the instructions,
another workspace does not, and one repository works in two projects.

**Built (3a), with these differences.**

- The text a conversation began with is kept in its own table
  (`session_instructions`), because children and pipeline stages build their
  prompts later than the root. Companion's conversation never ends, so it reads
  the current text.
- Conversations from before the update go on without instructions. A branch keeps
  what its chat has.
- A plain chat does not take the default repository; threads and Companion
  sessions do.
- Giving a workspace to another user deletes its instructions and repositories.
- `projectPath` of the first message is honoured. An existing conversation
  refuses another folder.

## Phase 3d: keep workspaces apart

Two pull requests, right after 3a.

**Reading (built).** An agent's note, knowledge and hook tools, the header search,
the `/sessions` command, the pipeline list and the note graph show what belongs to
the current workspace and what applies to everything. The same holds for changing
an entry: one of another workspace answers as if it did not exist. `/capture` and
`/todo` save in the workspace of the chat, each workspace has its own daily note,
wikilinks bind only inside their
workspace or to notes that apply to everything, and a role agent's pipeline runs
in the workspace of its task. Places that are meant to cover all workspaces ("My
work", the memory page, the switcher counts, what needs you) stay and name the
workspace of each entry. `/status` and `/abort` count and stop your agents in all
of them. An agent's page and its pipeline open from any workspace.

- A session without a workspace, such as a role agent's own heartbeat, still
  reaches every personal workspace.
- A wikilink that was bound across workspaces before shows as unresolved. Saving
  a note again binds it to the workspace's own note of that name.

**Deleting (built).** Deleting a workspace deletes everything that belongs only to it,
instead of turning it into entries of every workspace.

- Before it, a page shows what will be deleted, with counts by kind (chats,
  notes, documents, tasks, memory facts, files, secrets and so on), what stays
  (entries that apply to everything, every Git repository)
  and what is still running. The owner agrees by typing the workspace's name.
- The server requires that agreement too, and asks again when the content has
  changed since it was shown. Agents cannot delete a workspace.
- Running work is stopped first. Rows, search index entries and files go
  together; a delete that was interrupted is finished later, never left half done.
- The default workspace cannot be deleted.
- Usage costs and the audit log stay, without content. Archiving a personal
  workspace is not part of this: today only shared spaces can be archived.
- No Git repository is deleted, also none in the workspace's own folder. The dialog
  lists each by its path.

Built as described in [the API reference](../API.md#deleting-a-workspace). Every new
table needs a decision in
`rust/crates/octipus-api/src/routes/workspace_deletion/purge.rs`; a test fails until
it has one.

**Done when** an agent in workspace B cannot list or read a note of A, a deleted
workspace leaves no row, file or index entry of its own, everything of other
workspaces is still there, and a delete without the current agreement is refused.

## Phase 3b: model settings

Status: built. See [Model routing](../MODEL-ROUTING.md#models-of-a-workspace).

- A workspace can set its own primary, backup and executor model per topic, and a
  model for a role. The topic `background` has a primary only: its jobs are single
  calls. An empty field uses the general topic settings, which stay in effect.
- Order: chat, workspace, the user's own bindings, general topic settings. In a
  workspace the role's model comes before the topic's primary; backup and executor
  stay the topic's.
- Roles, their tools and their topic do not change. Agents, children, pipeline
  stages, schedules and background jobs follow the workspace of their conversation.
- A model the user may not use is refused when saving. One that was removed later
  fails with its name; it is not replaced silently.
- Nothing is copied into a session, as an earlier version of this plan proposed: a
  change applies to the next turn of every conversation. The CLI model and effort
  chosen in a conversation still apply on top.
- A workspace has no CLI model or effort of its own. Those belong to a registered
  model, so a second registration with other options does the same.

**Done when** two workspaces run the same request on different models, a planned
child uses the workspace's executor, a failed primary uses its backup, and an
empty workspace behaves as today.

## Phase 3c: skills for one workspace

Status: built. See [Skills of one workspace](../skill-selection.md#skills-of-one-workspace).
Unlike planned, a skill's place is changed on its expanded card, not in the edit
dialog, because a change there would lock the skill against learned patches. Agents
cannot change it. Skills set to Always had to reach the agents of a conversation
first; they do now.

Today a skill belongs to a user and is offered in every workspace. A team's merge
request process should apply at work and not in private repositories.

- A user's own skill gets an optional workspace, as memory facts have. Without one
  it applies to everything. Existing skills stay that way.
- Conversations of another workspace do not see it: not in the skill list of the
  prompt, not by automatic choice, not by name and not as a command. Agents,
  pipelines, schedules and vendor CLIs follow the workspace of their conversation.
- "Always on" can be set for everything or for one workspace, so a shipped or
  shared skill can be on in one workspace only.
- A skill learned from work in a workspace is proposed for that workspace. The
  owner can make it apply to everything.
- The skills page shows where a skill applies and changes it, with the same words
  as the memory page. Only personal workspaces can be chosen.

**Done when** a skill of workspace A is used there by a chat, a thread and a
pipeline, workspace B neither lists nor runs it, and skills without a workspace
work as before.

## Phase 4: a worktree and branch per coding thread

**Start.** Just before the first turn, the dispatcher creates a worktree named
`thread-<id>` with branch `octipus/thread-<id>`, using `create_worktree`. The
session stores the worktree path as `projectPath`, plus the repository, branch
and base commit. A retry reuses it.

| Case | Behaviour |
|---|---|
| Repository has uncommitted changes | Start from the base commit and tell the user those changes are not included |
| Folder is not a git repository | Use the folder itself; claims make threads take turns |
| Docker or SSH environment | Use the shared folder at first, as swarm children do, and say so |
| Creation fails | The thread fails with the reason. It never falls back silently to the shared checkout |
| A child of the thread | Works in the thread's worktree |

**Access.** The worktree folder is allowed for its own session only.

**Dependencies.** Do not link `node_modules`. The link is shared, so an install
in one thread would change the real checkout and every other thread.

**Cleanup.** The stale-worktree reaper removes a worktree that is clean and has no
new commits after an hour, once its process is gone. After a server restart that
would remove the folder of a thread that has not changed anything yet. Exclude `thread-` names and give
threads their own rule:

- Marking a thread done removes the worktree and keeps the branch.
  `remove_worktree` already refuses when work is uncommitted.
- Deleting the session or workspace lists worktrees with unsaved work first.

**Review.** The thread shows its branch, changed files and diff. **Merge
locally** uses the existing safe merge, one per repository at a time.

**Done when** two threads edit the same file of one repository at the same time
without touching the main checkout, a restart keeps both a thread with
uncommitted work and one with no changes yet, and tests leave no worktrees or processes behind.

## Phase 5a: schedules per workspace

- Write `workspace_id` when a schedule is created, and use it in
  `create_hook_session`. A schedule without one keeps using the default
  workspace.
- Refuse a workspace the user does not own, and skip archived ones.
- Offer two modes: continue one session (today's behaviour, the default), or
  start a new thread per run. The saved schedule is the authority for that
  thread. This is the one exception to "background work cannot create threads".
- If the previous run's thread is still working, skip the new run and record it.
- List the workspace's schedules on the project home.

**Done when** a schedule made in project B creates its run there and old
schedules behave as before.

## Phase 5b: pull requests on threads

**Data.** `companion_thread_prs`: goal, repository, number, URL, head commit,
state, checks, open review threads, last checked. Unique on goal, repository
and number.

**Finding the pull request.** Record it when `pr_create` succeeds. CLI agents
may use `gh` themselves, so also look it up by the thread's branch after each
turn.

**Watching.** A background check polls open pull requests with the owner's
GitHub credentials, slows down when nothing changes and stops at merge or close.
Session monitors do not fit: they fire once and last at most seven days.
Webhooks can come later, since many installs have no public address.

**Reacting.**

- The thread shows checks and review state. Failed checks or new review
  comments move it to Needs you.
- An optional **Fix automatically** switch, off by default, sends the failure to
  the thread. It stops after three attempts in a row and asks the owner.
- Comments and logs come from other people. They are passed as untrusted data
  with a flow label, and cannot approve anything.
- Octipus never merges by itself. A merge marks the thread Ready for review.

**Done when** a pull request opened by either route is linked, a failed check
shows once per commit, the attempt limit holds across a restart, and polling
stops after merge. Use a fake GitHub in tests.

## Phase 6: shared projects

A shared space can be a project too. A repository is optional: a project may collect
data or configure a system.

### 6a: project connections and proposed changes (first, can be tried alone)

**Connections (built, see [PROJECT-CONNECTIONS.md](../PROJECT-CONNECTIONS.md)).**

- An administrator who is an owner of the space adds an MCP server to it. It runs
  on, or is reached from, the host install. The login is stored for the space, never
  for a member, and members see neither the address nor the login.
- An owner releases tools one by one: read, ask first (with the proposals below),
  or blocked. New tools start as blocked. The owner, not the server, says which
  tools only read. Only reading runs directly; no tool that writes does.
- Owners, editors and commenters can use released reading tools at the same time.
- Connections of personal workspaces come later.

**Proposed changes (built, see [PROJECT-CONNECTIONS.md](../PROJECT-CONNECTIONS.md#proposed-changes)).** Working and writing are separate. By default the agent
of the member who asked does the work on that member's model and prepares the exact
calls.

1. The server checks the tool and the arguments. Mistakes go back to the agent.
2. The calls are stored as a proposal: tool, arguments, reason, requester, task and
   what the entry looked like. No model can change it afterwards.
3. Owners and editors approve, reject or return it with a comment. A changed
   proposal is a new one and needs its own approval.
4. The server makes exactly the approved calls, without a model, one at a time per
   connection. The rights of requester and approver are checked again first.
5. Where the owner named a reading tool for it, the server reads the entry again
   and stops when it changed.
6. Several calls can be one proposal. They run in order; the first failure stops
   the rest and shows what was done. A call that needs an earlier result is a new
   proposal.
7. A lost answer is "unclear". It is never repeated by itself.
8. The result goes to the requester's agent and to a log every member can read.
   Agents see that log and the open proposals before they propose.

Reading does not wait for this queue. A proposal survives the end of the agent that
made it and a restart, and expires after a time the owner sets.

**Done when** two members on two models propose changes to one test server: nothing
runs before approval, exactly the approved arguments arrive once, two changes to one
entry do not overwrite each other, and a restart between approval and answer does not
repeat a call. Tests use a fake MCP server in Rust.

### 6b: team project home and shared threads

Members see threads, who started them and what needs someone. An editor can take a
thread over. Instructions, repositories, skills and model settings belong to the
project; owners change them. Personal memory, mail and workspaces stay out.

### 6c: shared coordinator

- It turns requests into tasks, one agent per task, and hands them out.
- Addressed by a member, it runs on that member's model. Alone, it needs an API model
  an owner pays for, within the space's budget; without one it only acts when addressed.
- An owner may choose that the coordinator does all the work on such a model.
- A member's personal CLI login never serves other members.

### 6d: schedules in shared projects

A schedule belongs to the project and to the member who made it, and stops when that
member may no longer write.

### 6e: members on other installs

Their agents reach released reading tools through the host. Whether they may also
propose changes is decided after 6a has been used for a while.

### Order

6a needs only what spaces have today, so it comes right after 3b to be tried early.
6b and 6c follow phase 4, 6d follows 5a, 6e comes last.

## Mobile app

Three steps, each its own pull request in `PatriceA/mobile-octipus`.

### M1: workspace switcher

Status: built.

Needs the server part of phase 1b and can ship before the project screens.

**Switching.**

- The current workspace name sits at the top of Projects, Companion, To-dos and
  Notes. One tap opens a sheet, a second tap switches.
- The sheet lists recent workspaces first, with "2 need you" or "Working" next
  to each, and **New workspace** at the end. A search field appears from eight
  workspaces.
- Swiping the name left or right goes to the previous or next recent workspace.
  Holding the Projects button opens the sheet from any screen. Both are
  shortcuts; the tap always works, also with a screen reader.
- The app stays on the same tab after a switch and reopens in the last used
  workspace.
- Shared spaces appear in the same sheet, in their own group, and open the
  existing space screen.

**What a switch does.**

- One app-wide selection sets the workspace on every personal request and on
  the live connection. Space screens keep their own.
- Answers to requests from the previous workspace are dropped, so project A's
  sessions never appear in project B.
- Offline copies are kept per server, account and workspace. Unsent text and
  queued edits stay with the workspace they were written in.
- A live voice conversation is never moved. The app asks to end it first.
- If the workspace was deleted or moved, the app returns to the default one and
  says why.

**Alerts.** The Alerts tab shows every workspace, each entry with its name.
Approvals can be answered there without switching. Tapping a notification
switches to its workspace and opens the thread, also when the app was closed.

**Older servers.** Without the overview route the sheet shows names only.

**Done when** two taps switch from each of the four tabs, a slow answer from the
old workspace is ignored, a push from project B opens in B while A is selected,
and an offline edit made in A is sent to A after switching to B.

### M2: project home and threads

Status: built.

Needs phases 1 and 2.

- The Projects tab becomes the selected project's home: thread groups with
  Needs you first, and one field to tell Companion what to do.
- **New thread** also works with Companion off.
- A thread opens its chat, with **Mark reviewed**, **Done** and **Cancel**.
- The Companion tab and voice use the selected workspace's Companion. Voice
  started from outside the app uses the last selected one and shows its name.
- When Companion is not set up in a workspace, the existing model choice
  appears for that workspace.

**Done when** one message creates two threads on the phone, and a thread
changed on the web updates in the app without a restart.

### M3: setup, branches and pull requests

Follows phases 3 to 5.

- Read and edit workspace instructions; choose the default repository.
- Show a thread's branch and changed files, its pull request, checks and review
  state, with a link to GitHub. Merging stays on the web or GitHub.
- See, pause and run the workspace's schedules.

### Checks

Each step runs `flutter analyze`, `flutter test` and the browser preview checks,
then a pass on a real Android device for push, the swipe and the hold gesture.
iOS push is still untested, so M1 cannot claim it there until APNs is set up.
The app also has a plan for pairing with several servers. Workspace selection is
stored per server and account so both can exist together.

## Order and size

| Pull request | Depends on | Size |
|---|---|---|
| 0 Session project folder | – | M |
| 1 Project home | – | M |
| 1b Quick switching: server and web | 1 for the counts | M |
| M1 Mobile switcher | 1b server part | M |
| 2 Light threads | 1 | M |
| M2 Mobile home and threads (built) | M1, 2 | M |
| 3a Instructions and repositories (built) | 0 | M |
| 3d Keep workspaces apart: reading (built) | 3a | M |
| 3d Keep workspaces apart: deleting (built) | 3a | L |
| 3b Model settings (built) | 3a | M |
| 6a Project connections and proposed changes | 3b | L |
| 3c Skills for one workspace (built) | 3a | M |
| 4 Worktree per thread | 0, 2, 3a | L |
| 5a Schedules | 0, 2 | S |
| 5b Pull requests | 4 | L |
| 6b Team project home and shared threads | 4, 6a | L |
| 6c Shared coordinator | 4, 6b | L |
| 6d Schedules in shared projects | 5a, 6b | S |
| 6e Members on other installs | 6a | M |
| M3 Mobile setup, branches, pull requests | M2; each part follows its phase | M |

Start with 0 and 1, which can run in parallel, then 1b and M1. Release server
changes before the app version that uses them. After phase 3 the workspace
already feels like a project. Phase 4 is what makes same-repository work
parallel.

Each pull request follows [AGENTS.md](../../AGENTS.md): everything native in
Rust, the Rust gates, a browser check for UI, contract and docs updates, a
CHANGELOG entry, and cleanup of what tests start. User docs to update:
COMPANION-SUPERVISION, MULTI-REPO, HOOKS and CONFIGURATION.

## Risks

- **Cost.** Every thread and every Companion wake uses tokens. Existing daily
  and per-turn budgets apply, and ordinary progress must not wake Companion.
- **Over-splitting.** Companion may create too many threads. The home screen
  needs an easy cancel, and the prompt needs evaluation cases.
- **Disk.** Each worktree is a full checkout. Show the total and offer cleanup.
- **Overlapping edits.** Worktrees avoid collisions while working, not merge
  conflicts afterwards.

## Not in this plan

Coordinators messaging each other, moving a thread between workspaces, and
worktrees in Docker or SSH environments.

## Open questions

Each has a default, so none blocks phases 0 and 1.

1. **One list across projects?** Default: no, notes and to-dos stay separate.
   The switcher counts and the mobile Alerts tab cover what needs you elsewhere.
2. **Home screen of the default workspace?** Default: unchanged.
3. **Raise the limit of 2 parallel threads?** Default: keep it until phase 4,
   then decide from real use.
