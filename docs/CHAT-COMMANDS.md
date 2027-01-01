# Chat Commands

Use slash commands to control your terminal chat and manage the current session.

## Available commands

The terminal client sends session commands through the [Rust gateway command handler](../rust/crates/octipus-api/src/gateway/handlers/commands.rs). Enter `/help` in the terminal client to see its command list. Enter `/history` to review the current session, or `/clear` to reset its chat context.

The root chat command handler serves `/help` and reports the status of `/cancel`. The help list also includes names the handler currently reports as unavailable. For provider tests and model scoring, open [Evaluations](EVALUATIONS.md).

### Persona

Persona controls (name, tone, narration, self-facts, presets) are accessible via the **web UI** at `/persona`, or via the `/persona` gateway command in the TUI (see [TUI / Gateway Commands](#tui--gateway-commands-additional) — not available from web/channel clients). Once set, your chosen persona applies across all channels.

**Available persona controls** (in the `/persona` page or via the `/persona` gateway command):

| Control | Options | Description |
|---------|---------|-------------|
| Name | Text | Rename the root agent (default: `Octipus`) |
| Tone | `dry`, `playful`, `neutral`, `professional`, `terse`, `verbose` | Personality of the root agent's responses |
| Narration | `off`, `minimal`, `chatty` | Volume of live swarm narration during agent execution |
| Facts | Free-form text | Add custom self-facts ("always use bullets"; persists across sessions) |
| Preset | Dropdown | Switch preset persona (keeps custom name) |
| Arm voice | `/persona arm <role> <preset\|off>` | Give ONE specialist arm a different voice from the host (see below) |
| Reset | Button | Restore Octipus default |

Six presets ship by default: `octopus` (default, dry octopus-machine), `terse-engineer`, `mentor`, `nautilus` (maritime), `concierge`, `verbose-academic`. Each is a YAML file under `personas/` you can edit or copy as a new preset.

**Per-arm voices.** The persona above is the root agent's. A single arm can
speak differently — a blunt `review` under a playful host — by binding a preset
to it:

```
/persona arm review terse-engineer   # review now speaks as terse-engineer
/persona arms                        # list every arm that has its own voice
/persona arm review off              # back to no persona for that arm
```

Shadowing is opt-in per arm, and an unbound arm carries no persona block at all
— which is what every specialist did before this existed, and why turning it on
for one arm costs nothing anywhere else. The preset supplies the voice; your
chosen name, pronouns and self-facts carry over, because an arm is the same
assistant speaking differently, not a second assistant you never named. The
root agent itself is set with `/persona use`, not `/persona arm`.

Full spec in [`docs/plans/ux-personality-revamp.md`](plans/ux-personality-revamp.md).

### Ask a side question (web)

`/btw <question>` asks something on the side, also while a turn runs. One model
call without tools answers it from the conversation so far. The answer appears in
a card above the composer. Neither the question nor the answer is saved or enters
the conversation, and a reload or **Close side question** drops the card.

It uses the model of the general lane (a local one where the conversation's
protection level needs it), not the chat's selected model, and its cost is
recorded. It takes no files, and is not available in a shared space. A second
`/btw` replaces the card.

### Turn a chat into other work (web)

Open **Session tools → Turn into…** to carry a conversation on as something
else. Your first message is filled in as the request; edit it if the work has
changed since.

| Turn into | What happens |
|---|---|
| To-do | A to-do with the request, the chat's last answer (shortened to fit) and a link to the chat in its notes. In a space, its members can read those notes. |
| Goal | A [Companion goal](COMPANION-SUPERVISION.md) with your outcome and the points that show it is done. The chat is linked as the goal's work. |
| Pipeline | A message in the same chat asks Octipus to start the template you pick. The usual permission questions follow. |

Goals and pipelines are offered in your personal workspace only. *Pipeline* is not
offered when every model the chat may use is [too small](SMALL-MODELS.md) to run one.

### TUI / Gateway Commands (Additional)

These commands are available in the TUI and gateway clients (not web/channel clients).

| Command | Aliases | Description |
|---------|---------|-------------|
| `/work-plan` | — | Show the visible plan, evidence, and feedback |
| `/plan-feedback <change>` | — | Save feedback on the current plan |
| `/abort` | `/stop`, `/cancel` | Stop running agents (gateway version; `/stop` is root agent version). Every running agent of yours, in every session and workspace |
| `/status` | `/s` | Show session status and your agents in every workspace (gateway version) |
| `/cost` | — | Show cumulative token usage and cost |
| `/compact` | — | Compact session context (summarize old messages); optional: `/compact <focus instructions>` |
| `/clear` | `/cls`, `/reset` | Reset root agent context and clear TUI display |
| `/diff` | — | Show `git diff --stat` for workspace changes |
| `/changes` | — | Review git changes in the workspace — `/changes` for the list, `/changes <path>` for a file diff |
| `/help` | `/h`, `/?` | List available commands |
| `/persona` | — | Configure the root agent persona — name, tone, narration, free-form facts |
| `/version` | `/v` | Show Octipus version and build info |

### Terminal chat only

Handled by `octi tui` itself ([guide](guides/tui.md#chat-shortcuts-and-commands)):

| Command | Description |
|---------|-------------|
| `/resume [n\|id]` | Alone: a session picker. With a number or id: reopen that session |
| `/edit` | Pick one of your messages, change it in the composer and send it in its place; everything after it leaves the chat |
| `/retry` | Answer your last message again, in place of the last answer |
| `/branch` | Pick a message; a new chat with the conversation up to it opens |
| `/skills` (alone) | A skill picker, then how the skill is used (Automatic, Always, This session); `always --workspace` is for the chats of this workspace; with arguments it is the gateway command above |
| `/theme [auto\|dark\|light\|high-contrast]` | Switch the theme and save it in `~/.octipus/tui.json`; alone, a picker |
| `/find <words>` | Find messages in all your chats; Enter opens the chat at the message |
| `/followup [steer\|queue]` | What Enter does while a turn runs, saved in `~/.octipus/tui.json` (Alt+Enter does the other); alone, a picker |
| `/search` | Search the transcript (also `Ctrl+F`) |
| `/copy [last\|transcript\|code]`, `/export [path]`, `/scrollback` | Take the conversation out (`code`: the latest reply's last code block, also `Alt+C`) |

`Esc` stops the running turn of this chat's session only — never `/abort`'s every agent of yours: its root agent (`agent.stop`), or, before the root is known, the session (`session.stop`). Messages typed while a turn runs, or while the connection is down, wait above the composer and are sent when it ends (or the connection is back).

### Channel-Specific

| Command | Where | Description |
|---------|-------|-------------|
| `/start` | Telegram, WhatsApp | Initialize bot connection |
| `/link` | Telegram, Slack, WhatsApp (in Discord and Mattermost: `link`) | Get a 6-character code to link your channel account to your web account |

---

## Role delegation

The root agent handles the conversation and may delegate focused work to a
specialist role with `spawn_child`. Role selection happens per delegated task;
there is no user-facing `/expert` or `/experts` command and no persistent expert
catalog to switch between. Use `/persona` for the root agent's voice and
`/skills` for session skill selection.

---

## Permission Prompts

When an agent needs to use a tool that requires approval, you'll see a permission prompt:

**Telegram/Slack/WhatsApp:**
```
🔒 Permission required: the agent wants to use "shell".
Command: docker compose up -d
Reply "yes" to allow or "no" to deny.
```

**TUI:**
```
⚠ Permission: shell → docker compose up -d  (y/n)
```

Type `yes`/`y` to approve or `no`/`n` to deny. If denied, the agent is stopped and the root agent asks what to do next.

---

## Channel Feedback (Emoji Reactions)

On external channels (Telegram, Slack, WhatsApp), Octipus provides real-time emoji reactions on your message:

| Phase | Emoji | Meaning |
|-------|-------|---------|
| Received | 👀 | Message received |
| Working | 💻🔍✍️⏰🔒🐳🎨📊🧪🧠 | Role-specific (coding, research, etc.) |
| Tool use | 📖💻🔍🐳💬⏰🔌🔧 | Tool-specific during execution |
| Permission | ⏳ | Waiting for user approval |
| Soft stall | 😐 | 15s without progress |
| Hard stall | 😬 | 45s without progress |
| Done | ✅ | Success |
| Failed | ❌ | Error |

A typing indicator is also sent while the agent works (refreshes every 4 seconds on Telegram).

---

## Links that fill in a message

A link can open a new web chat with a text already in the message field:

```text
https://<your-octipus>/chat?new=1&prompt=Plan%20my%20week
https://<your-octipus>/chat?new=1&skill=weekly-review&prompt=For%20this%20week
octipus://new?prompt=Plan%20my%20week&role=researcher
```

- `skill` and `role` add a line asking for that skill or role. `workspace` (its
  id) opens the chat there.
- `octipus://new?…` takes the same names and opens in the
  [desktop app](DESKTOP.md#links). It can only open a new chat.
- Nothing is sent. The text waits in the message field, with a note that it came
  from a link.
- Hidden characters, such as zero-width and direction marks, are removed, and
  the note says how many.
- A text you already typed stays; the link's text is added below it. Texts over
  8,000 characters are cut, and the note says so.

**Try skill** on the Skills page uses such a link. A `SKILL.md` can declare
what it writes:

```yaml
---
name: weekly-review
description: Plan the week from the open to-dos.
example-prompt: Review my week and pick three things for the next one.
---
```

---

## Troubleshooting

### Command not recognized
- Ensure you include the `/` prefix (e.g., `/help` not `help`)
- Commands are case-insensitive for the command name, case-sensitive for arguments
- Unknown commands return an error message listing available commands

### `/clear` didn't help
- `/clear` resets session context including active plans
- In TUI, `/clear` also clears the terminal screen and scrollback
- For a completely fresh start, create a new session in the web UI

See [Visible work plans](WORK-PLANS.md) for progress and feedback in the web workspace and TUI.

**Last updated 2026-12-27.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
