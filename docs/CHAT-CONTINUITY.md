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

## Edit and resend

In the web chat, **Edit** under one of your own messages opens it in place.
Sending it takes the old message and everything after it out of the
conversation and answers the new one there, with the files the old one had. If
a turn of that chat is running, it is stopped first. Commands, answers to an
interactive view and room messages have no Edit.

The terminal app has `/edit`, a picker of your messages that puts the chosen one
in the composer, and `/retry` for the last question. The mobile app has Edit in
the menu of your message and Try again under the last answer. Both offer them
only while the chat is not working. The terminal editor (`octi edit`) has
neither.

**Try again** under the last answer sends the same question in its own place,
with its files and the chat's current model and output setting. It is under the
question itself when its turn failed or was stopped without an answer. It is not
offered while the chat is working, or when something else, such as a reminder,
came after the answer.

What was done in the replaced part stays done: changed files, sent mail, saved
memories and token usage are not undone.

The client sends `chat.send` with `replaces: <message id>`. The server checks
first and answers `refused` with the reason, leaving the chat and any running
turn alone, when the message is not one the user wrote, is no longer in the
chat, or is from before the conversation was cleared. Otherwise:

- the replaced rows stay in the database as internal rows with `replacedAt`;
  history and later model calls leave them out
- a compaction summary is kept only when it ends before the edited message
- a saved CLI conversation is dropped, so the CLI starts a new one from the
  remaining history
- `chat.rewound { messageId, turnId }` tells every open tab to drop that
  message and what follows it

`chat.sent { messageId, turnId }` follows when the new message is stored. It is
sent for every message that carries a `turnId`, over the gateway or
`POST /api/chat`, so that a client learns the id it needs to edit a message it
has just sent. An answer of a replaced turn that arrives after `chat.rewound`
(a late REST response) is not shown.

## Branch

**Branch** under a message in the web chat starts a new chat with the
conversation up to and including that message, and opens it. The original stays
as it is, also while it is working. The Companion chat, rooms and the views of
another install have no Branch. In the terminal app `/branch` picks the message;
the mobile app has Branch under answers and in the menu of your own messages.

Both chats work with the same files: a branch copies the conversation, not the
workspace. A file changed in one chat is changed in the other.

The client calls `POST /api/sessions/{id}/branch` with `{ messageId }`. The
server copies in one transaction:

- the messages since the conversation was last cleared, with new ids and their
  own times; messages that were replaced are left out
- the interactive answers in them
- the project, execution environment, plan mode, token budget, CLI model
  settings and `/model` choice
- the protection level and flow label, so a branch is guarded like its original
- the compaction summary, when it ends within the copied part

It does not copy saved CLI conversations (the CLI starts a new one from the
copied messages), running work, work plans, monitors or skill offers.

A message from before the conversation was cleared, or one that is no longer in
the chat, is refused with `409` and the reason.

## Search

A search finds what was said in your chats, not only their names. In the web
app it is the search field of **Sessions**: matching messages are listed under
**In conversations**, and one opens its chat at that message, which is outlined.
In the terminal app it is `/find <words>`, in the mobile app the field above the
session list.

- Every word must be in the same message, or in the chat's title. Case does not
  matter, and a part of a word is enough. `"in quotes"` is one phrase.
- It covers your own chats of the current workspace: your messages and the
  answers. Rooms, tool output and messages of replaced parts are not searched.
- The newest matches come first, at most three messages for each chat.

Clients call `GET /api/sessions/search` ([API](API.md#sessions)). It reads the
stored messages without an index of its own: 50,000 messages (about 100 MB)
took 0.4 to 0.8 seconds in a test. To open a chat at a message, the web app
takes `/chat?session=<id>&message=<message id>`.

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
left out and why. Generated directories prevent name collisions. In a project
folder they are in `.octipus/attachments/`, and copies for the model in
`.octipus/media/cache/`. Octipus puts a `.gitignore` in both so that git leaves
them out. If an upload
fails, the message and its files return to the composer.

Pasted text of 32 KiB or more is attached as `pasted-text.txt` instead of being
typed into the composer. It is then a file like any other: it asks for a
sensitivity where those are on, the model gets its first 64 KiB with the turn and
reads the rest from the workspace, and later turns do not carry the text. While a
turn runs, a large paste stays text, because only text steers a running turn.

The files belong to the message (`metadata.attachments` of the user's row), not
to its text. The chat shows images as thumbnails, recordings with a player and
other files as cards. Each opens in the chat's file view: text, Markdown, images
and PDFs are shown there, and every file up to 10 MiB downloads from there.
Older messages, and messages of the TUI, name their files in `Attached file:`
lines; the web chat shows those the same way.

What the model gets of an image, a recording or a document is in
[Images and audio](MEDIA.md).

### Files in the terminal app

`/attach <path>` attaches any file of the TUI host: a PDF, a document, an image,
a recording. Quotes around the path and the backslashes a terminal writes when
you drop a file on it are understood, so type `/attach ` and drop the file. A
message takes 10 files of up to 10 MiB each.

Use `Alt+V`, `F9`, or `/attach` without a path to attach an image from the local clipboard.
`Ctrl+V` works when the terminal forwards that key to the application; terminal
paste bindings can intercept it. `/attach` with a path works without a
clipboard helper, including over SSH. The file is read on the TUI host and its
bytes are sent to the gateway, so the backend need not share its filesystem.

The composer inserts `[image1]`, `[file2]`, etc. and the transcript confirms
local receipt. Send the marker with your question; deleting it omits that file.
The gateway stores the file and appends its reference to the durable user message.
Files require a full turn and cannot be reduced to text-only mid-turn steering.

Windows uses the system clipboard through PowerShell. macOS requires `pngpaste`;
Linux uses `wl-paste` (Wayland) or `xclip` (X11). Clipboard failure is explicit,
with the file-path command as the fallback. No inline terminal image renderer is
required. Limits and backend handling match the web chat.

## Told on the phone

A message sent with `notify: true` (`chat.send` or `POST /api/chat`) sends a push
to your phones when its turn ends with an answer or a failure. The mobile app
sets it, unless you switch it off under Settings → Personal. There is no push
for a command's answer, a turn you stopped, a program's turn (`oneShot`,
`channel: "mcp"`) or a message that steered a running turn. A message that waited
in the queue keeps the mark, also over a server restart.

There is none either while one of your clients shows the chat. A client says so
with `viewing` in its `ping`: the id of the chat on its screen. A `ping` without
it clears it, and it counts for 75 seconds after the client's last frame. The
mobile app reports it; the web and terminal apps do not.

The push passes through Google's or Apple's servers. It names the chat by its
title and never contains the answer. The title is left out once the chat has read
content above [level 1](PROTECTION-LEVELS.md). Push has to be set up as for
approvals.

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

**Last updated 2026-12-26.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
