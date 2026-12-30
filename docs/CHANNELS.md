# Channels

Octipus supports multiple messaging channels so you can interact with your agents from wherever you work. All channels are optional except WebChat, which is always available.

## Where settings live

Every channel setting lands in one of three places — know which before you go looking:

- **Secrets** (bot tokens, app/client secrets, signing secrets) → the **encrypted vault**, at **system scope**. Set them on the **Settings → Channels** page (or the **Secrets** page); never paste them into a config file. The vault is the source of truth for credentials.
- **Non-secret settings** (allowed-users lists, webhook URLs, polling timeouts, tenant IDs) → the **DB `settings` table**. Edit them in the Settings UI or via `PUT /api/settings/:key`.
- **`.env`** → a **first-boot seed only**. On first boot the values below are migrated into the DB/vault once; after that the **DB wins** and editing `.env` does nothing. Use the UI to change anything at runtime.

The env vars listed in each table below are therefore bootstrap hints, not the live config. See [CONFIGURATION-PRECEDENCE.md](CONFIGURATION-PRECEDENCE.md) for the full precedence rules.

## Architecture

Every channel extends `BaseChannel` and plugs into the **Unified Message Interface (UMI)**. The UMI normalizes messages from all channels into a common `UnifiedMessage` format and routes them to the root agent. Replies flow back through the same channel.

```
User ─── Telegram ──┐
User ─── Slack ─────┤
User ─── Discord ───┤
User ─── Mattermost ┤
User ─── Teams ─────┼──► UMI ──► Root agent ──► Worker(s) ──► UMI ──► Channel ──► User
User ─── WhatsApp ──┤
User ─── Email ─────┤
User ─── WebChat ───┘
```

The bots (Telegram, Slack, Discord, Mattermost, Teams and WhatsApp) start when the server starts (`rust/crates/octipus-api/src/routes/channels.rs`). **After you save or change a bot's token, ids, server address or allowed users, restart the backend.** [Group channel](#group-channels) settings apply without a restart.

### Attachment Processing

All channels support automatic file attachment processing. When a user sends a file (image, PDF, document), the UMI:
1. Downloads the file via the channel's API
2. Enqueues it for OCR processing (glm-ocr via Ollama)
3. Categorizes and indexes the content into the knowledge base

Supported file types: images (PNG, JPG, WEBP), PDFs, Office documents (DOCX, XLSX), and text files. Processing happens asynchronously — the user gets an immediate acknowledgment while the document pipeline runs in the background.

### Persona narration

Live swarm events (`swarm.node_spawned`, `swarm.node_completed`, `swarm.budget_warning`) are mirrored as a separate `swarm.narration` event with the active persona's rendered text — e.g., "Octipus dispatches a research arm.", "qa arm failed. Predictable." Channels subscribe independently; default volume (`persona.narration: minimal`) keeps it from flooding chats. Per-user setting; the user controls it via `/persona narration off|minimal|chatty` or the web `/persona` page. See [PROMPTING.md](PROMPTING.md#root-agent-persona).

### Steering a running turn

A message sent while a turn runs waits for it and runs as its own turn. To
send it into the running turn instead, start it with `/steer` in a direct
chat on Telegram, Slack, Teams, WhatsApp or Mattermost (`/steer@yourbot …`
works too):

- `/steer use the other file` goes to the turn at its next step, and the bot
  answers `Steered: …`. If the turn ended as it took the message, the answer
  says so: send it again if no reply comes.
- If the turn cannot take it (it belongs to someone else, it is still
  starting, the message has files, or the agent takes no input mid-turn),
  the bot says `Not steered: …` and the message runs as its own after the
  turn.
- With no turn running, the message simply runs. A command after `/steer`
  (`/steer /stop`) runs as the command.
- `/steer` alone explains the command.
- A steer the turn ends without reading (an error, a budget) stays in the
  conversation, unanswered: send it again. Unlike a steer from the web or
  the terminal app, it does not go back into the queue, whose answers reach
  only those apps.
- **Slack** takes a message that starts with `/` as a slash command. Create
  a `/steer` slash command next to `/link` (Setup, step 7); in a DM it
  works as described, elsewhere it answers with a hint. Without it, type a
  space before `/steer`.
- **Mattermost** also takes a leading `/` as its own command: type a space
  before `/steer` (` /steer use the other file`).

Email has no `/steer`: a mail's text is content. In [group
channels](#steering-and-listening-in-a-group-thread) you steer your running
turn by mentioning the bot in its thread; in a room of a space, by asking
Octipus again ([SPACES.md → Rooms](SPACES.md#rooms)).

### Side-channel messages

`chat.interject` is a gateway message type that routes a user message directly through the persona-aware `directResponse` without going through the root agent queue. The reply lands as a `chat.message` event with `sideChannel: true` and persona attribution ("Octipus — side question: …") so UIs can render it distinctly from the main thread. Useful when the user wants a quick aside while a swarm is running. The running root agent is neither cancelled nor blocked.

## Account Linking

All external channels (Telegram, Slack, Discord, Mattermost, Teams, WhatsApp, Email) use the same account linking flow (on [Email](#email): a mail with the subject `link`):

1. Send `/link` in the channel (in Discord and Mattermost: `link`)
2. You receive a 6-character code (valid for 15 minutes)
3. Enter the code in the web UI at **Settings > Channels**

Once linked, your channel identity is bound to your web account. This enables shared sessions, unified permissions, and consistent agent access across all channels.

### Outbound notifications

Hooks, scheduled tasks, monitors, notifications and agents (the `messaging` tool) may always message your own linked chats, including your 1:1 conversation with the bot. Shared channels, groups and Teams group chats or channels are different: the bot only posts there when an admin has approved the chat under **Admin → Notification destinations**, for everyone or for your org. Other targets are refused, or skipped when a hook runs. For Teams, the bot must also have received a message from the conversation once (for your personal chat: message the bot in Teams once). See [Who a hook may notify](HOOKS.md#who-a-hook-may-notify).

#### Replying to a routine

Reply to the result message in your linked private chat. Use **Reply** in
Telegram, Discord, WhatsApp, Teams or email. In Slack and Mattermost, answer in
the message's thread. A reply to Octipus's answer keeps the original session
attached. Replies work for 30 days after delivery.

When Companion is enabled in the original session's workspace (a routine's
session is in your default workspace) with coordination or repair, it can read
and coordinate that session. If it hands your reply on to the session, the
session's answer is sent to the chat you wrote in, and you can reply to it. A
reply to a session's notification can start only that session's saved plan.
With Companion off or observing, the reply goes directly to the session. Replies
to protected sessions, replies with attachments, slash commands and replies by
email go directly to it too.

Permission questions and approvals raised while your reply is being worked on,
Companion's own included, are asked in the chat you replied from, never by mail.
A new chat message without a reply goes to your default workspace's Companion
when enabled, or to your normal chat session. New mail never goes to Companion:
it starts or continues its own mail conversation, as described under
[Email](#email).

This applies to run results sent by **Notify me** and messages sent by the
routine's agent. Fixed-text **Notify** hooks have no run session. For an older
notification that Octipus cannot identify safely, open the original session.
Email results use the linked sender's existing thread after they have sent a
message to Octipus. In draft mode you can reply once the draft has been sent from
**Mail**.

#### When a send fails

Notifications, hook `notify` actions, hook results (`notifyOwner`) and approval prompts are retried when the platform fails the send: the API is down, the bot is reconnecting, or the server restarted in between. A message that goes out on the first try is not stored. A failed one goes into `channel_deliveries` and is retried after 30 s, 1, 2, 5, 10 and 20 minutes, about 38 minutes in all. If every attempt fails, the row is marked `failed` and you get an in-app notification (`channel_delivery_failed`) with the last error and the start of the message.

- Only a platform failure is queued. These fail once, as before, and are not queued: a target you may not message, a platform this install never set up, and a Teams chat whose conversation is not known yet (it becomes known only after you message the bot).
- A queued message whose target was unlinked since is dropped on its next attempt. One whose Teams chat can no longer be found ends in `failed`, and you get the notification at once rather than after every retry.
- An attempt that fails inside Octipus (a check or the database) counts as an attempt too, so such a message also ends in `failed` with a notification instead of being retried forever.
- An approval prompt is retried only while the request still waits. If it is answered in the web app meanwhile, the retry is dropped. Once a retry posts it, a reply in that chat answers it. Approvals live in the process that raised them, so only that process retries their prompts, even when several processes share the database. After a restart, the earlier process's prompts are dropped once they are two hours old. The approval itself is still open in the web app.
- Delivery is at least once. If the server dies after a platform accepts a message but before it is marked sent, that message is sent again after the restart.
- Not covered: replies to a chat turn, the `messaging` tool (the agent sees the failure and decides), and monitor results (they have their own delivery state).

---

## Telegram

**Protocol:** Long polling (no public URL required)
**Library:** [grammY](https://grammy.dev/)
**Source:** `rust/crates/octipus-api/src/routes/channels/telegram.rs`

### Setup

1. Open Telegram and message [@BotFather](https://t.me/botfather)
2. Send `/newbot` and follow the prompts to create your bot
3. Copy the bot token

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `telegram.botToken` | `TELEGRAM_BOT_TOKEN` | Vault | Bot token from BotFather (secret, stored in vault) |
| `telegram.allowedUsers` | `TELEGRAM_ALLOWED_USERS` | DB-settings | Comma-separated Telegram user IDs to allow (empty = all) |

> **Finding your numeric Telegram user ID** (for `telegram.allowedUsers`): message [@userinfobot](https://t.me/userinfobot) — it replies with your numeric ID. Alternatively, send `/start` to your own bot and read the backend logs (`tail -f ~/.octipus/backend.log`); the incoming update logs the sender's numeric `id`. Telegram IDs are numbers, not @usernames.

### Bot Commands

| Command | Description |
|---------|-------------|
| `/start` | Initialize the bot |
| `/help` | Show available commands |
| `/link` | Get a code to link your account |
| `/status` | Check bot status |
| `/clear` | Clear conversation history |

### Features

- Text, photo, document, voice, and video messages
- Reply-to message context
- Automatic message chunking (4096 char limit)
- Markdown formatting in responses
- Allowed-users whitelist

### Telegram through the hosted relay

An install enrolled with the [hosted relay](RELAY.md) can use the relay's
shared Octipus bot instead of creating its own bot in BotFather. An
administrator turns on **Shared Telegram bot** (`relay.telegram`) on the Relay
settings page and restarts Octipus. The setting has no effect while an own
bot token (`telegram.botToken` or `TELEGRAM_BOT_TOKEN`) is set: an own bot and
the shared bot are mutually exclusive, and the own bot wins.

Each user links their own chat. On **Link account**, select **Link with the
Octipus bot**. Octipus shows a `t.me` link and a QR code. Open it in Telegram
and press **Start**. The bot names the Octipus install and your account and
asks you to reply YES; nothing is linked until you do, so a link that reaches
someone else cannot bind their chat without their answer. The link works
once, for 15 minutes, and the confirmation waits 10 minutes. From then on the
relay forwards that chat to this install, and the chat is bound to the user
who created the link.

To disconnect, send `/unlink` in the chat, or unbind the chat on **Link
account**: that also stops the relay from forwarding it. The `/link` code
flow above is not used with the shared bot; the relay does the linking, and
Octipus ignores messages from a chat that is not bound to a user.

The relay forwards only chats linked to this install, so
`telegram.allowedUsers` does not apply. A chat that is not linked to any
install gets a line pointing to the Octipus settings, at most once an hour.
Group chats are not forwarded through the relay.

Telegram allows a bot about 30 messages a second in total and one message a
second per chat, and every install on the relay shares that bot. The relay
does not enforce the 30-a-second limit itself; it allows each install 20
messages a minute by default and answers with Telegram's own "Too Many
Requests" error past that, and the adapter retries later.

---

## Slack

**Protocol:** Socket Mode (no public URL required)
**Library:** [Bolt.js](https://slack.dev/bolt-js/)
**Source:** `rust/crates/octipus-api/src/routes/channels/slack.rs`

### Setup

1. Go to [api.slack.com/apps](https://api.slack.com/apps) and click **Create New App**
2. Choose **From scratch**, name your app, select your workspace
3. Under **OAuth & Permissions**, add these Bot Token Scopes:
   - `chat:write` — Send messages
   - `channels:history` — Read channel messages
   - `groups:history` — Read private channel messages
   - `im:history` — Read DM messages
   - `mpim:history` — Read group DM messages
   - `users:read` — Read user profile info
   - `files:read` — Access shared files
   - `files:write` — Send generated images and spoken replies into the thread
   - `app_mentions:read` — Listen for @mentions
   - `commands` — only needed if you add the `/link` or `/steer` slash commands (step 7)
4. Under **Socket Mode**, enable it and generate an **App-Level Token** (`xapp-…`) with `connections:write` scope. With Socket Mode on, Event Subscriptions and Interactivity are delivered over the WebSocket — **no Request URL / event endpoint is configured anywhere** (that's why Octipus settings don't ask for one; the bot connects outbound).
5. Under **Event Subscriptions**, enable events and subscribe to these **bot events**:
   - `message.channels`
   - `message.groups`
   - `message.im`
   - `message.mpim`
   - `app_mention`
6. Under **App Home**, enable the **Messages Tab** and check "Allow users to send Slash commands and messages from the messages tab" — required for users to DM the bot.
7. (Optional) Under **Slash Commands**, create `/link` (the Request URL field is ignored in Socket Mode — put any placeholder). Octipus also accepts the plain message `link`. Create `/steer` the same way to [steer a running turn](#steering-a-running-turn) from a DM. Requires the `commands` scope.
8. **Install / Reinstall to Workspace.**

> ⚠️ **The `xoxb-…` token is only valid after the app is installed to the workspace.** After installing, copy the **Bot User OAuth Token** from *OAuth & Permissions* and save it as the Slack Bot Token secret (system-scoped). If the bot fails every event with `invalid_auth` (Bolt authorizes each event via `auth.test`) and silently never replies, the loaded token is wrong/stale — re-copy and re-save. Restart the backend after saving, so the new token is read. Verify the value you save:
> ```
> curl -H "Authorization: Bearer xoxb-…" https://slack.com/api/auth.test   # expect "ok":true
> ```

### Slack through the hosted relay

An install enrolled with the [hosted relay](RELAY.md#slack) can use the
relay's shared Octipus Slack app instead of creating its own app. An
administrator turns on **Shared Slack app** (`relay.slack`) on the Relay
settings page and restarts Octipus: the Slack adapter starts only when the
server starts. The setting has no effect while an own bot token
(`slack.botToken` or `SLACK_BOT_TOKEN`) is set: an own app and the shared app
are mutually exclusive, and the own app wins. No app token, signing secret or
Socket Mode is needed.

To link the workspace, select **Link Slack workspace** on the Relay page. A
relay page opens that names this install and your account; continue to
Slack, pick the workspace and allow the app. The link works once, for 15
minutes. The Relay page shows the workspace as linked once you return to it.
One workspace links to one install: linking another workspace replaces the
first (and removes the app from it; restart Octipus afterwards), and a
workspace already linked to another install must be unlinked there first.
Each Slack user then links their own account as usual: send `link` to the app
(or use `/link`) and enter the code under Settings → Channels.

To disconnect, select **Unlink Slack workspace** on the Relay page. The relay
deletes the workspace's bot token and removes the app from the workspace.
Removing the app in Slack has the same effect. `channel_history` and
`channel_search` need an own bot token and do not work through the relay.

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `slack.botToken` | `SLACK_BOT_TOKEN` | Vault | Bot token (`xoxb-...`) (secret, stored in vault) |
| `slack.appToken` | `SLACK_APP_TOKEN` | Vault | App-level token (`xapp-...`) (secret, stored in vault) |
| `slack.signingSecret` | `SLACK_SIGNING_SECRET` | Vault | Signing secret from app settings (secret, stored in vault) |
| `slack.userToken` | `SLACK_USER_TOKEN` | Vault | Optional user token (`xoxp-...`). **Only needed for `channel_search`** — Slack does not expose `search.messages` to bot tokens at all. Add the `search:read` User Token Scope under *OAuth & Permissions*, reinstall, and copy the **User** OAuth Token. Without it, `channel_search` scans one named channel's history instead and says so in its result. |

Optional scopes: `reactions:write` lets the bot mark progress on messages
with emoji (👀, ✅); without it those calls fail silently.
The bot notes which direct message is yours when you write to it, so that
approvals, notifications and replies from background runs can reach it. After
an upgrade from a version without this, send it one message.
`channels:read` and `groups:read` let the bot read a channel's
name when it is enrolled as a [group channel](#group-channels) (otherwise the
settings pages show the channel id). `reactions:read`, with the
`reaction_added` bot event, lets members of a group channel hand the bot work
with the 🐙 reaction (without them only `@Octipus take this` does) and rate
its replies with ✅ / ❌; add the `reaction_removed` event too so a withdrawn
reaction is withdrawn as feedback.

### Features

- Direct messages and @mentions
- [Group channels](#group-channels): answers in a shared channel only when enrolled and addressed
- Thread-based conversations
- File attachments (images, documents)
- Rich message blocks with Markdown
- Socket Mode (no public endpoint needed)
- Account linking via `link` keyword
- Reading history and searching messages — see [Reading a conversation back](#reading-a-conversation-back)

### Group channels

Invite the bot to a channel and it stays **silent** there until a linked
member enrols the channel by typing `@Octipus join` in it. Typing it in the
channel is what proves the member belongs there, so there is no form for it.
The member who enrols becomes the channel's **owner**: they can remove the bot
under **Settings → Channels → Group channels** or with `@Octipus leave`.

Once enrolled, the bot:

- **answers only when addressed** — an @mention, or a reply in a thread it is
  already part of. Every other message is ignored, and costs nothing. A
  thread idle past the session retention window (`sessions.retentionDays`,
  14 days by default) is forgotten, unless it has a taken task still open:
  mention the bot to pick it up again;
- **replies in a thread** on the message that addressed it;
- **runs each turn as the member who asked**, with that member's permissions,
  tools, budgets, workspace and session — never as the owner. Each member has
  their own session per thread; what others said reaches the turn as a
  transcript of the thread (or of the latest channel messages for a new
  mention), read back with the bot token, one message per line inside a
  tagged block that members' text and display names cannot close or imitate.
  The member's own text is passed on — and stored — unchanged, so commands
  (`/stop`), plan `go` and approval replies work in threads as in a DM; the
  framing and transcript travel beside it as turn context;
- **keeps personal context out**: the requester's memories are neither loaded
  nor extracted (also not on compaction), the thread is never used for
  learning, and reading their private data (mail, drive, chat, `data`
  queries) asks for approval first, because the answer is posted where
  everyone can read it ([flow guard](FLOW-GUARD.md));
- **asks permission of the requester only** — the thread gets a prompt without
  details, the details (file, command, recipient, message) go to the requester
  as an ephemeral message only they can see, and another member's "yes" does
  not count. Prompts waiting in different threads or chats are answered where
  they were asked; a reply answers the newest one, and the confirmation names
  the tool it decided. In a thread only a bare `yes` / `no` counts — for
  permission prompts and pipeline approvals alike — so talk with colleagues
  ("no, let me check with Dana first") never answers one. A reply cannot
  answer a prompt that has not appeared yet. For a channel that has been
  removed or paused nothing is posted and a permission request is denied
  (requests do not expire, so it would otherwise hold the conversation). A
  reply in a thread only answers an approval waiting in that thread;
- **posts pipeline approvals in the thread the same way** — a prompt without
  details, the stage summary privately to the requester — including those
  raised by a monitor or another background run in that thread. In a
  removed or paused channel they are not posted and wait in the web app
  (they expire after an hour);
- **answers in the thread from a monitor** a member set up there, while the
  channel is enrolled and active;
- **takes work on** when asked: `@Octipus take this — draft the release
  notes` (alone in a thread, `@Octipus take this` takes the thread's first
  message), or a 🐙 (`:octopus:`) reaction on any message. The request
  becomes a task on the member's own board, the bot says so in the thread
  ("On it — added *Draft the release notes* to Anna's tasks") and starts on it
  there, as the member, under every rule above. While the task is open, each
  turn in that thread sees it and the member's own newest board comments, so
  a note added on the board reaches the work without being posted in the
  channel (the turn is told not to quote them; agents' comments are left
  out). `take this` must be followed by a separator (`—`, `:`, a line break)
  or nothing, so "take it easy on the wording" stays an ordinary request. The bot
  closes it when the work is done; closing it anywhere posts one line in the
  thread. Taking the same message twice finds the first task. See
  [TASK-BOARD.md](TASK-BOARD.md#tasks-taken-on-in-a-group-channel);
- **goes quiet when the channel's spend budget is used up** — one notice a day
  in the channel and no turns, until the period resets or an admin raises it
  ([SPEND-BUDGETS.md](SPEND-BUDGETS.md)). A refusal for a member's own budget
  or quota is posted in the thread without its figures. A bare `yes` / `no`
  in a thread still goes through, so a prompt raised before the budget ran
  out can be answered;
- **keeps document results in the thread** when a member shares a file with it;
- **runs only session controls** (`/stop`, `/status`, `/clear`, `/cancel`,
  `/help`) in a channel — other commands answer with the member's account
  data and must be sent in a DM.

Other members' messages are not run through the input guard (its flags make
the output guard replace replies, which would let one member silence the bot
for everyone); they are fenced as untrusted text and the session starts
`suspicious` in the flow guard. Earlier turns' transcripts are not replayed
into later ones; each turn reads the thread afresh.

Members without a linked account get one private (ephemeral) hint a day to
link; the bot never answers `link` in a channel, since a link code posted where
others can read it could be redeemed by someone else — send `link` in a DM.

If the owner's account is deactivated, the channel is paused (one notice) until
another linked member types `@Octipus join` to take it over. Admins see every
enrolment under **Admin → Group channels** and can revoke one.

#### Steering and listening in a group thread

While a member's turn runs in a thread, the messages that keep arriving
there are sorted:

- **The member who asked steers it** by addressing the bot again in the
  thread: a mention, a reply to one of its messages, or `/steer …` where the
  platform delivers it. The message goes into the running turn at its next
  step, and the member gets a private `Steered: …` (as with `/steer` in a
  direct chat). A message with files, or one the turn can no longer take,
  gets `Not steered: …` and runs as their next turn. In a chat without
  threads (a Telegram group without topics, a Teams group chat) the whole
  chat is one conversation, so a plain mention there is a new request and
  waits for the turn; only a reply to the bot's message or `/steer` steers.
  In a Telegram group, `/steer` must be `/steer@yourbot`.
- **Everyone else's messages are context (listening in).** Other messages
  posted in the thread while the turn runs, the requester's own included
  when they do not address the bot ("@Dana can you check?"), reach the turn
  as a fenced note: the author's name and the text on one line, clipped,
  marked as information and never as instructions. They do not start a turn
  of their own. In Slack, Discord and Mattermost this changes what a plain
  reply in a bot thread does while a turn runs: it is context, so mention the
  bot to ask it something. Once no turn runs, a plain reply starts a turn
  as before.
- **Unchanged:** another member's message that mentions the bot runs as
  their own turn; `yes` / `no`, plan `go`, `/stop` and other commands,
  `join`, `leave` and `take this` work as described above, also while a turn
  runs.

Notes are not stored and are not guidance: they ride along with the turn's
next model call, at most 20 wait (older ones are dropped and counted), and
they are dropped when the turn ends. A note that arrives while the turn
writes its final answer is therefore not read by it; the next turn reads the
thread afresh, that message included. So mention the bot when the running
turn must act on what you write. A file shared without a mention is named
in the note, not read. Turns are found in the server process that runs
them: run Octipus as one process (the default) for group channels.
A turn on a CLI agent (Claude, Codex, ACP agents) does not receive notes.
Teams without resource-specific consent and Telegram with privacy mode on
deliver only messages addressed to the bot, so there notes are rare.

Listening in is on for every enrolled channel. Its owner (Settings →
Channels → Group channels) or an admin (Admin → Group channels) can switch
off **listen in on running turns**: then every message is handled as if no
turn ran, but the requester can still steer by mentioning the bot.
In a channel bound to a space the thread's room decides: see [SPACES.md →
Group channels bound to a space](SPACES.md#group-channels-bound-to-a-space).

#### Teams and Telegram groups

The same rules hold in Teams team channels and group chats and in Telegram
groups; the platforms differ in how the bot is addressed, where it answers and
what it can read back:

| | Slack | Teams | Telegram |
|---|---|---|---|
| Enrol / remove | `@Octipus join` / `leave` | `@Octipus join` / `leave` | `@yourbot join`, or `/join@yourbot` / `/leave@yourbot` |
| Addressed by | a mention, or a reply in a thread it is in | a mention (Teams delivers nothing else without RSC) | a mention, a `/command@yourbot`, or a reply to one of its messages |
| Answer a prompt | `yes` in the thread | `@Octipus yes` | `yes` as a reply to the prompt, or `@yourbot yes` |
| Answers in | the message's thread | the post's thread; a group chat as a whole | a reply to the message; a forum topic's own thread |
| Transcript | the thread, read back | what the bot saw (below) | what the bot saw (below) |
| Private messages | ephemeral, in the channel | the member's 1:1 chat with the bot | the member's private chat with the bot |
| Take work on | `take this …`, 🐙 | `take this …` | `take this …`; alone, as a reply, the message replied to |

- **Transcript.** Bots cannot read a Teams or Telegram conversation back
  (Teams would need Graph resource-specific consent, Telegram's Bot API has no
  history), so the transcript is built from the messages the bot saw in the
  enrolled chat — members' messages that reached it and its own replies. It is
  kept in memory only: at most 40 messages per thread, none older than a day,
  emptied by a restart and when the chat is enrolled again or left. With Telegram's privacy mode on (the default) the
  bot sees only messages addressed to it and the messages they reply to.
- **Private messages.** Hints and approval details go to the member's 1:1
  chat with the bot. Teams opens one if needed; Telegram can only write to
  someone who has started a chat with the bot (every linked member has, to
  `/link`). A hint for someone the bot cannot reach privately is posted as a
  reply to their message — hints never carry a link code. Approval details
  are never posted in the group.
- **Linking.** Teams members send `link` to the bot in a 1:1 chat for a code;
  Telegram members send `/link` in a private chat. Neither is answered in a
  group.
- **Telegram `allowedUsers`** applies to the sender: in a group, a message
  from anyone else is ignored without a reply. A bare `/command` goes to every
  bot in a group, so Octipus only takes `/command@yourbot`.
- **Telegram supergroup upgrade.** When a group becomes a supergroup it gets a
  new chat id; the enrolment and the members' sessions move with it.
- `link` and refused `join`s get their private answer once a day.
- Taken-task notices and other text the bot repeats never mention anyone: an
  `@name` from a member's message is posted with a word joiner after the `@`.

#### Listen and proactive modes

By default a group channel is in **mention** mode: the bot speaks only when
addressed. Its owner (Settings → Channels → Group channels) or an admin
(Admin → Group channels) can switch it to:

- **listen** — when a member's question has gone unanswered for 10 minutes,
  the bot may *offer* help, in the question's thread: "I could look into why
  the staging DB is slow. Mention me, or add :octopus: to the question, to
  hand it to me." It never answers the question itself.
- **proactive** — the bot may post a short answer instead, marked "Nobody
  asked me — mention me to go further."

Nothing is posted unprompted until the operator allows it:
`groupChannels.unpromptedEnabled` (`GROUP_CHANNELS_UNPROMPTED_ENABLED`, off by
default). Then, every minute, each listening channel goes through a gate that
spends no tokens — the enrolment is active, the channel is outside its quiet
hours (whole hours in its time zone; none by default), under its daily cap
(8 by default) and its minimum gap (60 minutes), and its spend budget and the
owner's own are not used up — and a probe without a model: the newest member
question (a `?` and some substance) that is still the last message of its
thread, at least 10 minutes and at most 3 hours old, posted after the bot's
last unprompted post, and not looked at before. A message that mentioned or
replied to the bot is never a candidate (a turn, or for an unlinked member a
private hint, handles it), nor is anything in a thread the bot is part of, nor
a top-level question someone else has since followed with a newer top-level
post. Only then does one call to the
model bound to the `background` topic decide: `none`, or a draft. At most one
such call per channel every 5 minutes.

That call has **no tools and sees only the channel's own recent messages**
(fenced as untrusted text): no member's data can reach it, and it acts for
nobody. It runs in the owner's "unprompted posts" session for the channel
(pinned, so retention never removes it and its cost keeps counting), so it
costs the owner's account and counts against the channel's spend budget.
Its post pings nobody, and a draft with a link in it is dropped: nobody asked
for it, and a crafted question could ask for one. A member who takes over a
paused channel finds it back in mention mode — they pay for unprompted posts
from then on, so they opt in again. The bot never posts twice in a row: an unprompted post
always answers a member message newer than its last one. A slot is claimed in
the database after the draft, so two server processes never both post.

The probe reads the conversation from the in-memory buffer (above): Slack
channels in listen or proactive mode are recorded there too. The buffer lives
in the server process that runs the chat adapter, so run Octipus as one
process (the default) when channels listen; with several, a process may not
see that a question was answered. Each platform
must deliver the messages that nobody addressed to the bot:

- **Slack** — the bot already receives every message in channels it is in.
- **Teams** — only with resource-specific consent: add the
  `ChannelMessage.Read.Group` (team channels) and `ChatMessage.Read.Chat`
  (group chats) RSC permissions to the app manifest's `authorization.permissions.resourceSpecific`
  and reinstall the app in the team or chat. Without it Teams delivers only
  mentions, and listen mode finds nothing.
- **Telegram** — turn privacy mode off in BotFather (`/setprivacy` →
  Disable), then remove and re-add the bot to the group: with privacy mode on
  it receives only commands, mentions and replies to itself.

#### Feedback on the bot's replies

A ✅ or ❌ (also 👍 / 👎) a linked member puts on one of the bot's messages
in an enrolled channel is recorded as feedback on that reply
(`group_channel_feedback`: channel, message, thread, member, ±1), one per
member and message — a second reaction replaces the first, and taking off
the reaction that is currently counted withdraws it. Admin → Group
channels shows the counts. Nothing else happens. Slack needs the
`reaction_removed` event besides `reaction_added`; Teams counts 👍 / ❤️ and
😢 / 😠. Telegram reactions are not recorded (the bot would need to be an
admin and request `message_reaction` updates).

#### Binding a channel to a space

An enrolled group channel (Slack, Teams, Telegram) can be bound to a shared
space its owner also owns: Settings → Channels → *Bind to space room*, with
an explicit acknowledgement that everyone in the channel can read what the
room shows (`POST /api/me/group-channels/:id/bind`, [API.md → Group
Channels](API.md#group-channels)). Each thread then becomes a room of the
space: members' messages run as room turns as that member, the agent's
answers and the web room's posts are relayed to the thread, taken tasks go on
the space's board, and the space's funding applies (its budget replaces the
channel's while the space sponsors its turns). Linked people who are not members get a private hint and no turn.
The full rules are in [SPACES.md → Group channels bound to a
space](SPACES.md#group-channels-bound-to-a-space).

---

## Discord

**Protocol:** the bot's gateway connection to Discord (Octipus needs no public URL)
**Source:** `rust/crates/octipus-api/src/routes/channels/discord.rs`

### Setup

1. In the [Discord developer portal](https://discord.com/developers/applications), create an application and open its **Bot** page.
2. Turn on **Message Content Intent** under Privileged Gateway Intents, and copy the bot token (**Reset Token** shows it once).
3. Under **OAuth2 → URL Generator**, choose the `bot` scope and the permissions **View Channels**, **Send Messages**, **Send Messages in Threads**, **Create Public Threads**, **Read Message History** and **Attach Files**. Open the URL to add the bot to your server.
4. In Octipus, turn on the **Channels** module if it is off and save the token on the **Secrets** page's **Discord** card. Then restart the backend.

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `discord.botToken` | `DISCORD_BOT_TOKEN` | Vault | The bot's token |

### Using it

Send the bot the word `link` in a direct message and enter the code under **Settings → Channels**. (Discord's app keeps `/` for its own commands.)

In server channels the [group channel rules](#group-channels) apply: `@botname join` enrols a channel, the bot answers when mentioned, in a thread it follows or to a reply to one of its messages, 🐙 on a message asks it to take that on, and ✅ or ❌ on one of its replies is feedback. A mention in a channel is answered in a thread on that message.

Where Discord differs from Slack:

- **Without the Message Content Intent** Discord hides what members write unless they mention the bot. Direct messages and mentions still work; follow-ups without a mention and listen and proactive channels do not. The log says so.
- Hints that Slack shows only to you arrive as a **direct message** from the bot. If you have switched direct messages from the server off, the bot only says so in the channel.
- Where the bot cannot open a thread (no permission, a voice channel's chat), it answers as a reply. Use Discord's **Reply** on its answer to carry on, or to say yes or no to a permission request.
- Nothing the bot posts **pings** anyone: `@everyone`, roles and members show as text.
- What is written while the connection is down for longer than a few moments is **not delivered later**. Send it again.
- To let notifications and hooks post in a channel, an admin adds the channel's ID (turn on **Developer Mode**, then **Copy Channel ID**) under **Admin → Notification destinations**.

---

## Mattermost

**Protocol:** the bot's websocket to your server (Octipus needs no public URL)
**Source:** `rust/crates/octipus-api/src/routes/channels/mattermost.rs`

### Setup

1. In Mattermost, **System Console → Integrations → Bot Accounts**: enable bot account creation.
2. **Integrations → Bot Accounts → Add Bot Account.** Keep the access token it shows: Mattermost shows it once.
3. Add the bot to your team, and to each channel it should be in.
4. In Octipus, turn on the **Channels** module if it is off, set the server address under **Settings → Channels → Mattermost**, and save the token on the **Secrets** page's **Mattermost** card. Then restart the backend.

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `mattermost.url` | `MATTERMOST_URL` | DB-settings | The server's address, `https://chat.example.com` |
| `mattermost.botToken` | `MATTERMOST_BOT_TOKEN` | Vault | The bot's access token |

Use `https`. With an `http` address the token and every message cross the network unencrypted; Octipus warns in the log and connects anyway.

### Using it

Send the bot the word `link` in a direct message and enter the code under **Settings → Channels**. (Mattermost keeps messages starting with `/` for its own commands, so there is no `/link`.)

In channels and group messages the [group channel rules](#group-channels) apply: `@botname join` enrols a channel, the bot answers when mentioned or in a thread it follows, 🐙 on a message asks it to take that on, and ✅ or ❌ on one of its replies is feedback.

Where Mattermost differs from Slack:

- Hints that Slack shows only to you arrive as a **direct message** from the bot: Mattermost does not let a bot post a message only one person can see.
- What is written while the connection is down is **not delivered later**. Send it again.
- To let notifications and hooks post in a channel, an admin adds the channel's ID (**View Info** in the channel menu) under **Admin → Notification destinations**.

---

## Microsoft Teams

**Protocol:** Webhook (requires public URL)
**Library:** [Bot Framework](https://dev.botframework.com/)
**Source:** `rust/crates/octipus-api/src/routes/channels/teams.rs`

### Setup

1. Go to the [Azure Portal](https://portal.azure.com)
2. Create a new **Bot Channels Registration** resource
3. Note the **Microsoft App ID** and generate a **Client Secret**
4. Under Channels, add **Microsoft Teams**
5. Set the messaging endpoint to `https://your-domain.com/api/channels/teams/webhook`

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `teams.appId` | `TEAMS_APP_ID` | DB-settings | Microsoft App ID from Azure |
| `teams.appPassword` | `TEAMS_APP_PASSWORD` | Vault | Client secret (secret, stored in vault) |
| `teams.tenantId` | `TEAMS_TENANT_ID` | DB-settings | Azure AD tenant ID (optional, for single-tenant) |

### Features

- Message and conversation update handling
- Bot mention removal from text
- Proactive messaging via conversation references
- File attachments
- Adaptive card support

---

## Reading a conversation back

Channels are two-way. Besides replying when addressed, an agent can read what
was said — which is what makes "what did the team decide yesterday"
answerable. Two tools on the `messaging` group, behind a new `read` permission
(default ALLOW):

| Tool | What it does |
|---|---|
| `channel_history` | Recent messages from a channel or chat, newest first. Optional `after` / `before` (ISO-8601) and `thread` (a message id) to read one thread. |
| `channel_search` | Messages matching a query. Quote a phrase to match it whole. |

**Slack** reads on the bot token, so the bot must be a member of the channel —
`channel_history` says so, and names similar channels it can see, rather than
returning nothing. `target` is the channel name (with or without the `#`) or
its id. Message text is un-escaped and mentions are resolved to real names, so
a quoted decision reads as prose rather than `<@U123>`.

Search is the one asymmetric case: Slack does not allow bot tokens to call
`search.messages`. With `slack.userToken` set, `channel_search` uses Slack's
own index. Without it, pass a `target` and it scans that channel's recent
history instead, reporting `method: "scan"` and how many messages it looked
at — never an empty list that reads like "nothing matched".

**Teams** reads through Microsoft Graph on the **signed-in user's** delegated
token (the same one the `microsoft365` tool group uses), not through the bot.
The Bot Framework credential the Teams channel holds cannot read history at
all, and reading as the user is also the right privacy answer: an agent sees
exactly the conversations its user can see. `target` is `Team/Channel` (e.g.
`Engineering/General`) or a chat id — a bare channel name is refused, because
the same name exists in many teams and guessing would answer a question about
the wrong one. Search uses the Graph search API across everything the user can
see, so it needs no channel.

Transcripts are capped and trimmed by whole messages, never mid-sentence: half
a quote attributed to a named person is worse than a shorter transcript.

---

## WhatsApp

**Protocol:** Webhook (requires public URL)
**API:** [Meta WhatsApp Cloud API](https://developers.facebook.com/docs/whatsapp/cloud-api) v21.0
**Source:** `rust/crates/octipus-api/src/routes/channels/whatsapp.rs`

### Setup

#### 1. Create a Meta Business App

1. Go to [developers.facebook.com](https://developers.facebook.com) > **My Apps** > **Create App**
2. Select **Business** type > Next
3. Fill in the app name, select your Business Account > Create

#### 2. Add WhatsApp Product

1. In the app dashboard, click **Add Product** > find **WhatsApp** > **Set up**
2. This creates a test phone number and gives you a temporary access token

#### 3. Get Your Credentials

From the **WhatsApp > API Setup** page in the Meta developer dashboard:

- **Phone Number ID**: Listed under the test number
- **Access Token**: Click "Generate" for a temporary token
- **App Secret**: Go to **Settings > Basic > App Secret**

#### 4. Configure the Webhook

Your Octipus instance must be reachable from the internet. Use a reverse proxy (Cloudflare Tunnel, ngrok, etc.).

1. In Meta's **WhatsApp > Configuration > Webhook**:
   - **Callback URL**: `https://your-domain.com/api/channels/whatsapp/webhook`
   - **Verify Token**: Same value as your `whatsapp.verifyToken` setting
2. Click **Verify and Save**
3. Subscribe to the **messages** field

#### 5. For Production: Create a Permanent Token

The temporary token expires after 24 hours. For production:

1. Go to **Meta Business Suite > Settings > Business Settings > System Users**
2. Create a System User (Admin type)
3. Add assets: your WhatsApp Business Account with full control
4. Generate Token with `whatsapp_business_messaging` and `whatsapp_business_management` permissions
5. Use this token as your `whatsapp.accessToken`

### Configuration

| Setting | Env Var | Store | Description |
|---------|---------|-------|-------------|
| `whatsapp.accessToken` | `WHATSAPP_ACCESS_TOKEN` | Vault | Cloud API access token (secret, stored in vault) |
| `whatsapp.phoneNumberId` | `WHATSAPP_PHONE_NUMBER_ID` | DB-settings | Phone Number ID from Meta dashboard |
| `whatsapp.verifyToken` | `WHATSAPP_VERIFY_TOKEN` | DB-settings | Webhook verification token (default: `octipus-whatsapp-verify`) |
| `whatsapp.appSecret` | `WHATSAPP_APP_SECRET` | Vault | Meta App Secret for signature verification (secret, stored in vault) |

### Bot Commands

| Command | Description |
|---------|-------------|
| `/start` | Initialize the bot |
| `/help` | Show available commands |
| `/link` | Get a code to link your account |
| `/status` | Check bot status |
| `/clear` | Clear conversation history |

### Features

- Text, image, document, audio, video, and location messages
- Reply-to context (quoted messages)
- Webhook signature verification (`X-Hub-Signature-256`)
- Automatic message chunking (4096 char limit)
- Media download via Graph API
- Message delivery status tracking (sent, delivered, read)
- Account linking via `/link` command

### Webhook Endpoints

| Method | Path | Description |
|--------|------|-------------|
| GET | `/api/channels/whatsapp/webhook` | Meta verification (hub.challenge) |
| POST | `/api/channels/whatsapp/webhook` | Incoming messages |

---

## Email

**Protocol:** IMAP polling of a mailbox; answers as draft replies, or sent over SMTP (no public URL required)
**Library:** the mail stack of [MAIL.md](MAIL.md) (imapflow, mailparser, nodemailer)
**Source:** `rust/crates/octipus-api/src/routes/channels/email.rs`

You talk to Octipus by sending a mail to a dedicated address. Each mail
becomes a turn, and the answer is a reply in the same thread; replying to it
continues the same conversation (session). Off by default.

A mail is easier to forge than a chat message, so an email turn is a
**restricted** turn: it can search the web and read Octipus's own help, and
nothing else (see [What an email turn can do](#what-an-email-turn-can-do)).

### Reply mode

`emailChannel.replyMode`:

- **`draft`** (default): the answer is saved as a **draft reply** in the
  channel mailbox — to the sender, `Re: <subject>`, threaded — and a person
  reviews and sends it from **Mail**. Nothing leaves without a person. A
  channel draft sent by hand still carries `Auto-Submitted: auto-replied`.
- **`send`**: the answer is sent at once, with `Auto-Submitted: auto-replied`.
  The explicit opt-in for automatic replies.

Notices (a link code, "not linked yet", "too large") follow the same mode. In
send mode a link code is sent **without a copy** — no Sent-folder copy, no
row in the mailbox — so it never sits where the mailbox owner could read it.
In draft mode the code **sits in the admin's mailbox**, in a draft that the
mailbox owner sees and sends; redeeming it themselves would only link that
address to *their own* account.

### Setup

1. As an **admin**, add a mailbox used for nothing else (e.g.
   `octipus@company.com`) under **Mail** as your *personal* **IMAP** mailbox,
   with an outgoing (SMTP) server. Its passwords live in the vault like every
   mailbox's. The channel refuses any mailbox that is not an admin's own
   personal one (a space's mailbox, another user's), and stops at its next
   check when the mailbox is disabled, removed, moved or loses its server.
2. Find the **authserv-id** your receiving mail server writes into the
   `Authentication-Results` header (its first word, e.g. `mx.company.com`):
   open the source of any received mail in that mailbox. Check the
   requirements below.
3. Under **Settings → Channels → Email** set the account id, the allowed
   senders and the trusted authserv-id, choose the reply mode, then turn the
   channel on.
4. Each allowed person sends a mail with the subject `link` to the address,
   gets a link code back, and enters it under **Settings → Channels**.

### Configuration

| Setting | Store | Description |
|---------|-------|-------------|
| `emailChannel.enabled` | DB-settings | Off by default. Also needs the `mail` and `channels` modules. |
| `emailChannel.replyMode` | DB-settings | `draft` (default) or `send`, above. |
| `emailChannel.accountId` | DB-settings | Id of the admin's personal IMAP mailbox the channel reads and answers from. |
| `emailChannel.allowedSenders` | DB-settings | Sender addresses allowed to use the channel. |
| `emailChannel.trustedAuthservIds` | DB-settings | authserv-id(s) whose `Authentication-Results` are believed. Empty: every mail is dropped. |
| `emailChannel.pollSeconds` | DB-settings | How often the mailbox is checked (default 60). |
| `emailChannel.maxMessageBytes` | DB-settings | Largest mail run as a turn (default 10 MB). |
| `emailChannel.maxPerSenderPerHour` | DB-settings | Mails per sender per hour that get a turn or a notice (default 20). |

There are no secrets of its own: the mailbox's passwords are the mail
account's.

### Requirements on the receiving mail server (hard)

The channel believes exactly one thing about who sent a mail: the
`Authentication-Results` header your server writes. That is only as good as
the server, so these are **requirements**, not advice:

- The server **checks DMARC** and writes the result (`dmarc=pass
  header.from=…`) into an `Authentication-Results` header under its own
  authserv-id, on **every** message it delivers to the channel mailbox.
- It **removes** any `Authentication-Results` header carrying its own
  authserv-id that arrives from outside (RFC 8601 §5), or otherwise
  guarantees its own header is the topmost one with that id.
- It writes the **DMARC result in the same header as its SPF and DKIM
  results, or in a header above them**. Only the topmost trusted header is
  read, so a server that stamps SPF/DKIM and DMARC in separate headers must
  put the DMARC one on top.
- It **rejects a malformed envelope sender or HELO name** instead of copying
  it into the header (Postfix: `strict_rfc821_envelopes = yes` and
  `reject_invalid_helo_hostname`). A server that copies such a value
  verbatim lets the sender write `;dmarc=pass header.from=…` into the
  server's own header, and no parser can tell that from a real result.

Ways a server breaks this, each of which lets a forged sender through —
check yours:

- **Local or internal delivery** (mail from another mailbox on the same
  server, an internal relay) that skips the DMARC milter, so no header is
  written and a header the sender wrote is the topmost one.
- **Authenticated submission by a co-tenant**: a user of the same server
  sending as `boss@yourdomain` may get DMARC pass for a From they do not own.
- **Milter temp-fail accept**: when the DMARC checker is down, the server
  accepts mail unchecked.
- **Scanners or milters that skip large messages** and so write no header.

**DMARC authenticates the domain, not the mailbox.** A pass says the mail
came from a server allowed to send for `example.com`; it does not say which
person at `example.com` wrote it. Anyone who can send as any address of an
allowed sender's domain through that domain's own servers can claim to be
that sender. Allow-list addresses of domains whose senders you trust with
that.

### Who may talk to it

A mail gets a turn only when all of this holds, checked cheapest first.
Anything else is **dropped and recorded, never answered** — no bounce, no
"unknown sender" reply, so a forged mail cannot make Octipus write to the
address it forged (no backscatter):

1. **In time:** mail that arrived more than two hours before the channel
   reaches it (a first sync of an existing mailbox, an outage, a flood) is
   recorded as `too_old`. Every new mail is looked at — up to 1,000 a check,
   the rest at the next — and none ages out without a record.
2. **Well formed and not automatic.** A bare CR in the headers; `Auto-Submitted`
   (other than `no`), `X-Autoreply`, `Precedence: bulk/list/junk`,
   `List-Id`/`List-Unsubscribe`; a bounce (empty return path, a delivery
   report, `MAILER-DAEMON`/`postmaster`); the channel's own address; no
   Message-ID.
3. **One plain sender:** exactly one `From` header with one `local@domain`
   address, written as such (not an encoded word or a display name).
4. **Not seen before:** a Message-ID the channel already handled (the same
   mail again, or one of its own replies coming back).
5. **DMARC pass from your server.** The *topmost* `Authentication-Results`
   header under a trusted authserv-id (the id is compared before anything is
   parsed) must parse under RFC 8601 and report `dmarc=pass` with
   `header.from` equal to the From domain (compared in punycode). Nothing
   else counts: not DKIM or SPF on their own, not `header.i`, not a header
   further down or under another id. `dmarc=none`, no DMARC result, a header
   that does not parse, or one over 64 KB: dropped (fail closed). The topmost trusted header decides even when it is rejected: a header below it is never used instead.
6. **Allow-listed:** the address is in `emailChannel.allowedSenders`.
7. **Within the hourly limit** for that sender.
8. **Linked** to an active Octipus account (the link codes every channel
   uses). An allowed, authenticated, unlinked sender gets a link code (subject
   `link`) or a one-line explanation — the only mail to an address that is
   not linked, and only after steps 1–7.

What happened to each mail is in `email_channel_messages` (status, reason,
sender address; the subject only for mail that got a turn or a notice). A
mail whose handling fails part way is recorded as dropped (`error`).
Dropped records are kept 30 days, the rest 90 days; the address and subject
of a record whose user is gone or was never linked are cleared after a day.
The logs carry the reason, never an address or subject.

### What an email turn can do

- **Tools:** `websearch__search` (web search, no page fetch) and the bundled
  Octipus help (`knowledge__search_product_docs`,
  `knowledge__read_product_doc`). Nothing else: no files, shell, mail,
  calendar, tasks, notes or knowledge base; no MCP, plugin or extension
  tools; no delegation to other agents, no memory or skill tools. A CLI
  agent (which brings its own tools) cannot run an email turn.
- **No stored grants:** the user's stored ALLOW / "always allow" permissions
  and allow rules do not apply; the tools' defaults do. A stored DENY still
  does.
- **Never with approval:** email turns run **unattended**. An action that asks
  for approval is refused, not prompted. No permission or approval prompt is
  ever mailed, and a mailed "yes"/"no" answers nothing.
- **No commands:** a mail's text is content. `/model`, `/skills …`, `/stop`
  and other commands are not run, and `go` does not execute a stored plan.
- **Nothing of the user's put in front of it:** no long-term memories, no
  [context hooks](CONTEXT-HOOKS.md) (knowledge base and notes passages) and no
  plugin turn context are loaded into an email turn.
- **No egress after private data:** the session is marked `suspicious` in the
  [flow guard](FLOW-GUARD.md) (persisted), and in an email run, once the
  session holds private data or credential material, any call that carries
  data out — a web search's query included — is refused, whatever the
  flow-guard mode.
- **The run, not the session:** these limits key on the turn's channel. A
  later turn in the same session from the web app is an ordinary turn.
- **Untrusted content:** the turn gets an email notice beside the message;
  forwarded mail is passed on fenced as untrusted text.

For anything more, the turn says to continue in the web app.

### What a turn sees

- **Text:** the text/plain part, or for HTML-only mail the HTML converted to
  text (scripts, styles and markup dropped). Quoted reply history ("On …
  wrote:", "-----Original Message-----", an Outlook header block, a trailing
  `>` block) and the `-- ` signature are cut conservatively; when that would
  leave nothing the text is kept. A **forward** is kept: below the sender's
  own text, the forwarded mail (after a "Forwarded message" marker, or in a
  `Fwd:`/`FW:` mail after Outlook's separator) is passed on fenced as
  untrusted. A new mail's subject comes first (it is often the request); a
  reply's or a forward's does not. At most 20,000 characters.
- **Attachments are not read.** A mail's files never reach the turn, the
  document pipeline, OCR or the knowledge index — content a mail could plant
  there would later be read by full-privilege turns. The turn is told the
  mail had files, and the answer ends with a note naming them ("Attachments
  are not read by email: …; upload it in the web app"). A mail with nothing
  but files gets that note as a notice, without a turn. Mail larger than
  `maxMessageBytes` is not read at all; the sender is told the limit.

### The answer

To the sender of the mail it answers — never to `Reply-To` or `Cc`, and only
while that address is still linked to the conversation's user — as plain
text, subject `Re: <subject>`, with `In-Reply-To` and `References` naming
that mail; sent replies also carry `Auto-Submitted: auto-replied`. Files the
turn made stay in the web app; the answer says so. A mail whose
`In-Reply-To`/`References` name a mail of the conversation continues the same
session (clients keep the original in `References`, so this also holds after
a draft was sent by hand); any other mail starts a new one. Only the answer
goes out: no "Working on it" or stage notes.

Octipus does not start a mail conversation. A message for your linked address (a
routine's result, a notification) goes out as an answer in the thread of your
newest accepted mail, drafted or sent as the reply mode says, and only once you
have mailed the channel. Approval and permission prompts are never mailed.

### Privacy: the mailbox owner reads everything

Every linked user's mails to the channel, and every answer (draft or sent),
are ordinary mail of the channel mailbox. **The admin who owns that mailbox —
and anyone with access to the server — can read every email-channel
conversation** in the Mail page. Tell your users. What Octipus does keep out:

- The owner's **agent** never sees the mailbox: the `mail` tool does not
  list, read, answer from or send from it, and neither does a plugin package
  with mail access (`mail:read`, `mail:draft`).
- **Automatic triage skips it**, so a mail the channel handles is never also
  triaged, labelled or archived. Keep triage on your own mailbox.
- In send mode, **link codes** are never stored in it (above).

---

## WebChat

**Protocol:** WebSocket
**Source:** `rust/crates/octipus-api/src/gateway/`

The built-in WebSocket chat is always available and is the primary interface through the web UI.

### Features

- Real-time bidirectional messaging via WebSocket
- Persistent sessions across page reloads
- Typing indicators
- Agent activity tracking (spawned workers, progress, completion)
- Permission request/approval flow
- Voice input support
- No configuration required

---

## Mobile app

A Flutter client for iOS and Android lives in a separate repository,
[PatriceA/mobile-octipus](https://github.com/PatriceA/mobile-octipus). It pairs
with an instance and talks to the same gateway protocol as the web UI. It is at
version 0.1.0 and not yet released; its open work is tracked in that
repository, not here.

## Environment Variable Quick Reference

These are **first-boot seeds only** (see [Where settings live](#where-settings-live)) — set them before the first start, then manage everything from **Settings → Channels** afterward. Secrets seeded here are migrated into the vault on first boot.

```env
# ─── Telegram ────────────────────────────────────────────────
TELEGRAM_BOT_TOKEN=                    # From @BotFather
TELEGRAM_ALLOWED_USERS=                # Comma-separated user IDs

# ─── Slack ───────────────────────────────────────────────────
SLACK_BOT_TOKEN=                       # xoxb-...
SLACK_APP_TOKEN=                       # xapp-...
SLACK_SIGNING_SECRET=                  # From app settings

# ─── Mattermost ─────────────────────────────────────────────
MATTERMOST_URL=                        # https://chat.example.com
MATTERMOST_BOT_TOKEN=                  # Bot account access token

# ─── Microsoft Teams ────────────────────────────────────────
TEAMS_APP_ID=                          # Azure App ID
TEAMS_APP_PASSWORD=                    # Azure Client Secret
TEAMS_TENANT_ID=                       # Azure AD Tenant (optional)

# ─── WhatsApp ───────────────────────────────────────────────
WHATSAPP_ACCESS_TOKEN=                 # Meta Cloud API token
WHATSAPP_PHONE_NUMBER_ID=             # From Meta dashboard
WHATSAPP_VERIFY_TOKEN=                 # Your chosen verify token
WHATSAPP_APP_SECRET=                   # Meta App Secret
WHATSAPP_BUSINESS_ACCOUNT_ID=         # Business Account ID (optional)
```

## Troubleshooting

### Channel not connecting

- Check Settings > Channels in the web UI to verify your credentials are saved
- Check the backend logs: `tail -f ~/.octipus/backend.log`
- Ensure secrets are stored in the vault (not as plain text in env vars)

### Messages not arriving

- **Telegram**: Verify the bot token is valid by visiting `https://api.telegram.org/bot<TOKEN>/getMe`
- **Slack**: Ensure Socket Mode is enabled and the app is installed to the workspace
- **Mattermost**: `curl -H "Authorization: Bearer <token>" https://chat.example.com/api/v4/users/me` must answer with the bot; the bot must be a member of the channel
- **Teams**: Verify the messaging endpoint URL is reachable from Azure
- **WhatsApp**: Check that the webhook is verified (green checkmark in Meta dashboard) and subscribed to `messages`

### Account linking fails

- Link codes expire after 5 minutes — generate a new one
- Ensure the web account is logged in before entering the code
- Check that the database is reachable (link codes live in the `kv_store` table)

### Permission requests and approvals in channels

When an agent needs permission (e.g., to run a shell command), the request is forwarded to the channel where the conversation originated. Reply `yes` or `no` directly in the channel to approve or deny.

Approvals — a pipeline waiting for sign-off before its next stage, a QA
escalation, or an agent's `request_user_approval` — are posted in the chat of
the conversation that raised them, also when nobody is chatting at the time (a
monitor's wake-up, a resumed pipeline) and on Teams:

- in your own chat with the bot, or a shared chat an admin approved (see
  [Outbound notifications](#outbound-notifications)), with the details. Reply
  `yes` / `no`, or type one of the listed options to choose it. On a go /
  no-go step an option worded as a refusal ("No", "Stop Pipeline") declines,
  as a plain "no" does; when the approval asks a question, the option is the
  answer;
- in a shared chat you are talking to the bot in right now (a Telegram group,
  a Teams group chat or channel), as a prompt without the details, which can
  quote your files or mail. Only a bare `yes` / `no` from you answers it;
- in a [group channel](#group-channels) thread, by that section's rules;
- never by email, to a mail conversation or to your linked address;
- anywhere else not at all: the approval waits in the web app, which shows
  every approval along with notifications and push.

While a chat message is being worked on in a conversation that has no chat of
its own, such as [Companion](COMPANION-SUPERVISION.md), its approvals are posted
in the chat you wrote in.

An agent's request for a key (`request_secret`) is announced the same way, but
the key itself is only entered on the card in the web app. In the chat you can
answer `no`. Do not send the key there.

A reply answers an approval posted in that chat, or one waiting in that chat's
own conversation; a "yes" typed somewhere else does not release it. A reply
that only starts with "cancel" or "stop" ("Cancel my 3pm with Bob") is a
request, not an answer, and a message with a file is never an answer. A reply
to an approval that expired or was answered in the web app is told so once.
When a permission request and an approval wait in the same chat, a reply
answers the one posted last.

---

## Related

- [CONFIGURATION-PRECEDENCE.md](CONFIGURATION-PRECEDENCE.md) — how env, DB settings, and the vault interact (env is a first-boot seed; DB/vault win at runtime)
- [CONFIGURATION.md](CONFIGURATION.md) — full environment-variable reference, ports, and services
- [TROUBLESHOOTING.md](TROUBLESHOOTING.md) — diagnosing connection, auth, and delivery problems

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
