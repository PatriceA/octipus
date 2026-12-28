# Context inspector

In web chat, **Session tools → Context** shows what the selected
agent's latest measured request was made of: how much of the model's context window it
used, which part took how much, and — for the latest turn — the text the model
actually read.

## What it shows

- **Fill.** Estimated tokens of the latest request against the model's context
  window (`~64.8k of 200k · 32% full`). When the model registry does not know
  the window, the bar shows each part's share of the request instead and says so.
- **Model.** Next to the agent's role, with "(set in the workspace setup)" when the
  [workspace](MODEL-ROUTING.md#models-of-a-workspace) chose it.
- **Where context starts to go.** Lines on the bar mark where a worker starts
  cutting older tool outputs (half the window) and summarising older history
  (100k tokens or 80% of the window, whichever comes first), from
  the model context limits, the same numbers the
  worker uses. On a 200k window both fall at 100k and show as one line. A line
  the request has passed is marked *passed*.
- **Categories.** Every part of the request is in one of nine fixed categories,
  each with its own colour:

  | Category | What is in it |
  | --- | --- |
  | Guardrails & formatting | Security preamble, output formatting, vault guidance, a security alert when the input guard flagged the message |
  | Role & persona | The role prompt (`general` for the root, or the Companion supervisor prompt), your persona, and the interactive-answers section when the turn offers them |
  | Delegation | The delegation policy and, on the full tier, the delegation guide |
  | Workspace | Dev-mode project (with the first 500 characters of `AGENTS.md`), the repo map, the workspace folder listing, a shared-space notice |
  | Tool definitions | The JSON schema of every tool advertised to the model (largest ten listed, the rest folded), the MCP servers section, tool groups left out for a small model |
  | Skills | Skills selected for the session |
  | Turn context | Date and time, long-term memory, each context hook, shared-space and group context, attachments, per-turn directives (topic hint, output directive, plan mode) |
  | Conversation | The checkpoint summary, earlier messages, assistant replies with their tool calls, tool results (with the largest one named), and your new message |
  | Other | Any prompt text that was not tagged with a category. It is shown, not hidden, so nothing goes unaccounted for |

- **Caps.** A section cut to fit its budget is marked *at cap* or *truncated*,
  with the cap: the repo map (`REPO_SUITE_TOKEN_BUDGET`), `AGENTS.md` in dev mode
  (500 characters).
- **Where it sits.** Each section says whether it is part of the *cached prefix*
  (the same every turn until something in it changes), *sent every request*
  (tool schemas), *this turn* (rebuilt for each message) or *history*.
- **Text.** *Read* opens the text of a section as the model received it.
- **Provider count.** The input tokens the provider reported for the same
  request (from `cost_log`), and how many of them came from its prompt cache.
- **Growth by turn.** Request size for the last 40 measured turns, split into
  prefix + tools, this turn and history, so a compaction shows as a drop.
- **Compact conversation** sends `/compact` (see [CHAT-COMMANDS.md](CHAT-COMMANDS.md)).

## How it is measured

All sizes are **estimates**: characters ÷ 4, the heuristic used by the rest of
the prompt accounting (`rust/crates/octipus-agent/src/prompt.rs`). Providers tokenise
differently, which is why the provider's own count is shown beside it rather
than replacing it.

The root agent's request is assembled in three places, so it is measured in
three steps (`rust/crates/octipus-agent/src/service/compose.rs`):

1. **Root runner** (`rust/crates/octipus-agent/src/root_turn.rs`) tags every part it pushes into the static
   and volatile tiers with a category and a label, and stages them for the
   session. The role's base prompt is split on the real `SECURITY_PREAMBLE`,
   `OUTPUT_FORMATTING_RULES` and `VAULT_USAGE_GUIDANCE` constants
   and the turn context is split into the pieces the service
   built it from. A part pushed without a tag is resolved as *Other*, labelled by
   its first line, and a unit test fails if a push site in the root runner skips
   the tagger.
2. **Agent manager** (`rust/crates/octipus-agent/src/agent_manager.rs`) applies the same module filter to the
   staged parts, adds the MCP servers section and the selected skills, and binds
   the result to the agent it spawned.
3. **Worker**, when it adds the turn's user message — the
   moment system messages, advertised tools and the history loaded under the
   session lock all exist — measures the whole request once.

A **worker** (spawn_child, heartbeat role agent, pipeline stage) is measured the
same way: the agent manager stages its system prompt split at the volatile
marker (role prompt as the static prefix, the per-run date, profile, memories
and workspace as turn context) plus MCP servers and skills, and the worker
measures it with its brief as the user message and no history. Its sizes go on
its agent row (`agents.metadata.promptComposition`); its text stays in memory
for the 200 most recently measured workers. The [run view](MISSION-CONTROL.md#run-detail)
shows it.

## What is stored

- The **sizes** (category, tier, label, characters, estimated tokens, cap
  status and note per section) are stored with the turn's user message, as
  `messages.metadata.promptComposition`. No prompt text is stored.
- The **text** of the latest measured turn is kept in memory, for the 50 most
  recently measured sessions. After a restart — or when the turn ran in another
  process — the panel shows sizes and says the text is not available until the
  next message.

`GET /api/sessions/:id/context` returns both; `?agentId=...` selects one agent from the same session. It follows the session-usage
rule: the session's owner only. A room member or an admin gets *not found*.

## CLI models and multiple agents

The default view is the latest coordinator turn. Open **Context → Context belongs
to** to choose an individual run (the latest 100 are listed), including a pipeline
stage or spawned child. Agents have independent contexts; their sizes are never
added together. Selecting an older run shows its recorded measurement and time,
not the live context of a newer agent. Compact conversation acts on the session's
coordinator only and is unavailable while inspecting a child.

New CLI launches record the known Octipus payload: role/instructions, selected
skills, tool definitions and the input sent to the CLI. The estimate is characters
÷ 4. It excludes vendor-owned instructions, internal tools and later tool results.
For a resumed CLI this payload contains the new input, not the whole retained
conversation. This is labelled **known tokens**, never a claim about full context.

Where available, the panel shows a separate timestamped CLI reading:

- **Codex:** bounded reads of the exact linked thread's rollout in its own
  credential-scoped `CODEX_HOME/sessions`. Model and effort come from
  `turn_context`; context size uses `last_token_usage` input plus output and the
  reported `model_context_window`. Cumulative `total_token_usage` is ignored.
  It refreshes during execution and once at exit. No extra model call is made.
- **Claude Code and its compatible adapters:** model identity from initialization
  and assistant messages; last-request input includes fresh tokens, cache reads
  and cache creation. A reported per-model context window is retained separately.
  Run-wide billing counters are not context occupancy.
- **Muse:** the `session/contextUsage` machine event supplies occupancy and window.
- **Other adapters:** known payload remains available; missing runtime telemetry
  is explicitly unavailable, never zero or a made-up percentage.

Interactive slash commands such as `/context` are not sent as ordinary headless
work prompts. They are not a universal, read-only machine interface. This feature
uses existing machine events and the linked session's telemetry instead.

The growth chart covers API requests only: mixing resumed CLI input sizes with
full requests would falsely suggest that retained context shrank.

CLI context readings and sizes survive reload/restart in agent metadata, without
storing prompt text there. Selected skills can be inspected in the known payload;
this is a launch snapshot, not a reconstructed history of every skill loaded by
the CLI later. Only the owner can read it, under the same rule as API context.

For model and effort changes, see [Session model controls](SESSION-MODEL-CONTROLS.md).

## Not measured

- Forked native workers seeded with their parent's conversation.
- Casual direct replies that skip the agent loop.
- CLI runs created before this feature retain only the evidence originally recorded.

A session with no measured turn says *Not measured yet* rather than showing zero.

**Last updated 2026-12-21.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
