# Chat continuity

This guide explains how the Rust backend handles messages during active turns, conversation compaction and history refresh. See the [WebSocket contract](../contract/ws-messages.schema.json) for client message formats.

## Midrun messages

Root Claude Code and Codex CLI public assistant text is forwarded to chat once
subsequent work confirms it is an intermediate message. The last answer keeps
the normal completion path. Thinking/reasoning blocks, tool output and child
agent prose are not forwarded as chat messages. Buffered CLI adapters still
deliver their text at completion.

Both these updates and `send_status_update` are saved as assistant messages
with progress metadata before being published. WebUI and TUI show them without
ending the active turn; they remain in history after a reload. Stable message
IDs prevent duplicate delivery, and generation checks reject updates from a
conversation cleared while the agent was running.

The instructions ask agents to work quietly and speak only for meaningful
findings, blockers or changes of direction. There is no timed narration quota.
User decisions still use `request_user_approval`; a progress message does not
pause execution or wait for an answer.

## CLI compaction

For a session with a saved root CLI conversation, `/compact` compacts that vendor
conversation and retains its ID, fingerprint, and acknowledgement cursor. It runs
under the same conversation lock as root turns. Child CLI conversations are not
compacted by this command.

- Claude Code (including adapters using its protocol): resumes the exact session
  in its workspace and sends `/compact [focus]` through stdin. Success requires a
  `compact_boundary` event for that session; an ordinary answer is not success.
- Codex CLI: resumes the exact thread through app-server, calls
  `thread/compact/start`, and waits for the compaction item and successful turn
  completion. The command does not create a thread or send a normal prompt.
  Focus instructions are unsupported by this API and are rejected explicitly.

Failures retain the existing session mapping. Maintenance disables unrelated MCP
servers and tools where supported; it does not fall back to an Octipus summary.
Reported token usage is recorded against the session as `cli_compaction`;
missing vendor usage is marked unavailable rather than presented as measured zero.
Automatic Octipus summarization skips sessions with root CLI conversations,
leaving automatic context management to the vendor. Sessions without a saved CLI
conversation retain Octipus's existing checkpoint summarization.

The CLI transports are covered with protocol fixtures; these tests do not compact
an operator's live CLI history. Codex's protocol is documented in the
[official app-server reference](https://learn.chatgpt.com/docs/app-server#trigger-thread-compaction).

## Attachments

The web UI uploads pasted, dropped or selected files of any kind to the
session's workspace through `POST /api/sessions/:id/attachments`. Limits are ten
attachments per message and 10 MiB per file; the composer says which files it
left out and why. Generated directories prevent name collisions. If an upload
fails, the message and its files return to the composer.

The files belong to the message (`metadata.attachments` of the user's row), not
to its text. The chat shows images as thumbnails, recordings with a player and
other files as cards. Each opens in the chat's file view: text, Markdown, images
and PDFs are shown there, and every file up to 10 MiB downloads from there.
Older messages, and messages of the TUI, name their files in `Attached file:`
lines; the web chat shows those the same way.

What the model gets of an image, a recording or a document is in
[Images and audio](MEDIA.md).

### TUI images

Use `Alt+V`, `F9`, or `/attach` to attach an image from the local clipboard.
`Ctrl+V` works when the terminal forwards that key to the application; terminal
paste bindings can intercept it. `/attach "path/to/image.png"` works without a
clipboard helper, including over SSH. The file is read on the TUI host and its
bytes are sent to the gateway, so the backend need not share its filesystem.

The composer inserts `[image1]`, `[image2]`, etc. and the transcript confirms
local receipt. Send the marker with your question; deleting it omits that image.
The gateway stores the file and appends its reference to the durable user message.
Images require a full turn and cannot be reduced to text-only mid-turn steering.

Windows uses the system clipboard through PowerShell. macOS requires `pngpaste`;
Linux uses `wl-paste` (Wayland) or `xclip` (X11). Clipboard failure is explicit,
with the file-path command as the fallback. No inline terminal image renderer is
required. Limits and backend image handling match the web chat.

## History refresh

Messages update as soon as their request returns, independently of agent history.
Reconciliation retains live messages until persistence catches up and matches
optimistic rows one-for-one. Older responses cannot overwrite newer applied
snapshots. Clearing the UI invalidates requests already in flight.

The web chat loads the newest 100 messages
(`GET /api/sessions/:id/messages?page=true&limit=100`) and the page before the
oldest one (`&before=<message id>`) when you scroll to the top. A refresh reads
the newest page only and keeps the older ones shown. If more than a page was
missed, the transcript starts again from the newest page.

## Drafts

The web composer keeps unsent text per user, workspace and chat in the browser's
local storage. It survives a reload or a closed tab until you send it, clear it or
sign out, for 30 days at most. Attached files last only as long as the page.

**Last updated 2026-12-25.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
