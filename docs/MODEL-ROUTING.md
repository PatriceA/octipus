# Model Routing — Topic Primary, Backup & Executor

How a turn ends up on a specific model, and what the three per-lane bindings
(**primary**, **backup**, **executor**) each do. Companion to
[LANE-ROLE-SKILL-ROUTING.md](LANE-ROLE-SKILL-ROUTING.md) (which covers how a
request picks a role and a lane in the first place).

The lanes are `build`, `verify`, `everyday`, `research` and `background`, plus
the model classes `ocr`, `vision`, `embedding`, `image_generation`,
`transcription` and `speech` (all optional; [MEDIA.md](MEDIA.md),
[VOICE.md](VOICE.md)). A lane exists if and only if
you would plausibly bind a DIFFERENT model to it — not because the subject is
different.

## The three bindings per topic

Every topic (lane) can bind up to three models:

| Binding | Where configured | What it is for | When it is used |
|---|---|---|---|
| **Primary** | Models page → topic assignment (`topicRoles` = `primary`) | The full-capability specialist model for this topic | Default for every agent spawned into the topic |
| **Backup** | Models page → topic assignment (`topicRoles` = `backup`) | Failure fallback | Only after the primary FAILS (provider/tool error) — one retry. Never chosen for cost or capability reasons |
| **Executor** | Topics page → `executorModel` (`topics_config` table) | Cheap model that runs pre-planned steps mechanically | Only when the spawning agent supplies a `plan` in `spawn_child` (planner→executor split, see below). A plan means the thinking is already done, so the steps do not need the lane's primary. |

All three are optional. An unbound lane **fails loud** at spawn time — there is
no silent default-model fallback for workers. A root turn is gentler: it falls
through to the default model rather than failing, so an install that never split
its lanes keeps working.

## Models of a workspace

The owner of a personal workspace can set models for its work in the workspace's
setup, next to the instructions: a primary, a backup and an executor for each of
the topics `build`, `everyday`, `verify` and `research`, a primary for `background`,
and a model for a role. Every empty field uses the general setting described above.

The order for each agent:

1. The chat's own choice: a model named in the request or the routine, else `/model`.
   `/model` is for the chat itself, its side questions and the brief of `/intake`, not
   for child agents and pipeline stages. The CLI model and effort of a conversation
   ([Session model controls](SESSION-MODEL-CONTROLS.md)) apply on top of whatever
   CLI is chosen.
2. The workspace's model for the role. The chat itself has the role `general`.
3. The workspace's primary for the topic.
4. Your own binding for the topic, then the general one, then, for a chat, the
   default model.

- A role's model comes first because it is the more exact choice. It replaces the
  primary only: backup and executor are always the topic's, from the workspace or
  the general setting. A child with a plan runs on the executor, also when its role
  has a model; without an executor it runs like the others.
- It follows the workspace of the conversation: chats, side questions, child agents,
  pipeline stages (one after another or in parallel), background threads, routines
  and the pipeline a role agent runs for a task of the workspace. The reviewers of a
  Companion maintenance run are child agents too. They take no command-line agent:
  when the workspace chose one, the refusal says so.
- The backup steps in for child agents and pipeline stages. An answer of the chat
  itself has none, with or without a workspace.
- `background` is for the jobs beside the conversation: reading a turn for facts to
  remember and judging them, the learning check, turning work into a skill, merging
  lesson notes, summaries of indexed text and guessed links between notes. Each is a
  single call that nothing repeats on another model, and no child agent or plan runs
  there. So it has a primary only: a backup or an executor would have no effect. A
  job uses the workspace of its conversation, note or document. One without a
  workspace keeps the general setting: merging proposed skills, evaluations, and
  posts to rooms and group channels. A job whose model cannot be used does not run;
  the log and the model panel name the model. As with the general setting, a
  command-line agent here writes no summaries of text and guesses no links.
- Where no general `background` model is set, these jobs are off. A model of the
  workspace turns them on there: from then on they read each turn, and that costs
  tokens. Their usage is logged with the workspace, and as yours when the model is
  your own. It counts toward a user's spend budget, but not
  toward the budget of a workspace.
- **A local model here is not a privacy boundary.** It chooses who does the work of
  this workspace, not who may read it. The learning check of any workspace is shown
  the names of your skills and your proposed skills from all workspaces, and
  proposed skills are merged by the general model. The general `embedding` model
  reads all indexed text, facts and searches. The `decision` model, when one is set,
  is asked first for a guessed note link and reads the text of the link and the
  titles of notes. To keep content on local models, use
  [protection levels](PROTECTION-LEVELS.md).
- A routine or a role that works in the topic `background` is an agent: the model of
  its role comes first, as in every topic. A pipeline stage there has the general
  backup.
- These keep the general setting or their own: shared spaces and rooms, a role
  agent's own heartbeat (it belongs to no workspace), sorting of mail, media, phone
  calls, summaries of a long conversation (the default model), and Companion's
  supervisor, maintenance and briefing, which have a model of their own.
- Nothing is copied or cached. A change applies to the next turn on every server
  process; work that runs goes on.
- You can choose only models that you can use. When one is turned off or removed
  later, the turn fails and names it, and the setup and the chat's model panel say
  so for every setting of the workspace. It is never replaced: a backup is for a
  model that fails or is unavailable while it works, not for a setting that points
  nowhere. A backup that cannot be used is named in the result of the failed agent.
- Giving the workspace to somebody else deletes the settings, and so does deleting
  it.

Stored in `workspace_models`, read by one function (`workspace_setting`), which both
resolvers ask first.

## Root-turn resolution

There is no single "the model that answers you". The request is classified to a
lane BEFORE the turn starts, so a coding brief and a lookup are answered by
different models on purpose:

```
1. session /model override an explicit choice by the user — always wins
2. the workspace's model role `general`, else the routed lane
3. the routed lane's primary selectLane(message) → getModelForTopic(lane)
4. the default model when that lane is unbound
5. capability gate reject/reroute no-tools, reasoning, or
                                 recently shim-dependent models
```

`selectLane` (`rust/crates/octipus-agent/src/model.rs`) takes the keyword classifier's
category when it has one and maps it through the lane aliases; failing that, a
message naming a file, a stack trace or a diff routes to `build`, and everything
else falls to `everyday`.

Routing happens before the turn on purpose. A model sent to the wrong TOOL
notices and calls `list_tools`; a model sent to the wrong LANE notices nothing —
a weak model does not stall on hard work, it produces something plausible and
finishes. Escalation catches a stall, not mediocrity, so the choice cannot be
deferred to the model that would be its victim.

## Resolution order (per spawn)

Both spawn paths — direct workers and swarm children
(`resolve_child_model`) — resolve in this order:

```
1. explicit override (caller-pinned model; not the chat's `/model`)
2. lane executorModel ONLY if the spawn carried a `plan` AND the lane
                                 has an executor configured — a plan is the
                                 parent saying "the thinking is done, run these
                                 steps", and mechanical steps are what a cheap
                                 executor is for. The workspace's executor
                                 comes before the general one
3. the workspace's model for the child's role, else for the lane
4. lane primary getModelForTopic(lane)
5. fail loud no inheritance of the parent's model. The
                                 parent's model is whatever its own routing
                                 picked; inheriting hides routing bugs
```

The child's lane is the one the PARENT named in `spawn_child`'s `topic` when it
named a real one, else the child role's own (`coding` → build, `review`/`qa` →
verify, the conversational roles → everyday). The parent's request comes first
because it is the only way to say "not on my model" — a review child running on
the model that wrote the code is not a second opinion, which is the whole reason
the `verify` lane exists.

Two follow-up gates run after selection:

- **Capability reroute**: a child that is equipped with tools but whose bound
  model cannot call tools is rerouted to a tool-capable local (Ollama)
  fallback. Warn-and-proceed
  if none exists.
- **No cost clamp**: a child's bound model is authoritative even if it is more
  expensive than the parent's. Cost control is done via topic bindings and the
  executor, not silent downgrades.

## The planner→executor split

`spawn_child` accepts an optional `plan` — an ordered list of
`{action, tool?, expect?}` steps. The presence of a plan is the parent saying
*"I already did the thinking; run these steps mechanically"*, and it is what
routes the child to the topic's cheap `executorModel`. A plan-less child is a
judgment delegation and runs on the topic **primary**.

**Who plans: the specialist agent, not the root agent.** The root routes the
request to a lane — it does not know or care about executors. The planner is the
**depth-1 agent**: it has the domain context to break its own sub-work into
mechanical steps and hand them to `spawn_child` as a plan. Concretely:

```
Root agent — routes the request to a lane. No plans, no executor awareness.
   └─ Agent — the PLANNER. For mechanical, fully-specified sub-work
      (depth 1) (run these searches, fetch these pages, apply these
                         edits) it passes a `plan`; the sub-task then runs on
                         the lane's cheap executor. Plan-less spawns are for
                         sub-work needing judgment.
         └─ Subagent — the EXECUTOR. Runs the steps mechanically on the
            (depth 2) lane executorModel. Cannot spawn further.
```

The agent learns this from two prompt surfaces (both depth-1 only):

- The static delegation guidance every spawn-capable agent gets
   — rule 5: mechanical and
  fully specified ⇒ pass a `plan`.
- The `EXECUTOR AVAILABLE` brief block (`composeChildMessage`,
  `swarm/spawner.ts`), injected only when the agent's lane actually binds an
  executor.

Notes and edge cases:

- **The split is only valid when the plan is genuinely mechanical.** If executing
  the plan still needs judgement, routing it to the cheap executor moves the
  thinking to the wrong model. A lane whose work always needs the capable model
  simply leaves `executorModel` empty — then planner and executor are the same.
- **Executor bound but never used** means agents aren't sending plans. This is
  now observable (below) instead of silent.
- **Unregistered executor name** fails loud — but only when a plan actually
  tries to use it. A typo can therefore sit dormant until the first planned
  spawn.
- **Empty `executorModel`** = planner and executor are the same model; planned
  children just run their steps on the primary.

## Backup (failure fallback) semantics

The backup binding is **retry-on-failure only** — it is consulted when the
child/worker ends in a provider or tool error after in-node retries:

- Swarm path: one retry on `getBackupModelForTopic(lane)` if a backup is bound
  and differs from the failed model.
- Worker path: transient-error retry → topic backup; a CLI-provider failure
  can additionally fall back to the default model.

The backup is **not** a cost tier and is never selected for cost or quality.
Circuit breaker and health checks gate provider availability.

Swarm pre-spawn check: while the child's
model is resolved — before its tier, prompt and tool surface are chosen — the
model is checked with signals already in memory:

- a direct provider's circuit breaker (the provider name, or an extension
  row's own key). The router trips it on transport failures to that provider;
  a child's own calls neither consult nor feed it, so it is a health signal
  from other traffic.
- not the `litellm` breaker (only the router's LiteLLM fallback trips it) and
  not the `cli-*` breakers (the CLI agent worker never touches them).
- for a CLI model, whether its executable is installed — the CLI provider's
  cached lookup (`cliToolAvailable`); no process is spawned. CLI login state is
  not checked: nothing caches it.

If the model is unavailable:

- a backup is bound, differs from it, is itself available, and
  `routePolicy.allowBackup` is not false → the child is resolved on the backup
  (tier, lite prompt, tool cap and context gate all for the backup). The routed
  model is recorded in the delegation history as a `not_started` attempt
  (redacted like any attempt error), so the backup attempt's `fallbackReason`
  names the cause. A `routePolicy.primaryModel` is still checked against the
  routed model.
- otherwise → `denied` without starting a child, e.g. `lane 'build' model X
  unavailable: circuit breaker for 'openai' open since …; no backup bound`. The
  brief's fingerprint is released, so the same spawn can be retried.

Only a real fork (which runs on the parent's model) skips the check; a fork
that falls back to an ordinary child is checked. Anything the check cannot
judge counts as available.

## Observability

- `octipus_swarm_spawns_total{role,depth,planned}` — the `planned` label shows
  whether the executor path is being exercised at all. `planned="false"` on
  every spawn in a lane with an executor bound = the split is configured but
  dead.
- Per-model cost attribution in `cost_log` shows
  the spend shift once planned children start landing on the executor.

## Source pointers

| Concern | File |
|---|---|
| Child model resolution (planned executor → lane primary) | `rust/crates/octipus-agent/src/swarm/routing.rs` (`resolveChildModel`) |
| Worker model resolution | `rust/crates/octipus-agent/src/agent_manager.rs` |
| `plan` schema + validation + delegation guidance | `rust/crates/octipus-agent/src/service/mod.rs` |
| Models of a workspace | `rust/crates/octipus-models/src/workspace.rs` (`workspace_setting`) |
| Executor binding storage/cache | `rust/crates/octipus-models/src/registry.rs` (`topics_config`) |
| Primary/backup topic bindings | `rust/crates/octipus-models/src/registry.rs` (`getModelForTopic`, `getBackupModelForTopic`) |
| Tool-capability reroute | `rust/crates/octipus-agent/src/model.rs` |
| Root task vs conversation selection | `rust/crates/octipus-agent/src/model.rs`, `rust/crates/octipus-agent/src/root_turn.rs` |
| Original design | `docs/plans/planner-executor-plan-split.md` |

## Disabled model settings

Disabling a model removes it from runtime selection without deleting its
settings or topic assignments. Administrators can still edit it and enable it
again on Models. Saving capabilities or CLI options alone does not enable it.
A disabled legacy fallback does not satisfy the default-model requirement;
enable it or choose an enabled fallback to restore callers that need one.

**Last updated 2026-12-28.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
