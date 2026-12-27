# Enrichment Features

End-user-facing capabilities layered on top of the agent runtime. Each ships as
a tool/service + REST route + web page.

## Reading a web page

The core no longer has a reader of its own. Reading a page in a clean view is
the example plugin, Reader (`rust/plugins/reader`, see
[PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#bundled-plugins)), which an admin
installs under Admin → Plugin packages → Bundled.

What stays in the core is the fetch and extraction that the plugin host
scope `web:read` runs. The
fetcher is SSRF-guarded and capped at 5 MB. Extraction strips boilerplate and
rebuilds the article from an allowlist of tags.

## Deep Research

The core no longer has a research module of its own. Researching a question in
the background is the example plugin, Research (`rust/plugins/research`, see
[PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#bundled-plugins)), which an admin
installs under Admin → Plugin packages → Bundled. It is the core research
module moved out, with what changed:

| | The core module (removed) | The plugin |
|---|---|---|
| Start | `POST /api/research { question, depth }`, a background job | `start_research` (write: the page asks the user), host scope `agent:run`: a background run of the host's own `research` agent, as the user |
| The work | A fixed pipeline on the `research` lane: plan sub-queries, SearXNG search, SSRF-guarded fetch of each hit, one synthesis call returning JSON, citations checked against the fetched sources (`quick` / `standard` / `deep`: 1-4 searches, 4-14 sources) | The `research` role's agent with web search and fetch (the host's own tools, under the user's rules), the user's knowledge and documents; the depth sets how many searches and sources the prompt asks for; the report asks for numbered sources the agent actually read. Bounded by the host: runs and starts per hour, a token budget per run, the daily plugin allowance, spend budgets, 20 minutes |
| Status | `GET /api/research/:jobId`: stage (planning, searching, reading, synthesizing) and the structured report | `research_status` (read): status, stage and the Markdown report; withheld above the plugin's protection level (1) |
| Saving | Always, as a document (category *Research*) indexed into the knowledge base, plus one *Review research* to-do | When the user asks (`save_report`, `documents:write`): a document (category *Research*, indexed when an embedding model is there), and saving again updates it; no to-do |
| Spaces | Personal only | Personal only (`agent:run` is refused in a space) |

What stays in the core is what the plugin runs on: the `research` role and
lane, the web search tool, the guarded fetch, the documents and the
background-job table.

## To-Do List

The user's personal to-do list. Agents can add, update, and complete items.

- Tool: `rust/crates/octipus-api/src/routes/tasks/tool.rs` (`TasksTool`, displayed as **To-Do List**; tool id stays
  `tasks`, route `/tasks`)
- Route: `rust/crates/octipus-api/src/routes/tasks.rs`, recurring items via `rust/crates/octipus-api/src/routes/recurring_tasks.rs`
  + the scheduler
- Web: `web/app/tasks/page.tsx` (sidebar entry **To-dos**) and `web/app/today/page.tsx` (**Today**)

Distinct from `rust/crates/octipus-tools/src/task_state.rs` — a read-only inter-agent/workflow state tool
that shares neither storage nor concept.

**Today and note links.** `/today` (`web/app/today/page.tsx`) shows the day:
overdue, due today and My Day (`todayParts` in `rust/crates/octipus-api/src/routes/tasks.rs`),
today's calendar events and the daily note, written in place. To-dos link to
notes (`task_note_links`, `rust/crates/octipus-api/src/routes/tasks/note_lines.rs`): a note attached, or
the note line a to-do was made from, whose tick follows the to-do both ways.
The tool exposes them: every task summary names its `linkedNotes`,
`create_task` takes `noteId`, `todos_from_note` makes to-dos of a note's open
task lines (marked and linked), and `list_tasks` with `view: "today"` answers
"what is on my plate today". See [API.md](API.md#note--to-do-links) and the
[guide](guides/todos-notes-today.md).

**What next.** `GET /api/tasks?view=next` (and `list_tasks` with `view: "next"`)
returns open tasks in next-action order — overdue → due today → high priority →
new from email / research / reading in the last 48h → due this week → backlog —
each with a `bucket` and a one-line `reason`. "Today" is the user's calendar
day: the page passes the browser's zone as `?tz=`, the tool uses the user's
saved timezone preference, and both fall back to UTC — never the server's
zone. The ranking is one pure function (`rust/crates/octipus-api/src/routes/tasks/rank.rs`) shared by
the tool, the API and the To-dos page's My Day suggestions
(`GET /api/tasks/my-day`); the Daily Briefing asks the tool for this view
rather than re-sorting.

**Provenance.** Every task carries `source` (`user | agent | email | channel`,
and `reader` or `research` on tasks made by the removed core reader and
research module) and a `sourceRef` linking back to where it came from. The producers live
in `rust/crates/octipus-api/src/routes/tasks/upsert.rs`:

| Source | How a task gets created |
|---|---|
| `agent` | Also what the Reader example plugin's `create_tasks` writes (host scope `tasks:write`): one task per item, category *Reading*, with a `sourceRef` naming the plugin, the tool and the article URL. Older tasks from the removed core reader keep `source: reader`. |
| `email` | **To-do** on an open message (`POST /api/email/message/:id/task`) — subject as title, sender + snippet in notes, triage priority mapped onto task priority, category *Email*. The email-processor tool also tells the agent to `create_task` for mail that needs the user. |
| `research` | Kept on existing tasks: the removed core research module made one *Review research: …* task per run, pointing at the saved document (`sourceRef.documentId`). The Research example plugin makes no task. |

## While you were away

One list of what happened to the user's work since they last looked: agents
that finished or failed, pipelines that completed or now wait on them,
approvals blocking a run, to-dos other things created for them, and the unread
notifications that arrived in the window (older unread mail is the inbox's
business, so "nothing happened" stays reachable). A pipeline that is still
running is not news yet and is left out. Approvals and failures come first —
they are the only items where nothing moves until the user acts.

- Core: `rust/crates/octipus-api/src/routes/digest.rs` — `collectAwayDigest` folds `agents`,
  `pipelines`, `tasks`, `notifications` and the in-process approval list;
  `renderAwayDigest` is the deterministic markdown of the same facts.
- Route: `GET /api/digest/away?since=<iso>` (default: 24h; clamped to 30d).
- Web: the visit summary on Activity (`web/components/dashboard/away-digest.tsx`).
  **caught up** remembers the moment in the browser and starts the next "away"
  there.
- Daily brief: one card on the desktop home at the first use of the day, or after
  three hours without input on this device (`web/lib/daily-brief.ts`,
  `web/components/dashboard/daily-brief.tsx`). It shows what needs you, today's
  to-dos, the next event and what happened while you were away. It calls no
  model, and it is separate from the Daily Briefing hook.
- Time saved: when there is something to count, `saved` in the digest holds a
  **rough estimate** of 2 minutes per triaged mail, 5 per saved draft and 20 per
  document made (exported document, artifact or meeting note). The numbers are
  guesses, not measurements, and the app labels the total as an estimate.
- Briefing: a `spawn_agent` hook with `actionConfig.awayDigestHours` gets the
  rendered digest prepended to its prompt — the seeded Daily Briefing uses 24 —
  so the agent reads facts instead of spending a turn collecting them.

## Inbox (notifications)

Every notification the platform raises for a user — an agent finished or
failed, a pipeline completed, stopped or errored, an approval is waiting — lands
in the `notifications` table and in the header bell. The **inbox** page is the
full view of the same rows: filter by unread / agents / pipelines / approvals,
mark one or all read, and follow each row to the thing that happened (the
agent view, the pipelines page, the chat that is waiting for the approval).

- Routes: `rust/crates/octipus-api/src/routes/notifications.rs` (`GET /api/notifications`
  with `?unread=1`, `?type=<prefix>`, `limit`, `offset` — filters apply in
  SQL so paging is over the filtered set; `POST /api/notifications/:id/read`,
  `POST /api/notifications/read-all`)
- Web: `web/app/notifications/page.tsx` (sidebar entry **inbox**)
  via `getNotificationService().notify(...)`; the `metadata` they attach
  (`workerId`, `pipelineId`, `requestId`) is what the inbox links on.

## Email triage

Batch, per-email AI classification and actions over Gmail / Microsoft 365.

- Tool: `rust/crates/octipus-tools/src/email_processor.rs` (`EmailProcessorTool`)
- Core: `rust/crates/octipus-api/src/routes/email/` (send/normalize)
- Route: `rust/crates/octipus-api/src/routes/email.rs` (send is gated)
- Web: `web/app/email/page.tsx`
- Small decision model, calibration and the Review panel: [EMAIL-TRIAGE.md](EMAIL-TRIAGE.md)

## Hardware-aware onboarding (hwfit)

Recommends local Ollama models that fit the host's hardware.

- Hardware-fit catalog and scoring are in `rust/crates/octipus-api/src/routes/hwfit/` and `rust/crates/octipus-api/src/routes/models_hwfit.rs`.
- Route: `rust/crates/octipus-api/src/routes/capabilities.rs`
- Web: `web/app/setup/page.tsx`

Combines a curated model catalog with live registry manifest sizing and a hardware
budget score to surface installable models the machine can actually run.

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
