# Steering v2: messages sent while a CLI turn runs (2026-11)

Date: 2026-11-25, updated 2026-12-29
Status, 2026-12-29: S1, S3, S4, S5, S6 and S10 are built. S7 is built for the
web client (which is also the PWA) and, as S7b and S7c, for the TUI. S3 is
done since `codex exec` was removed on 2026-12-29, and S2 grows with each
adapter. When the work started on 2026-12-23 (`main` at
`095edf6`, after the Rust backend landed in PR #634; `v0.8.0` is the last
Node.js release), no item was started. The port carried the Node behaviour over
almost unchanged, including the double-send race (G4/S1). One thing is
different by design: Companion and monitor wake-ups do not steer a running
turn. They wait in the turn queue, and monitor wakes run as their own
unattended turn ([S9](#s9-other-senders)); this stays as it is. File
references below point to the Rust backend (`rust/crates/...`).
Builds on §3 "Explicit send modes" of
[orchestration-gaps-2026-11](orchestration-gaps-2026-11.md),
which shipped `mode: auto | queue | steer | restart` and the `chat.delivery`
outcome. Companion plan: [ecosystem-learnings-2026-11.md](ecosystem-learnings-2026-11.md).

We compared how T3 Code, Orca, OpenBot and OpenMausBot deliver a message into a
running agent turn with how Octipus does it, reading code on both sides.

## Where Octipus stands

What works and stays:

- One server path for every send, four modes, an honest outcome
  (`steered | queued | restarted | refused`) with a reason
  (`rust/crates/octipus-api/src/gateway/protocol.rs:20,314,344`,
  `rust/crates/octipus-agent/src/service/mod.rs:1670-1790`; the client schema
  is `src/shared/gateway-protocol.ts`).
- Steers pass the input guard like a normal turn (`service/mod.rs:1602`).
  None of the four projects do this.
- Only the running root is steered; it decides on `steer_child`. A waiting
  `collect_children` wakes without cancelling children
  (`service/mod.rs:1564-1631`, `steer_running_root`).
- Companion briefings are never steered. Room turns and group-channel turns
  are steered from S11 on.
- Claude: waits for the running tool, sends a streaming `interrupt`, then one
  user message per batch; `--replay-user-messages` gives `steering_submitted`
  and `steering_delivered`; 30 s fallback; unacknowledged input is kept for up
  to two follow-up runs, then a visible note and `guidance_pending`
  (`rust/crates/octipus-tools/src/cli_agent/worker.rs:968-1060,1954-1977`,
  follow-ups `cli_agent/agent_run.rs:1434-1485`, `docs/CLI-AGENTS.md:600-641`).
  The KI #31 fix classifies an interrupted result as a cancellation whatever
  its `stop_reason` (`worker.rs:1527-1541`).

Gaps:

| # | Gap | Where | What the others do |
|---|---|---|---|
| G1 | Codex runs as `codex exec`: no live input. Guidance waits for an Octipus tool call or a follow-up run. | `cli_agent/args.rs:755-790` | All four use app-server `turn/steer` with `expectedTurnId` |
| G2 | Claude steering uses `interrupt`, which aborts the model's current generation. | `cli_agent/worker.rs:996` | T3 sends a user frame with `priority: "next"` (moved off `"now"` after #21895; #25796 shows steers can abort compaction) |
| G3 | A steer waits behind a long foreground tool (subagent, long shell command). | `worker.rs:976-983` | Orca and T3 move foreground subagents and Bash to the background first (5 s cap); OpenMausBot stops the turn after 60 s |
| G4 | Possible duplicate: the message is pushed, the worker may write it to the CLI at once, then a status check that fails re-routes it as a new turn. Not reproduced; present in Rust as in Node. | `service/mod.rs:1609-1613`, fallback `:1724-1726` | OpenMausBot returns `indeterminate` and never re-queues it |
| G5 | Queued messages live in an in-memory map; lost on restart; `/stop` drops the caller's queued message turns. | `rust/crates/octipus-agent/src/service/turns.rs` | All four store queued messages durably |
| G6 | No per-message actions: edit, cancel, reorder, promote to steer. | — | All four (reorder: Orca, OpenBot; API-only at T3) |
| G7 | Web composer always sends `auto`; no choice, no queued cards, no delivery badge. `steering_*` events are not shown; the activity strip says only "Queued · N ahead". | `web/app/chat/page.tsx:1736-1745`, `web/components/chat/activity-state.ts` | Enter = default, Mod+Enter = other, Mod+Shift+Enter = steer the first queued message; "Steer · waiting to be read" badge |
| G8 | Messages with files are never steered. Fixed for the native loop and Claude Code (S4 step 5). | `service/mod.rs:1702-1706` | Claude accepts images in a steer (OpenMausBot); T3 restarts the turn |
| G9 | (Turn still starting: fixed by S5 point 5.) No steer before the vendor turn exists; no steer to buffered CLIs (Vibe) or ACP agents; Antigravity has no live input. A steer sent before the CLI takes input waits in the root queue (the CLI watcher polls every 500 ms), untested. | `octipus-api/src/cli_host.rs:596-626`, `agent_run.rs:497,540`, `args.rs:1023` | T3 and OpenBot park the steer until the turn starts; ACP strategies per agent |

## Principles

1. The client sends an intent; the server resolves it against live state when
   the message arrives (already true; keep it).
2. A steer has three results: `steered` (in the live turn), `refused` (provably
   not delivered, safe to queue), `indeterminate` (maybe delivered, never
   re-queued, shown as "delivery not confirmed").
3. Every message gets a stable id before any delivery attempt; retries are
   keyed on it.
4. People's messages may wake a waiting model. Background senders never
   steer a running turn. Monitor wakes and Companion messages wait for the
   turn to end and run as their own turn (decided, see S9); schedules and
   other agents follow the same rule.
5. Steers keep passing the input guard and stay root-only.
6. Each adapter declares its capabilities; nothing is decided by adapter name.

---

## S1. Three-state steer result (fixes G4)

**Done** for chat messages: `Steering` closes in the step that finds it empty,
and an unread message is taken back (`steering.rs`, `hand_over` in
`service/mod.rs`). `Indeterminate` is `steered` with a `reason`. Found on the way
and fixed: a message sent while the closing summary at the iteration limit was
written counted as delivered and was never read. The CLI worker's own
`Indeterminate` comes with S3.

The race as ported (`rust/crates/octipus-agent/src/service/mod.rs:1609-1613`):

```rust
steering.steer(Message::user(content));
// It finished between the check and the steer: a normal turn instead.
if agent.status() != AgentStatus::Running {
    return SteerAttempt::no(false, "The running turn ended before the message arrived.");
}
```

The message is pushed and never taken back. If the check then fails, `chat_send`
queues it as a new turn (`:1724-1726`). By then the native loop's
`drain_steering` (`runner.rs:878`) or the CLI watcher may already have handed
it on, so it can run twice.

Change:
1. The steering handle returns `Steered | Refused | Indeterminate`. The CLI
   worker returns `Indeterminate` when the message was written to the CLI's
   input and the turn ended before acknowledgement; the native loop returns it
   when `drain_steering` took the message.
2. `steer_running_root` falls back to the queue only on `Refused`, or after it
   took the message back out of the steering queue. On `Indeterminate` it
   stores the user message as steered, marked unconfirmed, and the delivery
   says so.
3. Test: a worker that finishes between `steer()` and the status check; the
   message runs once.

Effort: low. First, because it is a correctness fix.

## S2. Adapter capability contract (supports G1, G8, G9)

Change: each adapter declares:

| Flag | Meaning |
|---|---|
| `midTurn` | `native` / `interruptRestart` / `none` |
| `steerWaitsForTools` | the steer is read after running tools finish |
| `steerAcceptsImages` | images can ride a steer |
| `readReceipts` | the adapter can confirm the model read it |
| `steerDuringCompaction` | a steer does not abort compaction |

``steer_running_root` and `auto` resolve from these flags:
- `native`: steer.
- `interruptRestart`: queue in `auto`; restart only in an explicit `restart`.
- `none`: queue.

Replaces the adapter-name checks (`"Mistral Vibe"` at `worker.rs:2817`,
`agent_run.rs:497,540`) and `accepts_mid_turn_steering`.

Status, 2026-12-23: only the first flag has a use so far. Codex steers natively
(`Shared::native_steering`), Claude interrupts, the others wait for a tool
response; a CLI that prints everything at its end takes nothing mid-turn
(`CliTool::buffers_output`, now in one place). Add a further flag with the item
that reads it.

Effort: low.

## S3. Codex through the app-server (fixes G1), decided 2026-11-25

**Done, 2026-12-29.** Every Codex run, one-shot completions included, goes
through `codex app-server`; `codex exec` and `OCTIPUS_CODEX_TRANSPORT` are gone.

When the plan was written, `codex app-server` ran only for compaction and root
runs used `codex exec --json`. A Codex SDK is not an option: the TypeScript one
spawns `codex exec`, and the backend is Rust.

Steps:
1. Spike against a current Codex version:
   - record `thread/start`, `turn/start`, `turn/steer` (`expectedTurnId`),
     `turn/interrupt`, approvals and event shapes;
   - save the runs as replay fixtures.
2. A Codex app-server adapter for root runs:
   - map events, approvals and sandbox flags to what `codex exec` does today;
   - resume uses the thread id.
3. Steering:
   - `turn/steer` with `expectedTurnId` and the message id;
   - on error or "no active turn", retry once against a newly started turn,
     then `turn/start` (Orca's order).
4. Keep `codex exec` as a fallback behind a setting only until the adapter
   has run the acceptance workflows in `docs/plans/cli-agent-compatibility.md`,
   then remove it. Removed on 2026-12-29 at the owner's decision, after the
   local subscription smoke below; the live acceptance workflows run in the
   owner's local session.
5. Use the app-server for limits too:
   - read rate limits with `account/rateLimits/read` and feed them into the
     quota tracker (`resetsAt`);
   - log in to a ChatGPT account through `account/login/start` for personal rows.
6. Steering must not change model or effort; a queued message that changes
   them waits for a new turn.

Acceptance:
- A steer sent during a long Codex turn reaches the same turn.
- Approvals still reach the user.
- `/stop` interrupts.
- Resume after a restart works.

Effort: medium–high. Largest item; do the spike first.

### Step 1, recorded on 2026-12-23

Codex 0.180.0 against a fake model server (no account, no real model). Octipus
pins no Codex version. The recordings are in
`rust/crates/octipus-tools/tests/fixtures/codex-app-server/`.

| Case | What Codex does |
|---|---|
| `turn/steer` while a command runs | Accepted at once with the same `turnId`. The command is not stopped; the model reads the message with its next request (3.9 s later here) |
| `turn/steer` while the model writes | Accepted; one more model request in the same turn |
| Read receipt | `item/started` with `userMessage` and our `clientUserMessageId` as `clientId`, when the message goes to the model |
| Wrong `expectedTurnId`, or no active turn | Error `-32600`, nothing taken: safe to queue |
| `turn/interrupt` with an unread steer | The turn ends as `interrupted` at once, without a receipt. The message is not in the thread later either: safe to queue |
| Approval | Server request `item/commandExecution/requestApproval`; answer `{"decision": "decline"}` and the turn goes on |
| Resume in a new process | `thread/resume` keeps the thread id. Pass `excludeTurns: true`; loading the full history is deprecated |
| Settings | `thread/start` takes sandbox, approval policy, `developerInstructions` and a `config` table (MCP servers, writable roots, features). No `-c` flags needed; they are deprecated for the app-server |
| Limits | `account/rateLimits/read` needs a signed-in account; not recorded |

So the receipt decides S1's three results for Codex: receipt means steered, an
error or an end without a receipt means refused, and `Indeterminate` is left for
a process that dies in between.

### Steps 2, 3 and 6, built on 2026-12-23

`cli_agent/codex_app.rs` is the client. It turns the server's notifications into
the events of `codex exec --json`, so parser, usage and budgets are unchanged.

- **All managed Codex runs** use it, children too. A run without the Octipus
  bridge is refused, because the bridge's MCP server and the run's scope are
  thread settings.
- **The shell guard needs `bypass_hook_trust` in the thread's config.** The
  app-server accepts `--dangerously-bypass-hook-trust` and ignores it; the guard
  would be off without a word.
- **Late messages:** a refused or unread message starts the next turn in the same
  process. A Codex version that sends no receipts gets it a second time at most.
- **Approvals:** `approvalPolicy: never` as with `exec`. Octipus's tools ask
  through the bridge; Codex's own requests are declined.
- **Model and effort** are fixed when the thread opens; a steer carries text only.
- **`/stop`** ends the process as before; `turn/interrupt` is not used.

### Remaining S3 work, 2026-12-28

- **Stop:** the runner sends `turn/interrupt` for the active turn and waits
  up to two seconds for its final event before process cleanup. Unread
  steering is kept for the caller.
- **Approvals:** eligible native command and file requests reach the attended
  install administrator through Octipus approvals. Isolated and read-only
  turns use the scoped bridge.
- **Limits and sign-in:** the app-server supplies current windows and reset
  times. My models starts personal ChatGPT device sign-in in the owner's
  isolated Codex home. That login has a separate quota key from API-key rows.
- **Local subscription smoke:** Codex 0.179.0 returned a quota window, read
  steering in the existing turn on `gpt-6.2-sol`, reported an interrupted
  turn after cancellation, and recalled prior context after a new process
  resumed the same thread. Protocol and subprocess regressions exercise
  approvals and unread steering.
- **Compatibility fallback:** removed on 2026-12-29 (step 4). One-shot
  completions (`cli_agent/complete.rs`) also run over the app-server: an
  ephemeral thread with the host's MCP servers off and one turn. Of Node's
  recordings of `codex exec` runs, two worker runs now run over a scripted
  app-server and are compared without their command line; the four build
  cases replay their recorded events with the transport bypassed, and the
  launch Node's command line described is compared with the app-server
  thread. The two recordings of guidance read from the run
  context (`codex-guidance-ack`, `codex-guidance-unacked`) were removed: over
  the app-server that guidance goes into the running turn.
- **Done 2026-12-29:** the Codex-only acknowledgement by id
  (`acknowledgeGuidanceIds`, `guidanceItems`, `pending_codex`,
  `steering_presented`/`steering_acknowledged`) was removed. Guidance Codex
  reads from its context is handed over as for every other CLI. The schema
  change moves the Codex fingerprint back to the plain `get_cli_run_context`;
  a root session stored with the old parameter still resumes (the fallback in
  `worker.rs`, tested by
  `a_codex_session_from_before_the_ack_removal_resumes`), so none starts
  fresh.

## S4. Claude delivery without an interrupt (fixes G2, eases G3)

**Built on 2026-12-24** (steps 1 to 3), measured on Claude Code 2.1.358 with a
local stand-in for the model:

| Sent while a command runs | Read by the model |
|---|---|
| plain frame or `priority: "next"` (before, Octipus itself held the message that long) | when the command ends |
| `priority: "now"` without an origin | when the command ends; an Octipus call is cut off |
| `priority: "now"`, `origin: human` | after about 1 s; the command or Octipus call continues in the background |
| plain frame + `background_tasks` request | after about 1 s; an Octipus call is not moved |

- A person's message uses the third row, after 3 s in which a short tool may end.
  A parent agent's message uses the fourth: it must not pass as a person's.
- `"now"` withdraws an open permission request, so the message waits for its answer.
- `"now"` still ends a text the model is writing, as the interrupt did. `"next"`
  would not, but then a long command holds the message.
- The input stays open while moved work runs, so that a second message is not held
  until it ends.
- Versions before 2.1.286 keep the interrupt.
- G3 for a waiting parent: the wake-up of `collect_children` was not connected in
  the Rust port, and `steer_child` did not reach a CLI child during its run. Both
  are now.
- **Step 4 built (2026-12-28).** The web client offers "Stop & send" under
  this tab's steer once it has waited 60 s unread
  (`STOP_AND_SEND_AFTER_MS`). It never stops by itself. The button sends
  `chat.steer.restart` `{ sessionId, turnId }`.
  - The service registers the send-stop for the running root, then marks
    the steer in its queue (`Steering::send_first`). From then on no reader
    takes the marked steer (`drain`, `drain_tickets` and `pending` leave it).
    The service then stops that root and its children. It never stops "the
    running turn": a turn that ended in the meantime, or the next one, is
    left alone.
  - At the turn's end, unread steers go back to the queue as in S8, although
    the turn was stopped (`send_stops`). The marked one goes to the front of
    the owner's queue (`returned` with `first: true`), so it runs next. A
    steer still being labelled when the stop came is kept, as at a normal
    end. The kept queue is not dropped as by `/stop`.
  - A steer a CLI already has is never taken back: written to its input
    (Claude Code's live input, Codex's app-server) or shown in its context.
    Before either, the worker asks the root queue (`WorkerHost::hand_steers`
    → `Steering::hand`), under one lock with the mark. Either the steer is
    handed first, and a click is answered `missing`, "The agent has this
    message already", and nothing stops. Or it is marked first: it goes
    back to the root queue, where no reader takes it, and the worker drops
    it, so nothing waits there that the CLI may not have. The web client does not offer the button for a
    steer in a `submitted` batch.
  - The root queue remembers each steer a CLI's watcher took
    (`drain_tickets`) until the CLI has it or gives it back. At the end such
    a steer is unread wherever it was: still with the worker, or with a
    watcher reading its images. A stop drops the CLI run before it can
    give steers back, so this is what brings them back to the queue.
  - So in practice Stop & send is for the built-in loop and for CLIs that
    hold steers until a tool ends. Claude Code with live input takes a steer
    within the running turn (steps 2 and 3).
  - A second click, for another steer while the turn is stopping, is
    refused and does not move the mark: that steer goes back to the queue
    after the first. A refused click does not undo the first one.
  - If the turn ends and the steer does not come back (the store failed, or
    a `/stop` came too), the web client says so and stops offering the
    button. `first` is sent only when the steer was moved to the front.
  - The button does not look at whether a tool is running: a steer unread
    for a minute means the agent is in a tool or a long reply, and in both
    cases it does not read new input. The plan's "while a tool runs" is met
    by the wait. A steer loaded from history has no wait time and offers
    no button.
- **Step 5 built (2026-12-28).** A `chat.send` (or a queued row promoted to
  a steer) with `fileRefs` steers a root that takes files mid-turn. The API's
  root setup gives the agent's steering queue a reader (`SteerFiles`,
  `agent_host::SteerFilesReader`) for the native loop and Claude Code only,
  and not for e-mail, group, remote-space or unattended Companion turns. The
  reader is `chat_media::attach`, as for the turn's own files: the steer's
  text gets the same file blocks, and its images ride as media. The native
  loop shows them through `hydrate`. The Claude watcher reads the images
  (`chat_media::cli_steer_images`) and the worker writes them as `image`
  blocks in the same `priority: "now"` frame as the text. The stored message
  keeps the text as sent, with `metadata.attachments`. The label keeps the
  file refs (`SentFiles`), so a steer the turn never read queues again with
  them and its own text (S8). Without a reader the message queues, saying
  why. Uploads not yet stored as files (`attachments`), `POST /api/chat` and
  the TUI (whose upload starts its own turn) still queue. Codex and ACP
  steers stay text only.
  - Review findings (fixed): the reader skipped attachment protection. It
    now refuses unclassified files when protection is on, and files at a
    level that would move a turn to a local model (`Policy::local_from`
    of the running row), so the message runs as its own turn, which
    checks and moves; files it reads raise the session's level, as a
    turn's own do. A Claude watcher aborted while it read a steer's
    images dropped the steers it had taken; what it has not handed on
    now goes back to the queue (`cli_host::Unsent`).
  - Kept: a steer with files is read before it is queued, so a text steer
    sent right after it can reach the model first; the live
    `chat.message` echo of a steer carries no attachments (the stored row
    does); the web queue card offers Steer for every row with files and
    shows the server's refusal.

Steps:
1. Measure today's path on the pinned CLI, using recorded fixtures plus one
   live check:
   - time from send to read;
   - aborted generations;
   - aborted compactions.
2. Try a user frame with `priority: "next"` instead of `interrupt` + frame.
   Keep the 30 s fallback and the replay acknowledgement. If `"next"` is not
   honoured by the pinned version, keep `interrupt`.
3. Before steering a person's message, move foreground subagents and shell
   commands to the background if the CLI exposes it (Orca
   `claude-structured-message-options.ts:176-206`, 5 s cap).
4. If a person's steer is still unread after 60 s while a tool runs, show
   "Stop & send" in the UI. Do not stop automatically: OpenMausBot's automatic
   stop can run a message twice (#7459). **Built 2026-12-28.**
5. Allow images in a Claude steer (`steerAcceptsImages`).

Effort: medium.

## S5. Durable queue (fixes G5)

Change:
1. Table `session_followups`:
   - `id`, `session_id`, `owner_id`, `content`, file refs, `mode`, `position`;
   - `status`: `pending | dispatching | dispatched | cancelled | interrupted`;
   - `created_at`, `source`: web, tui, channel, companion, monitor, hook.
2. `withSessionTurn` waiters for user messages reference a row; the row is
   written before the waiter is created.
3. On boot:
   - `pending` rows are restored in order;
   - `dispatching` rows become `interrupted` and are shown, never replayed.
4. `/stop` cancels the user's `pending` rows and the reply lists them.
5. A steer that arrives before the vendor turn has an id is parked on its row
   and promoted when the turn starts (G9).

Effort: medium.

**Built on 2026-12-25** (points 1 to 4). **Point 5 built on 2026-12-28.**

- **Where the gap was.** Once a root agent runs, a steer already waits in its
  `Steering` queue until the vendor can take it: the CLI watcher hands it to
  the worker at once, Codex's app-server holds it until the turn has an id
  (`codex_app.rs`), ACP until the session is open (`acp.rs`), and a Claude
  without `init` yet takes it through an interrupt. The gap was earlier: the
  session's turn was reserved, but its root agent was not `Running` yet. A
  `steer` there was refused with "No turn is running", and an `auto` message
  was queued as its own turn.
- **Now.** `SessionTurns` records which reservation runs and whether its
  root agent has ended (`joinable_turn`; a private companion briefing never
  counts). An `auto` message whose sender owns that turn, sent before its
  root runs, is kept on its row as before and answered `queued` with
  `parked: true`. Next to its place, `chat_send` waits (50 ms steps, at most
  2 min) until the owner's root of that same turn runs. It then claims the
  row and steers it as `chat.queue.promote` does (`promote_when_started`),
  checking again after the claim that the turn is the same and no `/stop`
  came. The echo carries `promoted: true`, so the sender's tab moves the card
  into the turn as a waiting steer.
- **Order.** Parked messages join in the order they were sent (a token
  taken when the send is answered). An `auto` message sent while some are
  still parked parks behind them instead of steering ahead. A
  `chat.queue.reorder` does not change that order.
- **Edits.** A row under edit is not taken (`claim_unheld`): it and the rows
  parked after it wait until the edit is saved or given up.
- **It runs as its own turn instead** if the turn's root ends first, another
  turn runs, or it takes longer. If the root refuses it once it runs (a CLI
  that takes no guidance, the input guard), the sender gets a second
  `queued` with `unparked: true` and the reason, and Stop & send is offered.
- **Stop and delete.** A deleted row is not taken. A `/stop` since it was
  parked cancels it, also when the stop came while it was being taken: a
  claimed row is cancelled in one write (`cancel_claimed`); a claimed row
  put back is put back under the lock a `/stop`'s cancel takes, so that
  cancel finds it. A stop that came before the row's position was noted
  (above its fence) is caught by the wait, which cancels the row itself. A
  stopped turn takes no parked message (`joinable_turn`). A crash leaves the row pending (it runs, as in point 3) or, while it
  was being taken, `interrupted` (listed, never replayed).
- **`steer` mode** (the TUI's default) is parked the same way, on its row,
  where rows are kept (otherwise it is refused, "still starting"). If it
  does not join, it runs as its own turn, as a refused TUI steer did before.
  The TUI keeps a `parked` steer as waiting and never sends again one the
  server kept. A `promoted` echo is its "steered" answer.
- **Web activity.** A `parked` or `unparked` delivery does not change the
  session's activity strip: the message is not a turn of its own to wait for.
- **Not covered.**
  - Channel `/steer`, REST `steer_from` and `chat.queue.promote` in that
    window are refused, now saying the turn is still starting.
  - A `/stop` that lands between the last check and the hand-over gives the
    steer to the stopping turn, as a direct steer at that moment would be.

- Migration `0220_session_followups` adds the table. It also has `turn_id`,
  `spoken`, `output_mode`, `has_files` and `file_refs`, so a restored message
  answers its client as the original send would and its turn gets the same
  files. A `replaces` send (edit and resend) runs as a `restart` and is not
  kept. `held_until` holds S6 edits. The store
  is `rust/crates/octipus-agent/src/service/followups.rs`: `PgFollowups` in
  production, `MemFollowups` for tests.
- A `chat.send` that waits for the session's turn is written before its place
  is reserved. Session commands (`/stop`, `/status`, ...) and `restart` sends
  are not written. Every other send is, including one that starts at once, so
  a crash during its turn leaves it `interrupted`. The `chat.delivery` for a
  written send carries `followupId`.
- A place does not own a row. When the owner's turn comes up, the place
  claims the owner's first `pending` row by position (`pending` →
  `dispatching`), runs it and marks it `dispatched`. Reorder therefore only
  changes positions, and an edit saved while the message waits is what runs.
  A place whose row was cancelled or promoted finds no row and runs nothing.
- `/stop`, `session.stop` and the root `agent.stop` call
  `AgentService::stop_queued`. These frames are handled without waiting, so
  the call does not wait for the database. It records a fence at the owner's
  last written position and drops the waiting places. In the background it
  then cancels the rows up to the fence and answers each one with
  `chat.error` (`cancelled: true`, its `turnId` and `followupId`) and a
  `chat.queue.updated`. A claim skips rows behind the fence, so a message
  sent during the stop runs and a stopped one does not. The stop reply keeps
  its count (`droppedQueued`); the rows themselves arrive as those events,
  not in the reply.
- At boot, and only when no other process can hold sessions (embedded
  storage or `OCTIPUS_SINGLE_PROCESS=1`), `boot_workers::boot` calls
  `restore_followups`:
  - `dispatching` rows become `interrupted`; they are listed and never rerun;
  - `dispatched` and `cancelled` rows older than a day are deleted;
  - `pending` rows get their places back in order and run.
- Known limit: with several processes, rows are not replayed at boot. A row
  left behind by a crashed process runs at its owner's next message in that
  session, since that message's place claims the oldest pending row.

## S6. Queue operations (fixes G6)

Change: gateway messages `chat.queue.list`, `chat.queue.edit`,
`chat.queue.cancel`, `chat.queue.reorder`, `chat.queue.promote` (steer the
item now).

Edit places a hold that blocks dispatch. Saving replaces the text. Cancelling
the edit restores the original. A message that already went out is never sent
twice: edit returns `dispatched` and the draft gets the text back. Slash
commands are never promoted to a steer. Each answer is `done | dispatched |
missing`.

Effort: medium.

**Built on 2026-12-25**, on the S5 table. The frames are validated in
`rust/crates/octipus-api/src/gateway/protocol.rs` and typed in
`src/shared/gateway-protocol.ts`. `contract/ws-messages.schema.json` has them
too.

- Each frame takes `sessionId` and an optional `requestId`. It acts only on
  the caller's own rows of a session they may use; any other row is
  `missing`. The answer is `chat.queue.result` with `op`, `result`, the `id`
  it named and the echoed `requestId`.
- `chat.queue.list` answers with `items`: the caller's `pending`,
  `dispatching` and `interrupted` rows, in order.
- `chat.queue.edit` takes `action: hold | save | release`.
  - `hold` sets `held_until` to now plus two minutes. A claim that finds a
    held head waits, holding the turn, until the hold ends or lapses.
  - `save` replaces the text and ends the hold.
  - `release` ends the hold and keeps the text, so the original stands.
  - On a row that already went out, each answers `dispatched`. The composer
    then gives the draft its text back (S7).
- `chat.queue.cancel` cancels a `pending` or `interrupted` row and publishes
  `chat.error` for its `turnId`.
- `chat.queue.reorder` takes `ids`. Those pending rows go first and the
  others follow in their order, on the positions they already had.
- `chat.queue.promote` claims the row and steers it into the running root
  turn. It answers `refused` with a `reason`, and the row stays queued, when
  no turn takes the steer, for a slash command, and for a message with files.
- Each change publishes `chat.queue.updated` with the caller's list.

## S7. Composer UX (fixes G7)

Web, TUI and PWA, same conventions as the other four.

Keys:
- Enter sends using the default.
- Mod+Enter does the other one while a turn runs.
- Mod+Shift+Enter steers the first queued message.
- Holding the modifier for 150 ms changes the Send button to show what will
  happen.
- Long-press on touch devices.

Queued cards above the composer:
- Edit, Delete, Steer now, and drag to reorder.
- "Stop & send" for adapters with `midTurn: none`.

Badges:
- "Sent mid-turn".
- "Steer · waiting to be read", until `steering_delivered`.
- "Delivery not confirmed" for `indeterminate`.

Settings:
- Default follow-up behaviour (steer or queue), per device and per session.
- The copy never says "interrupt" for a steer (OpenMausBot #6204).

Stop: the text of any unread steer is quoted so it is not lost (T3).

Tests: Playwright for keys, cards, badges and Stop & send.

Effort: medium.

**Built for the web client on 2026-12-26** (the PWA is the same client):

- `web/lib/follow-up.ts` maps the keys, keeps the default and matches the
  read receipts. Enter while a turn runs sends with the default: a steer is
  `mode: auto`, so a turn that takes no steer queues it and says why; a queue
  is `mode: queue`. Mod is Ctrl, or ⌘ on a Mac. Shift+Enter stays a new line.
  The Send button names what it will do while a turn runs ("Steer" or
  "Queue"), and a long press on touch offers both.
- The default lives in `localStorage`: `octipus.followUp.default` for the
  device and `octipus.followUp.session.<id>` for one conversation. "Enter:
  Steer" next to Send opens the setting.
- `web/components/chat/queued-messages.tsx` shows the person's kept messages
  (`chat.queue.list` on open and reconnect, then `chat.queue.updated`). A
  card stands in for its message in the transcript until it starts; it then
  joins the transcript after the turn it waited for. Edit holds the row and
  saves or releases it. If a save comes too late, the edited text goes back
  to the composer. Delete cancels it without an error line. The grip reorders
  by drag or arrow keys. Steer now promotes it.
- Stop & send is `chat.queue.promote` with `restart: true`. The row moves to
  the front and the running turn stops, so it runs next. The card offers it
  instead of Steer now when the server queued a steer with a reason, when a
  promote was refused, and for files and commands. This stands in for a
  `midTurn` capability on the client: the server's answer says the turn took
  no steer.
- Badges come from `chat.steering`, a new event that carries a root's
  `steering_submitted` / `steering_delivered` thoughts (children's are not
  published). The built-in loop now emits `steering_delivered` with a
  `count` when it reads steers before a model call. A CLI names its batch
  (`id`, `count`) and later says it read it. "Steer · waiting to be read"
  becomes "Sent mid-turn" on the read receipt or when the turn ends; a steer
  delivered with a reason shows "Delivery not confirmed".
- Stop (a button next to Send while a turn runs) sends `session.stop`. On
  `session.stopped`, unread steers and the queued messages the stop dropped
  go back to the composer, and a quoted note says so.
- Tests: `tests/web/chat-follow-up.spec.ts` (keys and the Ctrl preview,
  badges, cards, Stop & send, Stop, the setting);
  `octipus-agent` `root_turn` and `agent_service` cover `chat.steering` and
  the restart promote.

**S7b, TUI. Built 2026-12-26.**

- Enter sends with the default, `steer` unless `followUp` in
  `~/.octipus/tui.json` says `queue`. `Alt+Enter` (also `Ctrl+Enter` where
  the terminal reports it) does the other one. `/followup steer|queue`
  changes and saves the default, and alone opens a picker.
- A steer is sent with `mode: steer`. A line above the composer says
  `↳ Steer · waiting to be read` until a `chat.steering` read receipt matches
  it, then `Sent mid-turn: the agent read it`. Receipts are matched by the
  shared `src/shared/steer-receipts.ts`, which the web client now imports.
- A `refused` delivery queues the message with the server's reason (in the server's queue since S7c). A
  `steered` delivery that carries a reason says `Delivery not confirmed`. A
  message with images never steers.
- `Alt+G` steers the first queued message without images.
- `Esc` puts the unread steers back in the draft, ahead of the queued
  messages, and quotes them in the transcript.
- Tests: `src/tui-pi/app-steer.test.ts`, `src/shared/steer-receipts.test.ts`,
  and the real-terminal steer case in `tests/tui/turn.e2e.test.ts`. The
  suites that test the hold set `followUp: queue`.

**S7c, the kept queue in the TUI. Built 2026-12-27.**

- While a turn runs, a queued message goes out at once with `mode: queue`.
  The server keeps it, and the rows above the composer are the server's
  list (`chat.queue.updated`, and `chat.queue.list` on connecting for a
  session that exists). The TUI adds its own sends until the server lists
  them. So a queued message outlives the terminal and shows in the browser,
  and rows queued in the browser show in the TUI.
- A queued message's turn starts here as soon as the server claims its row
  (`dispatching`), before its `chat.sent` (which comes after the server's
  checks and can wait for a free agent slot). So nothing typed in between
  overtakes it. When the server starts a queued message, it publishes
  `chat.sent` with the row's `turnId`, and the TUI adds the message to the
  transcript below the reply it waited for. A reply that arrives without the
  `chat.sent` before it works the same way. If the next turn starts before
  the answer of the turn it waited for, it is taken once that answer is in.
- `Alt+E` or a click takes a row back: `chat.queue.edit` hold first, then
  `chat.queue.cancel` once the hold is done. Only then does the text come back
  to the composer. A hold that comes too late leaves the message running
  without a copy in the composer. A row the server has not named yet is held
  as soon as it is named. `Alt+G` steers the first row with
  `chat.queue.promote`. A refused promote leaves the row and shows the reason.
  A steer the server refuses is sent again to wait in the queue.
- `Esc` stops the turn and also cancels each kept row, because the server's
  stop drops them only while the root still runs (`agent_stop`). The text
  goes back in the draft. A row that had already been claimed still runs: its
  turn is tracked here and a line says its text is in the composer too. The
  `chat.error` of a row this client dropped shows nothing; a row another
  tab's `/stop` dropped says so. Interrupted rows stay shown, as the stop
  leaves them on the server.
- Without a followup store on the server, a delivery has no `followupId`. The
  message still runs after the turn, but cannot be taken back or steered,
  and the TUI says so.
- A queued send with no answer when the connection drops is checked against
  the list after the reconnect. If it is not there, it is back in the
  composer with a note. An `error` frame answering a send to the queue takes
  it out of the queue and back to the composer.
- A row the server lists that is this client's own new turn (kept for a
  moment even when it starts at once) is not shown. An interrupted row shows
  as not run and does not hold back new messages.
- What still waits in the terminal: a message with images (its upload starts
  the turn) and one typed while disconnected.
- Tests: `src/tui-pi/app-turn.test.ts` (one case per race above),
  `app-wire.test.ts`, `app-steer.test.ts`. The real-terminal fixture gateway
  (`tests/tui/harness.ts`) keeps a queue like the server's. It keeps every
  message, lists `pending`, then `dispatching`, then sends `chat.sent` a
  moment later, holds rows, and drops rows on a stop only while a turn runs.
  The invariant suite checks the turns it started (`TUI_FUZZ_SEEDS=60`
  passed). `agent_service` now asserts `chat.sent` under each kept turn's
  id.
- Two independent reviews found the races above and these. Each has a test now:
  - An edit asked before the row is named comes back if the send is lost or
    refused.
  - A hold whose answer was lost with the connection is sent again on the
    reconnect.
  - Esc while an edit waits for its hold cancels the row and brings its text
    back.
  - An interrupted row is taken back with a plain cancel, because a hold
    refuses it.
  - A turn deferred behind a turn lost with the connection starts from the
    list after the reconnect, and is forgotten if it is gone from the list.
  - Without a followup store, the list's `missing` answer settles sends whose
    fate is unknown.
- The fixture claims the next row before the previous answer goes out, as
  `run_followup` does. `session.stop` always drops the rows.
- A third review added these:
  - Esc during an edit that waits for its row's name puts the text back
    and cancels the row once it is named.
  - A list the server could not read no longer counts as "no queue": that
    is decided only by earlier deliveries, which do or do not carry a row
    id. Unsure sends stay queued and are tracked when they run.
  - The root agent of a deferred turn is kept for that turn, not taken as
    the running turn's.
  - `/resume` counts rows being taken back.
- A fourth review added these:
  - A send left unsure by a dropped connection holds local messages until
    the list answers. Only a list the server could not read makes it
    unconfirmed: it is still shown but holds nothing back, and taking it
    back returns its text at once.
  - Before any delivery is seen, the server's no-store reason settles
    unsure sends. A test pins that text to the Rust source.
  - Esc while a queued turn is deferred stops that turn too.
  - A deferred turn's root is cleared with it.
- A fifth review added these:
  - An unconfirmed row taken back is cancelled if the server lists it
    later.
  - A list answered by an `error` frame counts as a list that could not be
    read.
  - A row that had started is being stopped, and its note says so.
- Known limit: Esc during a deferral stops a root that starts in that
  moment, taken as the deferred turn's. `agent.start` carries no turn id,
  so another tab's turn starting in that moment would be stopped too.
- Known limit: `/resume` releases a hold in flight in the old session. The
  gateway handles each `chat.queue.*` frame in its own task, so the release
  can be handled before the hold. The old session's queue then waits out
  `HOLD_FOR` (2 minutes) before the row runs. A fix needs ordered
  `chat.queue.*` handling per session on the server: open, no owner yet.

## S8. Unread steers at turn end

Change: keep today's follow-up runs. When none is possible, the unread steer
goes back into the queue at its original position instead of only producing a
note. Count a steer as read only once the agent acts after it (OpenBot's ACP
rule) where the adapter has no replay acknowledgement. Transcript order inside
a turn with steers follows time (OpenBot #7717).

Effort: low–medium.

Status (2026-12-27): built.

- **Which steers.** A steer is a person's message stored by
  `steer_running_root`. Its steering ticket gets a label: the stored row, the
  owner, the client's turn id, the source, `spoken`, `outputMode` and when it
  was sent. A steer whose delivery was reported unconfirmed gets no label:
  its sender was told to send it again, so it never runs twice.
  - When the root's run ends, `Steering::take_unread` returns the labelled
    steers still queued, in send order. A steer a CLI gives back rejoins
    that queue under its ticket, so the root's loop reads it in order when
    it runs again.
  - Plan feedback and a parent's guidance have no label and are not
    returned.
- **Built-in loop.** It reads all steering before it closes a turn, so a
  steer is unread only when the turn ends on an error: the model, a tool, a
  merge or the budget.
- **CLI agents.** The watcher hands each steer over with its ticket as the
  message `id`. When no follow-up run is possible, and on every other end
  (an error, a turn limit, a budget), steers the CLI was never shown go back
  (`RunHost::give_back_steer`).
  - Only a turn whose caller puts steers back takes them
    (`Steering::puts_back`). In any other turn the CLI keeps them, noted as
    unhandled.
  - "Shown" means a tool response carried it or it was written as live input.
  - What it was shown but did not acknowledge (Codex, live input) keeps the
    note. Running it again could make the agent act on it twice. This is
    stricter than OpenBot's rule above.
  - Follow-up runs stay as they were.
- **Back into the queue.** It happens while the turn still holds its place.
  - The row goes in with `FollowupStore::add_at`, ahead of the session's
    pending rows kept after it was sent. Those rows move down one place.
    "Sent" is the stored row's database time, or the original queue time
    of a promoted row.
  - Only then is the stored row hidden, as replacement hides rows:
    `visibility: 'internal'` plus `requeuedAt`, and the message count drops
    by one. If hiding fails, the queued copy is cancelled and the row stays
    in the conversation, so nothing is lost or run twice.
  - Put-back and a `/stop`'s cancel hold one lock, and the cancel reads the
    fence after the shift. A `/stop` after the turn ended but before the
    put-back drops the put-back rows.
  - Clients get `chat.steering` with `stage: 'returned'`, `messageId`,
    `turnId` and `followupId`, then `chat.queue.updated`.
  - The caller runs it as its own message after the turn: `run_followup`
    for kept messages, or the restart path of `chat.send`.
- **When nothing goes back.**
  - A stopped turn: the stop drops the queue too.
  - A server without a followup store.
  - A turn started outside the chat (channels, schedules, routes): no
    caller would run the row. Those keep today's note.
- **Clients.**
  - A steer's `chat.message` echo now carries `messageId` and `turnId`.
  - The web tab that sent it turns the message into a kept one, shown as a
    card. Other tabs drop their copy.
  - The TUI removes the line and the "waiting to be read" note, and shows
    the line again when the message starts.
  - `SteerReceipts.forget` keeps a later read receipt off a returned steer.
- **Transcript order.** It already follows time: the steer's row is stored
  when it is steered.
- **A turn that ends while the steer's row is stored.** The run never read
  it. `take_unread` keeps such unlabelled steers unless the turn was
  stopped, and the late label gets the text back. The row is hidden, and the
  send goes on as not steered: `auto` queues it, `steer` refuses it so the
  client queues it. If the row cannot be hidden, the steer is reported
  unconfirmed.
- **Promotions.** A place that finds no row waits while a promotion of the
  owner's row is in flight, since that row can come back unsteered. The
  promoted steer's echo is published before the row is marked sent.
- **Queued sends** hold the put-back lock until their position is noted, so
  a shift cannot hide a new row from a `/stop`'s fence.
- Found by the independent review (round 1), all fixed:
  - A CLI gave steers back in turns nobody puts back.
  - The row was hidden before the queue write.
  - A label arriving after the end lost the steer.
  - CLI error and budget ends gave nothing back.
  - The `/stop` fence raced the shift.
  - The app clock was used for placement.
  - `spoken` and `outputMode` were dropped.
  - An unconfirmed steer could run twice.
- Found by the independent review (round 2), all fixed:
  - A late label put a steer back after a `/stop`.
  - A promoted row could be left without a runner. This race existed before
    S8.
  - A late steer was lost when its row could not be hidden.
  - A CLI could report a steer as unhandled and give it back too.
  - Given-back steers skipped the root's next pass.
  - A queued send's position could slip past a `/stop` fence.
  - The promoted echo could arrive after `returned`.
- **Known limits.**
  - A CLI whose watcher took a steer before its row was labelled, and that
    ends before the label arrives, keeps it noted as unhandled rather than
    putting it back. Nothing is lost.
  - Placement compares times at millisecond precision, so rows from the
    same millisecond may swap.
  - A turn cancelled by a `restart` send drops its unread steers like a
    stop; their rows stay in the conversation.

## S9. Other senders

- Channels keep `queue` as the default. Add `/steer <text>` in Telegram, Slack,
  Teams and WhatsApp for an explicit steer; the reply says what happened.
- **Monitors and Companion do not steer: decided, keep as is.**
  - **Monitors.** A monitor wake waits behind an active user turn in the
    session turn queue (`octipus-api/src/monitor_delivery.rs:1`,
    `docs/MONITORS.md`). It then runs as its own root turn on the
    conversation's model, vendor CLIs included (d7ce985).
  - **Monitor tools and attendance.** The wake gets the root's tools
    (527b22c) and runs unattended: approval-needing actions are refused, and
    its children and pipelines run unattended too (70032c8).
  - **Companion** holds its message until the turn ends and sends it as a
    message (`octipus-agent/src/companion_dispatch.rs:19,124`).
  - **Why.** This avoids the KI #31 failure, where a monitor wake-up
    delivered as steering broke a running turn. Steering v2 does not change
    it.
- Channels call `handle_message` directly
  (`octipus-api/src/routes/channels/inbound.rs:343`, `group.rs:935`), so they
  always queue.
- `octipus_chat` (`rust/crates/octipus-mcp/src/tools.rs:284-355`, no `mode` today)
  gets `mode` and returns the delivery outcome
  (T3 `t3_thread_send`).

Effort: low.

**Status (2026-12-27): built.**

- **Service.** `AgentService::steer_from(session, user, text, source)` steers
  for senders outside the chat socket. It stores the message like a composer
  steer and publishes the `chat.message` echo (`injected`, `messageId`,
  source `steer:<source>`), so open web and TUI chats show it.
  `has_running_root` says whether a message would wait.
- **Channels.** `/steer <text>` (also `/steer@bot`) in the shared direct-chat
  route (`channels/inbound.rs`: Telegram, Slack, Teams, WhatsApp,
  Mattermost). Slack
  delivers it as a slash command, which a DM routes as the message. Email
  has no commands, so no `/steer`.
  - Steered: the bot answers `Steered: …`, or says the turn ended as it took
    the message.
  - Not steered while a turn runs: the bot says why at once, and the message
    runs as its own after the turn.
  - No turn running: it simply runs. `/steer` alone explains the command,
    and a command after it runs as the command.
  - A message with attachments is never steered.
  - "Running" includes a turn still starting its root agent
    (`TurnQueue::is_running`): the message waits for it, and the person is
    told.
  - Steers from these senders are never put back into the queue (S8): its
    answers reach only the chat socket. `SteerLabel::requeue` is false, so
    neither the service nor a CLI's give-back takes them; an unread one
    stays in the conversation. The echo carries `from`, so the TUI shows
    the text.
- **REST and MCP.** `POST /api/chat` takes `mode` (`queue`, `steer`,
  `auto`); with it the answer has `delivery` (`steered`, `refused`,
  `queued`, `ran`) and `reason` / `steerReason`. Without `mode` the answer
  is as before. `octipus_chat` passes `mode` and shows `Delivery`.
  `fileRefs` are never steered, and only the conversation's owner steers it.
- **Found by the independent review, all fixed:** a put-back channel steer
  lost its answer; files reported the wrong running state; a starting turn
  read as none; Slack swallowed `/steer`; the TUI did not show the text;
  commands after `/steer` got a wrong note; email steered mails; `mode:
  null` was refused.
- **Not covered here.** Group channels and rooms keep `queue`: their replies
  are posted and recorded per thread, so steering there needs its own answer
  path. S11 owns it.

## S10. ACP agents (generic ACP adapter, decided 2026-11-25)

The adapter itself is planned in
[ecosystem-learnings F3](ecosystem-learnings-2026-11.md#f3-generic-acp-adapter).
Antigravity moves to it (F4), which ends the "buffered, no mid-turn input"
state of G9 for agy ≥1.5.0.

ACP has no standard steer. Strategies per agent, declared through S2:

1. An extension method (`_session/steering`); an error code means `refused`.
2. A second `session/prompt` on the same session, serialised; wait for the
   turn's first update. Antigravity ≥1.5.0, Devin
   (`cognition.ai/midTurnPrompts`).
3. `session/cancel` once per prompt, then resend with the steer
   (`interruptRestart`).

Images are refused until an agent declares support.

Unknown agents start as `midTurn: none` (queue) until their `initialize`
response or a flavor entry says otherwise.

Effort: medium, inside the ACP work.

**Status, 2026-12-26: built.** Checked against the code (`MidTurn` and the
flavors in `octipus-tools/src/cli_agent/acp.rs`):

- Strategy 1: Copilot (`MidTurn::Steering`, since 1.0.129) sends
  `_session/steering`. When the answer is not `injected`, the message goes
  again as a prompt once no turn runs, so nothing is lost.
- Strategy 2: Antigravity (`MidTurn::Prompt`, since 1.5). Measured with `agy` 1.6.3, the
  first prompt is answered at once and the second one joins the running turn
  and answers for it. While a permission question is open the prompt is
  refused, and Octipus sends it again.
- Unknown agents get `MidTurn::None`: the message waits for the next turn.
- Both steering agents report when the agent read the message
  (`steering_delivered`), which the gateway publishes as `chat.steering`, so
  the web and TUI badges work for them.
- A message with files is never steered into an ACP agent: they take no
  files mid-turn (no `SteerFiles` reader, S4 step 5).
- Strategy 3 (`session/cancel`, then send again) waits for an agent that
  needs it.

What is still open belongs to F3 and F4, not here:

- The minimum version (`Flavor::since`) is checked at start (2026-12-28):
  an agent whose `initialize` answer names an older `agentInfo.version`
  ends the run with "<name> <version> is too old" before a session opens.
  One that names no version, or one that does not read as a version
  (`dev`, `""`), is tried, and the old hint stays on its error. The
  Antigravity default uses the separate verified private-MCP threshold below.
- Cursor and OpenCode are not added yet.
- Antigravity defaults to the private MCP configuration in ACP for stable
  `agy` 1.6.4 and newer. A local `agy` 1.6.4 run using its existing Google
  login loaded the managed agent with an empty `session/new.mcpServers` list.
  A 185-second MCP tool started at 3.7 seconds and completed at 188.7 seconds
  with `timeoutSeconds: 7200`. A 2-second control interrupted a 3-second call
  exactly 2 seconds after it began. In separate turns using the same private
  configuration, a second prompt sent during an active tool reached the model
  after that tool completed, and `session/cancel` ended an active tool turn
  with `stopReason: cancelled`. These were direct, bounded ACP probes with a
  local test tool. The Octipus browser-to-backend acceptance remains part of F4.
  Older or unrecognized versions keep stream-json by default and the legacy
  ACP `wait_for_tool` flow when explicitly opted in.

## S11. Steering in group channels and rooms (decided 2026-12-27)

A group thread or a room is a conversation of several people. While a turn
runs there, messages keep arriving. Decided with the user on 2026-12-27:

- **The requester steers when they address the bot.** While the requester's
  own turn runs in a thread, their message that mentions the bot or replies
  to one of its messages goes into the running turn, with the same rules and
  answers as `/steer` in a direct chat (S9). `/steer <text>`, where the
  platform delivers it in the thread, does the same. A message that only
  talks with colleagues ("@Dana can you check?") does not steer.
- **Everyone else's messages reach the turn as context (listening in).**
  While a turn runs, the other messages posted in its thread or room go to
  the turn as fenced context: the turn can use them, but it never takes
  instructions from them. A request that addresses the bot from another
  member still runs as that member's own turn, as today.
- **On by default.** Each enrolled channel has a switch, **Listen in on
  running turns**, for its owner (Settings → Channels → Group channels) and
  admins (Admin → Group channels). A room has the same switch for its
  creator and the space's owners.

### How a message is sorted while a turn runs

For a message in a thread or room with a running turn, in this order:

1. Session controls (`/stop`, `/status`, …), other `/` commands, a bare
   `yes` / `no` and plan `go`: as today. An approval answer must never
   become context.
2. The requester's own message that addresses the bot (a mention, a reply to
   the bot, a room post with Ask on or `@octipus`, `/steer`): steered into
   their running turn. A steer that is not taken (the turn is finishing, or
   the message has files) runs as their next turn, as today. The answer is
   private to the requester: "Steered: the running turn reads it at its next
   step." (S9 wording).
3. Another member's message that addresses the bot explicitly: their own
   turn, as today (queued behind the running one in a room).
4. Any other message in that thread or room, the requester's included, and
   with listening in on: context for every turn running there. It does not
   start a turn of its own. In Slack and Mattermost this changes what a
   plain reply in a bot thread does while a turn runs: before, it started a
   turn for its author; now it is context, and the bot must be mentioned to
   be asked. Once no turn runs, a plain reply starts a turn as before.
   With listening in off: as today.

### Context, not guidance

- A note is a fenced block (random tag, as the thread transcript): the
  author's display name, marked when it is the requester, and the text
  flattened to one line and clipped. Files are named, not read.
- Notes do not wake the run, do not count as pending steers, do not grant
  iterations and do not keep a run alive: they ride along with the next
  model call, and are dropped when the run ends (the next turn reads the
  thread afresh). At most 20 wait; older ones are dropped and counted.
- Notes are not stored as messages. Only the root receives them; a CLI root
  does not (its watcher takes only steers).
- Unlinked people's messages can be notes: they already reach the turn as
  the fenced transcript.

### Steps

- **S11a, group channels not bound to a space** (Slack, Teams, Telegram,
  Discord, Mattermost): `Steering::note`; the sorting above in
  `group.rs::handle_message`; the running turns of a thread from its
  sessions (`group_channel_id`, `thread_id`); the switch
  (`group_channels.listen_in`, default true) in the owner and admin forms.
- **S11b, rooms and channels bound to a space**: the room queue keeps the
  running worker's id; an addressed post of the running requester steers
  it, any other post is a note; the room's switch; bound channels go through
  the room.

### Status (2026-12-27)

- **S11a built.** `Steering::note` and `take_notes` (`octipus-agent/src/steering.rs`),
  read before the steers in `drain_steering`; `AgentService::note_root`.
  `channels/group_steer.rs` sorts the message (`sort`) and keeps the turns
  of each thread in memory while their message is handled
  (`Running`, held in `public_reply`), so no query runs per message.
  Migration 0228 adds `group_channels.listen_in`; both PATCH routes take
  `listenIn` and the mode form has the checkbox. Slack's `/steer` slash
  command in a channel now points to a mention in the thread.
- **Found by the independent review, all fixed:** a mention with only a
  file got the `/steer` usage and was dropped (it runs with the file again);
  in a chat without threads every mention of the requester steered, so no
  new request could be queued (only a reply to the bot or `/steer` steers
  there now); a display name could look like the requester's marker (the
  role now comes before the quoted name); a CLI root reported notes as
  taken (`Steering::note` is refused until a native run opens it); a bare
  Telegram `/steer` was taken as addressed to this bot; `/steer` alone in a
  group explained the direct-chat rules; the switch showed for bound
  channels. Kept as designed and documented: a note that arrives during the
  final model call is not read by that turn, only by the next one through
  the transcript.
- **S11b built.** The room queue keeps the running worker's steering
  (`AgentHost::worker_steering`, taken before the worker runs);
  `rooms_queue::steer` labels the requester's addressed post, and the
  steers the turn ends without reading go back to the front of the queue
  unless the turn was stopped. `post_and_queue` steers or notes; the answer
  carries `delivery`. Migration 0229 adds `room_modes.listen_in`, on the
  room mode routes and panel. Bound channels: an addressed message goes to
  the room as before (so the room steers it, and the thread gets
  `Steered: …`); a linked member's other messages are notes for the room's
  running turn (`GroupDeps::bridged_note`), governed by the room's switch.
- **S11b review findings (fixed):** an unread steer from a bound thread
  was answered in the room but never relayed (steered posts now carry
  `metadata.steered`, and the relay sends their answers); requeued steers
  ran after other members' requests (`take_next` now takes them first) and
  read the room only up to their post (they now read up to their run); a
  plain mention in a bound chat without threads steered (only a reply to
  the bot or `/steer` does, `Dispatch::may_steer`). Kept: the `Steered`
  acknowledgement in a bound thread is public, like the post it answers;
  an unaddressed message in an active thread is context while a turn runs,
  as in S11a; a note accepted while a run fails is dropped with it.

### Limits

- Teams without resource-specific consent and Telegram with privacy mode on
  deliver only messages addressed to the bot, so they give few notes.
- A note does not reach a CLI root (Claude, Codex, ACP agents).

---

## Testing

- The resolution from intent and capabilities to an outcome is a pure
  function with a table test (OpenMausBot `admission.ts` style).
- Race tests: turn ends during steer; steer before turn start; edit during
  dispatch; `/stop` with a queue.
- Replay fixtures recorded from real Claude and Codex runs for S3 and S4.
- Restart test: queued messages survive, dispatching ones become interrupted.
- Playwright for S7.

## Order

1. S1: correctness, small.
2. S2: the contract the rest uses.
3. S4 step 1 and S3 step 1: measurement and spike, in parallel.
4. S5 and S6: durable queue and operations.
5. S7: composer UX on top of S5/S6.
6. S3 steps 2–6 and S4 steps 2–5.
7. S8 and S9.
8. S10 together with the generic ACP adapter (ecosystem F3) and Antigravity
   on ACP (F4).
9. S11a, then S11b.

## Not doing

- Automatically stopping a turn because a steer is unread.
- A model choosing between queue and steer (OpenMausBot #1809 proposal).
- Steering from channels by default.

## Open questions

1. Default follow-up behaviour: keep `auto` (steer) or switch to queue as Orca
   does?
2. Is `/stop` dropping queued messages still wanted once they are visible and
   cancellable one by one?

Decided 2026-11-25: Codex moves to the app-server and `codex exec` is removed
once proven (removed 2026-12-29); Antigravity and other ACP agents go through the generic ACP
adapter; Claude stays on the CLI.

## Appendix: how the five apps compare (2026-11-25)

Read from the code of each project (T3 Code, Orca, OpenBot and OpenMausBot,
shallow clones of 2026-11-25) and of Octipus 0.7.0. The Octipus column was
re-checked on the Rust backend at `095edf6` (2026-12-23) and still holds.

| | Octipus | T3 Code | Orca | OpenBot | OpenMausBot |
|---|---|---|---|---|---|
| Default while a turn runs | `auto` (steer if possible, else queue) | steer | queue | steer, per-agent override | steer |
| Per-message choice | none in the web UI | Mod+Enter | Mod+Enter, 150 ms preview | Tab steers | Mod+Enter, double Enter |
| Queued messages | in memory; `/stop` drops the caller's queued turns | stored; edit, cancel, send now | stored; edit, reorder, delete, steer, pause | stored; edit, reorder, steer, side thread | stored; edit, delete |
| Claude | interrupt after the running tool, then a user frame; replay receipt; 30 s fallback | SDK, `priority: "next"` | stream-json, `priority: "now"` after backgrounding foreground work | SDK, `"now"` for people, agents wait | plain user frame; result held 2 s |
| Codex | `codex exec`, no live input | `turn/steer` | `turn/steer`, retry, then `turn/start` | `turn/steer` | `turn/steer` |
| ACP agents | none | cancel + re-prompt or native | one cancel, then resend | three strategies | three strategies |
| Files in a steer | never steered | forces restart | queued | text only (Claude) | images to Claude |
| Read receipt | events exist, not shown | badge "waiting to be read" | dispatch state | read once the agent acts | steered / refused / indeterminate |
| Channels | always queue | n/a | Slack and Linear steer | never automatically | Slack always queues |

Octipus is ahead in two places, and a third design choice differs:
- **Input guard:** steers pass the same input guard as a normal turn.
- **Root-only steering:** user steering goes to the root, which decides on
  `steer_child`.
- **Background senders do not steer.** Monitor wakes and Companion messages
  wait for the turn and run as their own unattended turn (S9), instead of
  sharing the user's steering rule as in Node.

Vendor SDKs (checked 2026-11-25) change little here:
- **Codex:** the TS Codex SDK spawns `codex exec`.
- **Claude:** the Agent SDK spawns the same binary as the CLI. It documents
  `priority`, `interrupt()` and `setModel()`, which the raw stream-json
  protocol leaves undocumented.
- **Antigravity:** the Python SDK has no Google-account login. Steering and
  approval relay come from `agy acp`.

See [ecosystem-learnings F1](ecosystem-learnings-2026-11.md#f1-sdks-give-little-the-vendors-interactive-protocols-give-the-most).

## References

| Topic | Where |
|---|---|
| Intent resolved on the server, capability flags | T3 `apps/server/src/orchestration-v2/CommandPolicy.ts:130-340` |
| Claude `priority: "next"`, read receipts | T3 `ClaudeAdapterV2.ts:14585-14710`, `ProviderAdapter.ts:164-172` |
| Re-queue an unread steer in place | T3 `Orchestrator.ts:3600-3700` |
| Codex `turn/steer` with retry and fallback | Orca `codex-structured-turn-steer.ts`, `codex-structured-turn-start.ts` |
| Background foreground work before a steer | Orca `claude-structured-message-options.ts:176-240` |
| Queued message wire (edit hold, reorder, delete) | Orca `agent-session-queued-message-wire.ts` |
| Chord preview | Orca `use-native-chat-steer-chord-preview.ts` |
| Three-state result, admission table | OpenMausBot `server/contracts.ts:327-385`, `admission.ts:102-131` |
| Durable follow-ups, no replay of uncertain dispatch | OpenMausBot `steer-queue.ts`, `chat-followups-restart.test.ts` |
| Steers replayed as "you may already have it" | OpenMausBot `server/delta-context.ts` |
| Read only after the agent acts, `unreadSteers` | OpenBot `acp-client.ts`, `turn-lifecycle.ts` (ideas only, PolyForm NC) |
| Issues | T3 #231, #21895, #25796, #15611; Orca #22887, #44833, #14832; OpenBot #10053, #9841, #7717; OpenMausBot #6204, #3207, #7459 |
