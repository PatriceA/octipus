# Session monitors

An agent can arm a persistent, one-shot monitor and end its turn. Octipus checks the condition without an LLM and resumes the same session when it matches or reaches its deadline. A session can keep working on other tasks while a monitor waits.

In an open chat, the bell shows how many monitors can wake the session.
**Waiting for wake-up** shows the earliest scheduled check or deadline in
local time. A check may leave the monitor armed. **Wake-up queued** means a
continuation is ready and **Resuming session** means delivery has begun.
Paused, cancelled, completed and blocked monitors do not count toward the bell.

Select the bell or open **Session tools → Monitors** to see last and next checks, deadlines, errors,
and pause, resume, or cancel controls. The agent can manage monitors using
`monitor__create`, `monitor__list`, `monitor__pause`, `monitor__resume`, and
`monitor__cancel`.

## Browser pipeline example

After starting a run, capture its specific tab, URL, and status selector, then call `monitor__create`:

```json
{
  "name": "Wait for pipeline run 123",
  "source": {
    "kind": "browser",
    "tabId": 42,
    "url": "https://ci.example/runs/123",
    "selector": "[data-testid='run-status']",
    "condition": {
      "path": "text",
      "operator": "in",
      "value": ["Succeeded", "Failed", "Cancelled"]
    }
  },
  "intervalSeconds": 30,
  "timeoutSeconds": 1800,
  "continuation": "Inspect run 123. On success collect the artifacts; on failure inspect the logs and report the cause. On timeout report the last observed status."
}
```

The agent can end its turn after creation succeeds. An agent-created tab referenced by an active monitor is protected from automatic end-of-turn cleanup. The monitor reads the exact tab, verifies its exact URL, and reads only the selected element. It never switches to the active tab, clicks, navigates, or executes agent-supplied JavaScript. Missing elements, navigation to login, and extension disconnection are recorded as probe errors and retried subject to the failure limit below. Tabs retained for a monitor remain open for the continuation/user to inspect and close.

Keep Octipus and the browser running for each browser check. Connect the
extension with a personal token from the account that owns the session.

## Sources and conditions

- `browser`: `tabId`, exact HTTP(S) `url`, `selector`, and `condition` (normally `path: "text"`). Uses existing browser `extract` permissions.
- `tool`: `name` (full `container__action`), `args`, and `condition`. Only actions declared read/list/search/inspect or explicitly marked read-only by their tool implementation are accepted. Current tool permissions still apply, using the creator's role and current session workspace. Arbitrary shell commands, page evaluation, and writes cannot be polling probes.
- `event`: exact gateway event `type`, `condition`, and optional `fallback` tool source. Gateway observations have `{payload, sessionId, source}`. Match the particular run/agent identity, not just a broad completion event. Events lacking an owner are ignored. A read-only fallback reconciles completion if an event was missed while Octipus was offline.
- `time`: `at` in UTC ISO format, before the monitor deadline.

Conditions select a dotted `path` (empty means the whole result) and support `equals`, `in`, `contains`, and `changed`. `changed` records the first successful observation as its baseline. A missing field is unavailable, not a successful change. Intervals are 10–3600 seconds, deadlines 30 seconds–7 days; defaults are 30 seconds and 30 minutes. There is a limit of 20 active monitors per session.

`equals`, `in`, and `contains` check the full selected value, including on the delivery re-read. If its JSON representation exceeds 16,000 UTF-16 code units, the stored and delivered value is a preview with `truncated`, `preview`, and `offsetBytes`. For a text match, the preview starts near the first hit. The HTTP events endpoint accepts up to 1 MiB of serialized JSON in `payload`.

`changed` requires an exact baseline. Oversized values and values containing NUL characters count as errors and leave the last good baseline intact. Event and fallback readings have independent baselines and error counts. Older combined readings are ambiguous, so each source establishes a fresh baseline on its first successful check after upgrade.

Authenticated integrations can post an event to `POST /api/sessions/:id/monitors/events` with `{ "type": "ci.completed", "payload": { "id": 123 } }`. The session scope and owner are checked before accepting the event. `GET /api/sessions/:id/monitors` lists monitors; `POST /api/sessions/:id/monitors/:monitorId/control` accepts `{ "action": "pause" | "resume" | "cancel" }`.

## Waiting for a usage limit

When a CLI model such as Claude Code or Codex reaches the usage limit of its
subscription during your chat, Octipus arms a `time` monitor for that
conversation. A minute or two after the reset it continues the interrupted
request without a new message from you, also after a restart. The chat shows
**Waiting for the usage limit to reset** with the time.

- If the CLI does not say when the limit resets, Octipus tries again every
  hour. One conversation waits at most 24 times in 25 hours.
- To stop it, cancel the wait under **Session tools → Monitors**. Any later
  turn that works, for example on another model, ends the wait too.
- The continuation is unattended: a step that needs your approval is refused
  and reported.
- Schedules, API requests, e-mail, group chats and shared rooms do not wait.
  A schedule simply runs again at its next time.

A **pipeline** whose stage reaches a limit waits too, without a monitor and
without asking: the run pauses, keeps its finished stages, and resumes by
itself a minute after the reset the provider reported, or in an hour when it
reported none. The run's summary shows the time. Resume it sooner after you
set a Backup model for the topic, or stop it to keep it from resuming. After
200 such waits without a completed stage it stays paused.

It does not resume by itself when something else needs you: you paused it, or
another plan item waits for a decision, an approval or the token budget. Then
it stays paused until you resume it.

A resume by itself works like the Resume button: it also retries items held for
a later date. A stage you had already approved is not asked about again; later
stages still ask for their own approval. You are not asked to review a replay:
the interrupted stage runs again, so work it did before the limit can happen
twice (a command, a message). Remote (federated) runs are still asked.

A call whose outcome is not known is still checked
([Action recovery](ACTION-RECOVERY.md)), but only before a call that could
collide with it: the same tool, an MCP call, or another tool that works in the
workspace. With automatic recovery on, that check passes by itself. Tools built
into a CLI model (Claude Code, Codex) are not recorded at all.

## Persistence and continuation

Migration `0110_session_monitors` stores monitor definitions, check leases,
observations, and wake-up states. The Rust background worker checks and resumes
monitors. The installation process with `OCTIPUS_CRON_OWNER=rust` runs this
worker by default. Checks run with bounded concurrency, independently of
delivery. Matching is deterministic and uses no model calls.

`armed → ready → delivering → completed` is the normal lifecycle. Errors while observing leave a visible error on the armed monitor. Three consecutive identical errors from the same probe wake the session with a `probe_error` diagnostic. This wake omits the saved continuation because the condition is unconfirmed. A successful check clears the count and a different error starts a new count at one. Counts survive restarts. Expiration creates a timeout wake-up carrying the last error/observation. Pause does not extend the deadline. Cancellation invalidates pending checks and wake-ups; it cannot undo a continuation that already started. Clearing, deleting, or archiving the session prevents an old monitor from resuming that conversation.

Ready wake-ups survive restart. Claiming delivery is atomic, and session turns share an in-process queue so a monitor waits behind an active user turn. Duplicate events cannot deliver a one-shot monitor twice. Interactive `/stop`, `/clear`, `/status`, `/cancel`, and `/help` bypass the turn queue. Replies are published to webchat/gateway clients and sent back to the original messaging conversation/thread. Failed or cancelled continuations appear as Needs review even when an agent ID was assigned. A stopped/crashed delivery has an uncertain outcome: after its lease expires it becomes `blocked` (Needs review), rather than blindly repeating external actions. Review the session and create another monitor if appropriate.

Monitors use the unattended `monitor` channel. They inherit normal tool
permissions, and actions needing fresh approval require review. A continuation
runs live in the conversation on the conversation's own model, a vendor CLI
included. Native tool calls that would need approval are refused, not
prompted. It needs an active
personal conversation; enrolled group-channel continuations go to **Needs
review**. With no model configured, the monitor posts a plain notice with what
it observed and the saved follow-up instead.
External observations are marked as data in the continuation message. Web and desktop chat show the wake-up on one line. Expand it to read the saved instructions and observations.

The gateway event bus is in-memory: events lost before persistence are not replayed after a crash. Use a tool fallback for important event waits, or have an external sender retry the authenticated event endpoint. Session turn serialization currently assumes the existing single Octipus agent-server process; running multiple agent servers against the same database requires distributed session coordination before it is supported. Browser push/DOM subscriptions, screenshot interpretation, recurring monitors, and composite boolean conditions are not part of this first version. For a recurring agent run, use a scheduled hook ([Hooks](./HOOKS.md#scheduled-tasks)): it runs at each scheduled time and does not wake on a change between runs.
