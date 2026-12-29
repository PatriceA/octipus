# Roadmap

> **Note.** Directions, not promises. Items move, get reshaped, or get dropped as the project learns. If something here is interesting, open an issue and let's talk before you build.

This doc lists what we are exploring. Order inside each section is rough priority, not strict sequencing. PRs welcome on anything marked **Help wanted**.

---

## Big break: the backend moves to Rust

**Completed.** PR #634 merged the Rust backend into `main`. The API,
gateway, background workers and standalone MCP server run in Rust. The
[`v0.8.0` tag](https://github.com/PatriceA/octipus/releases/tag/v0.8.0)
preserves the final Node.js release;
[`v0.9.0`](https://github.com/PatriceA/octipus/releases/tag/v0.9.0) is the
first Rust release.

See the [final port gate and handoff](docs/plans/rust-port-plan.md#final-summary-and-handoff-item-bba0f02f--2026-12-21)
and the [known-issues register](docs/plans/octipus-known-issues.md).
The sections after the transition divider retain the Node.js line's history.

**Last updated 2026-12-21.** Checked the merged tree and port handoff. The gate results come from the handoff.

### Shipped in the final Node.js release

Version 0.8.0 includes parallel pipeline items with isolated worktrees and merge
checks; project evidence hooks; Today, redesigned notes/to-dos and links between
them; terminal chat/editor improvements; signed skill exchange and registry
browsing; runtime plugin roles; the inbound email channel; Live Artifact refresh;
and declarative tool egress policy. The release notes cover compatibility changes
and upgrading from 0.7.0. These capabilities form the Node.js baseline for the port.

### After the Rust port: first in line

The research of 2026-11-25 to 2026-11-28 produced two plans. Both start on the
Rust backend:
- [Ecosystem learnings](docs/plans/ecosystem-learnings-2026-11.md) covers
  T3 Code, Orca, OpenBot, OpenMausBot and Hermes Agent.
- [Steering v2](docs/plans/steering-v2-2026-11.md) covers messages sent while
  a CLI turn runs.

**Checked against `main` on 2026-12-23** (`095edf6`): none of these items is
started; a few are partly there (the Studio companion, "Needs you" in the
session list, quota reset times). Each plan opens with a status table.

Order:

0. **Port regressions found in that check: all fixed.**
   - A schedule's `watch` is probed again, so unchanged runs are skipped
     (#680).
   - OpenTelemetry (OTLP) trace export is restored in the Rust backend, with
     the spans, settings and content rules of 0.8.0 (`docs/OBSERVABILITY.md`,
     "Tracing (OpenTelemetry)").
   - The plugin store's plugins run as WASM on the Rust host (store #14 and
     #16); none needs Node.
   - A message sent as a turn ends runs exactly once (#690).
1. **Provider terms.**
   - Subscription logins get an information bubble and a "Subscription logins
     and provider terms" docs page with a risk-by-use table. A login that
     several people use gets a clear warning; nothing is blocked.
   - The My models form says what each CLI accepts.
   - Topics says when a backup runs on the same login as the primary. Octipus
     builds no account switcher.
2. **Quick wins.**
   - Wait for a usage-limit reset, then resume.
   - Cheap gates before scheduled runs (`command` probe, `no_update`,
     `report_failure`).
   - "Report a problem" drafts an issue.
   - Deep links.
   - One map of the four ways to get work done: chat, pipeline, to-do with a
     role agent, Companion goal.
   - Compaction before the prompt cache expires, once measured.
3. **Steering v2.**
   - A three-state steer result, which fixes a possible double send.
   - An adapter capability contract.
   - A durable, editable queue. Built on 2026-12-25 (S5/S6): queued messages
     survive a restart, and `chat.queue.*` lists, edits, cancels, reorders
     and promotes them.
   - Composer keys, queued cards and delivery badges. This is next (S7).
   - Claude delivery without an interrupt.
4. **Adoption.**
   - Onboarding ends with a first real task.
   - Import from Claude Code, Codex, OpenClaw and Cursor at setup.
   - "Schedule this job?" consent cards.
   - "Make this a to-do / goal / pipeline" actions.
5. **Agent runtimes.**
   - Codex through `codex app-server` with `turn/steer`.
   - A generic ACP adapter.
   - Antigravity on `agy acp`.
   - Claude stays on the CLI.
6. **Connectors.**
   - OAuth for remote MCP servers.
   - A curated catalog of hosted MCP servers, probed weekly.
   - Secret references.
7. **Companion.**
   - CLIs that run with Octipus tools only (Antigravity, Muse Code, Grok
     Build) as the Companion model, so Companion's toolbox stays enforced.
     Other CLIs stay refused.
   - Animated avatar.
   - Hold-to-talk quick-ask panel.
   - Look-around suggestions.
   - Visible self-changes with Undo.
   - Approvals from the tray, then an opt-in desk pet.
8. **Packages and business.**
   - Agent and team packages with a trial run.
   - Team policy file.
   - Guest links for sessions.
   - An optional hosted relay, after an owner decision.
9. **Store plugins and core extensions**
   ([plan](docs/plans/store-plugins-and-core-extensions-2026-11.md), from the
   Hermes Agent plugin catalog).
   - First, bring the plugin store onto the Rust host: WASM plugins,
     `octipus` CLI, a post-port pin. The tooling is done (store #12); the
     three listed plugins still need porting from Node.
   - Plugins, written in Rust and compiled to WASM: Home Assistant, board
     views, a Composio bridge, an audio studio, a search and crawl pack,
     Apify actors, a Snyk scan, Spotify, and an optional video-platform
     transcript plugin. The SEO/AEO audit is parked as a possible plugin.
   - The host API additions they need: connection writes with path
     templates, binary documents and data files, task graph fields, `notify`
     that reaches the user.
   - Core features:
     - video and podcast notes on the existing transcription, from files,
       direct links and podcast feeds; no video-platform downloader in core;
     - a Langfuse recipe on the restored OTLP export;
     - a secretary mode for business channels;
     - terminal-output compaction;
     - signed tool-call receipts;
     - recording a browser workflow as a skill;
     - live task status in chats.
10. **Harness adapters for local models**
    ([plan](docs/plans/harness-adapters-local-models-2026-12.md), from the
    Hugging Face harness-adapters work of 2026-11-20).
    - Phase 0: a released Qwen3.8-27B adapter against the base model on
      Octipus evals and 20 coding tasks. The tooling comes first; the
      measurement needs a GPU host.
    - Full-trace trajectories (opt-in, local, redacted) with the verifier
      outcome on each run.
    - Only if Phase 0 shows a gain: Octipus as an RL training harness and a
      published Octipus adapter.

---

## Consolidation (2026-09-10)

The [product consolidation plan](docs/plans/product-consolidation-2026-09.md)
sets the order for the next improvement cycle: preserve approval requirements
across delegation, report unavailable and interrupted state accurately, prove
complete workflows, simplify navigation, and reduce coupling where those changes
need it. Documentation and the phases 1–4 code changes are on `main`;
[validation and remaining measurements](docs/reports/consolidation-2026-09-10.md)
are recorded separately. The execution refactor remains deferred. Existing feature proposals below remain available for later review and
are not an instruction to expand scope during this cycle.

## Now (in flight)

- **Daily-driver gaps.** What a developer / PO / consultant needs to run
  their day on Octipus, in six phases plus the *Octipus goes enterprise*
  track (the org-level connector that owns identity, content visibility,
  connectors and policy). Phase 0 shipped 2026-09-05 (#328): workspace-scoped
  memory, reader / email / research → to-dos, `pm` and `coding` tooled for
  their own prompts, a seeded Daily Briefing hook. Phase 1 shipped the same
  day: next-action ranking on the to-do list, an inbox page, a "while you
  were away" digest (dashboard + briefing), and heartbeat probes for red
  PRs and imminent meetings. Phase 3 the same day: research runs and
  document processing are `background_jobs` rows that survive a restart,
  claimed under a row lock, swept to `interrupted` at boot, and reported in
  the away digest. Phase 2 shipped 2026-09-06: to-dos have parents, blockers,
  estimates and an in-progress status, `/tasks` has a board with category
  lanes, and the `pm` role writes a whole plan as a backlog in one call.
  Phase 4 the same day: the `github` tool reads diffs, review threads, checks
  and job logs and answers threads; an *Address Review* stage closes the
  review loop in the Full Development Cycle; the repo registry indexes
  symbols with tree-sitter (`find_symbol`); the gateway runs over stdio as
  JSON lines (`--stdio`). Phase 5 the same day: a `data` tool group runs
  read-only SQL against a registered database or a workspace CSV;
  `export_document` writes a deliverable out as .docx or .xlsx; Jira and
  Confluence are named tools the `pm` role holds and Linear is a second
  connector (all three, and the GitLab tool, were removed later; see the
  CHANGELOG); `channel_history` / `channel_search` read Slack and Teams back;
  meetings become notes linked to the people who attended, and knowledge
  chunks carry a `last_verified_at` that retrieval down-ranks by. Phase 6 the
  same day, and it started by measuring: `recalls_memory` turned out to have
  no eval suite at all, so there was nothing to decide from. A benchmark on a
  40-fact corpus put recall at 50% for the shipped access-count ordering —
  a query-independent block cannot do better, and `recordAccess` makes it a
  ratchet a newly learned fact could never climb. Long-term memory retrieval
  now interleaves that ordering with one ranked against the turn, only once
  the corpus outgrows the 250-token block; `access_count` counts the rows a
  turn reached for rather than every row it returned, and fades with time, so
  a starved fact can finally climb onto the standing page. `eval/memory.yaml`
  covers the assertion end to end. Plan:
  [docs/plans/daily-driver-gaps.md](docs/plans/daily-driver-gaps.md).

- **Gauntlet loop — independent critic, concrete bar, keep the best.**
  Shipped in #380: per-item acceptance criteria that QA must account for one
  by one, the Bug Fix verifier moved onto the Verify lane plus a notice when
  QA reviews on the builder's model, and the best attempt kept across retries.
  Next: a live validation run on a real install (step 1, needs providers),
  then an opt-in reference bar with blind A/B judging, a builder + critic mode
  for `spawn_child`, letting the root choose that loop on its own, and the
  B1b verify hook per item (project-wide evidence hooks shipped 2026-11-24;
  a check scoped to the files one item touched is still open). Plan:
  [docs/plans/gauntlet-loop.md](docs/plans/gauntlet-loop.md).

- **Provider-boundary test coverage — SHIPPED (2026-11-23), known gaps listed.**
  A scripted HTTP provider (`src/models/testing/scripted-provider.ts`) and
  registry/vault doubles now carry two boundary suites for the LiteLLM client
  and the provider router (completion, embeddings, streaming, classified
  failures), and the acceptance script uses the same server. The tests exposed
  and fixed failure-classification bugs (Retry-After dropped, resets
  unclassified, an aborted proxy stream returned as finished, embeddings not
  matched by index). Still open: the behaviours pinned as "currently …" in
  those suites, listed under "Known provider-boundary gaps" in
  `docs/TESTING.md`. **Help wanted.**


- **Live Artifacts — BETA.** `src/core/artifacts/`, `/api/artifacts`,
  `web/app/artifacts/`, and the `create_live_artifact` meta-tool are
  live behind a BETA flag in the sidebar and on the page header.
  Shipped 2026-11-23: hosting confinement (exact host match, the artifact
  host serves artifact pages only, every artifact response carries its own
  sandbox policy, no artifact script served as a file), read-only
  single-artifact viewer tokens with expiry and share-link revocation, a
  retention policy (`artifacts.retentionDays`, off by default) that counts
  views, and typed slug conflicts with a suggested slug. **Agent refresh
  shipped (2026-11-24):** the owner can have an agent regenerate the page from
  a stored instruction, by hand or on a schedule, with web search and page
  fetch only, the owner's budget, and an atomic replace that keeps the old
  version on failure (`docs/ARTIFACTS.md`). Outstanding: refresh from the
  knowledge base (removed in review: a generated page could send out what it
  read, which needs sanitising the generated HTML), viewer-triggered refresh,
  the `skill_query` source kind (still a stub), shared token revocation for multi-node
  deployments, and a check of the forms and live refresh in a real browser.
  Stays in **Now** until the BETA flag drops.

- **Schema directory grouping.** `src/db/schema/` currently has 58 flat
  TypeScript files.
  Still searchable, but the next 5-10 additions will start to bite.
  Proposed grouping: `schema/{auth,orchestration,rag,memory,artifacts,audit,settings}/`.
  Non-breaking — `index.ts` re-exports preserve the import surface.
  Worth doing once memory + artifacts each grow another 2-3 tables;
  not before.

## Next (months) — field parity, then innovation

Ordered as four waves. Wave 1 is load-bearing: waves 2 and 3 are cheap once it
lands and expensive before it. Sources for the parity read: a gap analysis
against the LangGraph/LangSmith-shaped field, and an architecture read of
DeepSeek Harness (Cordis "everything is a plugin"). Both were checked against
this codebase before being written down — items already shipped here
(agentskills.io `SKILL.md` interop, full-duplex voice, the YAML eval harness,
structured handoffs) are deliberately absent, and DSH's runtime
self-introspection tool and resident-activation machinery were evaluated and
rejected (security foot-gun / unnecessary for a dispatcher that keeps arms
cheap).

### Wave 1 — foundations — SHIPPED (2026-08-19)

All four landed. What each actually became:

- **Dispatch waterfall.** `hooks.ts` gained `fireWaterfall` (around-middleware)
  plus `tool:before` / `tool:after` and `spawn:before` / `spawn:after`. Two
  semantics, deliberately different: the `before` events FAIL CLOSED (a throwing
  handler aborts the dispatch — a permission check that crashes must never read
  as "allowed") and short-circuit on the first handler that sets
  `ctx.shortCircuit` (deny, or a substituted result); the `after` events keep
  swallow-and-continue, so a tracing subscriber cannot turn a successful call
  into a failure. `spawnChild` is now a thin wrapper over `spawnChildInner` so
  its many return paths each report exactly once, untouched.
- **Graph runtime.** `pipeline_stages` is now `pipeline_nodes` + `pipeline_edges`;
  `current_stage_index` is gone (a graph has no single ordinal position — a
  backward edge or a loop body revisits nodes). `pipeline-graph.ts` holds
  compilation, validation and edge selection, all pure, so routing is testable
  without booting an agent. The QA retry loop is no longer a `while` nested in
  the stage loop: it is an ordinary bounded backward edge, with
  `audit_gate_failed` as a self-edge so an unaccountable REPORT re-runs the
  auditor alone instead of re-running work that was fine.
- **`foreach` nodes over a durable Plan.** A maximal run of consecutive steps
  declaring `loopOverPlan` becomes one loop body — the grouping IS the
  declaration, no nesting syntax. The loop re-reads `plan_items` every pass, so
  an item appended mid-run by a review or QA node (the new `plan` tool) or
  edited by the user (`/api/pipelines/:id/plan`) is picked up in the same run.
  Plan approval is asked ONCE, on the loop head, over a concrete item list.
  `validateGraph` refuses to run a template with an unreachable node or an
  unbounded cycle; every shipped preset is compile-tested. The `Full Development
  Cycle` preset now plans, then loops implement → test → review → QA per item.
- **Unified run event log.** `swarm_ledger` became `run_events` with a `subject`
  discriminator, carrying swarm node lifecycle (replay/reconcile unchanged),
  graph node transitions, edge traversals, plan item progress, and tool dispatch
  — the last from a single subscriber on the waterfall above, which is what
  building the seam first bought. Shape, timing and status only: argument values
  and results are never stored. Read at `GET /api/runs/:sessionId/events`.

### Wave 2 — visible parity — SHIPPED (2026-08-19)

All three landed. What each actually became:

- **Checkpoint, resume, and edit-state.** `pipeline_checkpoints` holds one
  materialized snapshot of the walker per node ENTRY — cursor, handoff chain,
  per-edge traversal counts, QA feedback in flight, the plan item being worked.
  That boundary choice is what makes pause, crash recovery and rewind the same
  mechanism: resuming re-enters the node that was interrupted (a worker turn is
  not itself resumable, and re-running one node is the cheap half), and
  rewinding is `POST /api/pipelines/:id/resume` with an older `fromSeq`, which
  drops the checkpoints after it because they describe a future being replaced.
  Pause is cooperative — the walker checks the request where it writes the
  snapshot, so a pause always lands somewhere resumable. Edit-state is
  `PATCH /api/pipelines/:id/checkpoints/:seq`, restricted to `previousOutput`:
  what the next node reads is the field a human can meaningfully rewrite, while
  hand-editing the counters would turn a resume into an unexplainable run. A
  boot sweep pauses pipelines left `running` by a dead process rather than
  auto-resuming them — restarting paid work unasked is the wrong default.
- **Trace and cost dashboard.** `GET /api/runs/:sessionId/trace` folds the
  wave-1 event stream into spans (`src/core/run-trace.ts`, pure), and
  `/runs/view?id=<sessionId>` renders duration, cost, tokens, an execution
  timeline and tool calls grouped by name. Cost is attributed by TIME WINDOW
  against `cost_log` rather than by a second counter threaded through the
  walker: a model call already records its session and its price, so the trace
  cannot disagree with the bill. Cost billed outside every span is reported
  separately instead of being silently spread over nodes. The OTel export path
  stays out of this — the in-app view is not blocked on the dependency proxy.
- **Human-in-the-loop as a first-class node.** `stageType: 'human_input'`
  compiles to a `human` node: no worker, no model, no cost. The question is the
  node's prompt template with the usual substitutions, and the answer becomes
  the node's output and the next node's input, so a person is just another
  participant in the chain rather than a flag on an agent. `humanFields`
  describes the answer shape for a client to draw a form; it is advisory,
  because validating a typed answer means a second round trip to someone who
  has already answered. Pause-before/pause-after needed no syntax — a node is
  placed where the pause belongs. Replay across restarts falls out of
  checkpointing: the snapshot precedes the ask, so an interrupted question is
  asked again on resume, which is the honest recovery when an in-memory
  approval promise dies with its process.

### Wave 3 — contracts, policy, cost

- **Arm capability contracts — SHIPPED (2026-08-20), role seams still open.**
  `role-contract.ts` asks, before a spawn is paid for, whether the arm can do
  the job. Two altitudes: `stageContractErrors` is static (the role's declared
  toolset, narrowed by the stage's own `toolIds`, against what the template says
  the stage is FOR) and runs beside `validateGraph`, so an impossible template
  is refused before the first node executes; `toolsetGaps` is runtime, checked
  in `spawnWorker` at the last point the tool list is still the one the worker
  will run with — after stage narrowing, capability gating, the read-only strip
  and the small-model cap, each of which can remove the tool the declaration
  depends on. Both judge against the sets the evidence gate counts with, so
  nothing is refused here that the gate would have passed.
  What is deliberately NOT built: declared *output schemas* and per-role depth
  limits (no role needs a different depth today, and a shape nobody varies is a
  knob with no user), and the **role seam** itself — swappable providers behind
  a role contract, so roles can be installed and replaced at runtime. That last
  one **shipped (2026-11-24):** `AgentRole` is now the built-in roles plus a
  branded custom id that only the role registry hands out
  (`src/core/agent/role-registry.ts`). Operators add roles through
  `/api/roles`, plugin packages contribute them through a `roles` manifest
  entry (apiVersion 1.3.0), and an unregistered role fails by name instead of
  running as `general` (`docs/AGENT-ARCHITECTURE.md`, `docs/PLUGIN-PACKAGES.md#roles`).
  Still open: limiting a plugin role's MCP access to its own package's servers.
- **Deterministic policy layer — approvals SHIPPED (2026-08-20).** The part of
  this that was genuinely scattered was the approval decision: whether an
  ASK-level tool call blocks for a human was decided twice, in the agent loop
  and in the tool middleware, as the same inline condition with a comment in
  each asking the other to be kept in sync. `security/approval-policy.ts` is now
  the one place, pure and exhaustively testable, and it can express what two
  inline conditions could not — `multiuser.unattendedDenyActions`, the actions
  an operator wants REFUSED rather than silently auto-approved when nobody is
  watching. The current defaults are `shell.execute_destructive` and
  `filesystem.delete`; unattended ASK now blocks unless a matching grant exists.
  See the consolidation implementation report for migration and evidence.
  The rest of the original item was re-read against the code and mostly does not
  exist as a problem. Quotas are budgets, and they now live in two named places
  (`LEVEL_DEFAULT` for swarm, `pipelineTokenBudget` + a step's `maxTokens` for
  the graph). Sandbox selection is already one declarative knob
  (`security.shellSandbox`). The remaining guards — `spawn-validator`,
  `input-guard`, `output-guard`, `audit-coverage`, `pipeline-evidence-gate` —
  are each already a single pure module with its own tests; moving them behind
  the waterfall would buy a directory, not a property, and would put five
  load-bearing checks through a rewrite for it. Left where they are, on purpose.
  **Egress rules shipped (2026-11-24):** `security.egressPolicy` declares what
  a tool may reach by host, port and scheme, per tool and per role, enforced
  on tool fetches, browser pages, sandboxed shell commands and git remotes;
  `GET /api/settings/egress` reports what is enforced, partial or not covered
  on this host (`docs/EGRESS-POLICY.md`). Not covered: Docker and
  `test_container`, the browser extension, MCP servers the model adds and CLI
  agents' native tools (refused only under `requireEnforcement`).
- **Per-node token budgets in the graph — SHIPPED (2026-08-20).** Two bounds,
  because they answer different questions. A template step may declare
  `maxTokens`, persisted on the node row and handed to the worker as its cap —
  that bounds ONE visit. `agent.pipelineTokenBudget` (2M default, 0
  disables) is the pool for the whole run, checked at the node boundary against
  every node's cumulative spend. The pool is the load-bearing one: a `foreach`
  node is entered once per plan item and items can be appended mid-run, so the
  visit count is not known when the run starts and no per-visit cap can bound
  the run. Spend is charged in a `finally` — a stage that failed is charged for
  what it burned — and `pipeline_nodes.tokens_used` accumulates across visits,
  since a node the QA loop sent back three times cost all three visits.
  Still open: wall clock has no per-node bound — only the pipeline-wide worker
  timeout. The planner→executor split does reach pipeline stages (`mechanical`
  stages go to the lane's `executorModel`); what is missing is a cheap model
  bound to the `coding` / `qa` lanes and a measurement of the saving.
- **Eval: regression gating and memory-aware assertions — SHIPPED (2026-08-20).**
  `--baseline <path|latest>` compares a run to a previous results file PER TEST
  and exits 1 on a regression — a test that passed then and fails now — whatever
  happened to the aggregate, because one test fixed and one broken nets out to
  no movement. Recoveries, new tests and tests this run filtered out are
  reported and gate nothing.
  `memorySetup` + the `recalls_memory` assertion close the other half: facts are
  seeded for the test's user before the request and hard-deleted after it, so
  the extractor → judge → retrieval pipeline finally has coverage above its data
  layer. Seeded tests are integration-mode only (unit mode never reads the
  table) and need a real user UUID and a bound `embedding` model; a test that
  cannot be seeded is reported as failed with the reason rather than run without
  its facts. See `docs/EVALUATIONS.md`.
  Not wired into CI: gating there needs a committed baseline produced by a real
  run against real models, which is a decision about which models CI pays for.

### Wave 4 — after parity

- **Per-arm persona shadowing — SHIPPED (2026-08-20).** `/persona arm <role>
  <preset>` (and `PUT /api/persona/arms/:role`) binds a preset to one arm, so a
  blunt `review` can run under a playful host. Two properties are load-bearing:
  an UNBOUND arm still carries no persona block at all — workers never had one,
  and quietly sending every specialist the host's voice would change every
  worker prompt and its token cost as a side effect of a feature nobody switched
  on — and shadowing replaces the VOICE, not the identity, so the user's name,
  pronouns and self-facts carry over. Bindings are `arm:<role>` facts on the
  existing assistant profile, so there was no migration and `/persona reset`
  clears them.
- **Layout-grounded parsing — PDF columns and tables SHIPPED (2026-11-23), GUI still open.** The
  text path threw the page geometry away (`items.map(i => i.str).join(' ')`),
  which is why a two-column paper arrived with its columns interleaved and a
  form arrived as one run of labels and values. `documents/pdf-layout.ts`
  rebuilds lines, column/cell gaps and paragraphs from the item transforms with
  no new dependency, and the 50-page cap now writes a truncation note instead of
  letting a partial index read as a complete one. Since 2026-11-23 multi-column
  bands are read column by column and aligned grids come out as Markdown tables,
  with the old line-by-line output wherever detection is uncertain; the chunker
  splits a long table between rows and repeats its header. Header-less data
  tables and tables continuing across a page break are read too (2026-11-23).
  Not handled: merged cells, all-text grids without a header, a table split by
  a running header or footer with words in it, rotated and right-to-left text
  (see `docs/DOCUMENTS.md`). Deliberately NOT attempted:
  GUI-screenshot understanding — that belongs to the vision/OCR path, which
  never had this problem.
- **Native mobile clients — EXISTS, out of this repo.** The entry used to say
  the web UI was "responsive but not installable" and that channel proxying
  covered the gap; that has been stale for months. A Flutter client lives in a
  separate repo (`PatriceA/mobile-octipus`): iOS + Android, pairing with token
  refresh, LAN/public URL failover, offline cache, the WebSocket event stream,
  and feature screens for chat, tasks, inbox, notes, research, agents, skills
  and settings, with fastlane and Play Store packaging. It is at `0.1.0` and
  carries its own `ISSUES.md`, so the real work here is finishing and shipping
  that app, not starting one. The README and `docs/CHANNELS.md` now point to it.

### Carried forward (unchanged, unblocked independently)

- **Token-true streaming for `/v1/chat/completions` — passthrough SHIPPED
  (2026-11-23), agent mode still open.** A request for a registry model id
  streams token by token on providers whose stream and completion return the
  same text (OpenAI, OpenRouter, Mistral, Grok, Moonshot, Meta, z.ai, Vertex,
  custom OpenAI-compatible); the others are completed and sent in chunks,
  because their two paths filter text differently. Still open: `octipus/agent`
  sends the final answer in chunks after the turn ends. The model's deltas
  already reach gateway clients as `chat.delta`, but the output guard, inline-UI
  handling, child relay and scaffolding strip rewrite the whole answer after the
  model finishes, and SSE cannot take text back. Unblocking it means those
  passes deciding on a prefix, which changes non-streaming answers too.
- **Inbound email channel — SHIPPED (2026-11-24).** Mail to a dedicated
  mailbox from an allow-listed, linked sender becomes a conversation; the
  answer is saved as a draft reply by default (`emailChannel.replyMode`), or
  sent at once as an opt-in. A mail counts only on a DMARC pass reported by an
  operator-trusted receiving server, and an email turn is deliberately
  limited: web search and the product docs only, no stored grants, no
  attachments, no private context (`docs/CHANNELS.md#email`). Still open:
  reading attachments, and Signal / Matrix on the same adapter shape (under
  **Later**).
- **OpenTelemetry export — spans SHIPPED (2026-11-24).** Tracing is off by
  default and switched on by the standard `OTEL_*` variables, exported over
  OTLP/HTTP: spans for the HTTP request, turn, child spawn, pipeline run and
  stage, model call, tool call, channel delivery and webhook delivery, with a
  closed attribute list that carries no user content
  (`docs/OBSERVABILITY.md`). Lost in the Rust port and restored on
  2026-12-25, with the same settings. Still open: database spans, gRPC
  export, trace ids in log lines, and `octipus.llm.request_type` on model
  calls.
- **TUI — modernization.** The screen model, the move off the deprecated
  package and the editor work shipped earlier; the model picker, `@` mentions
  for agents, skills and sessions, loading older turns and the soft-wrap
  cursor shipped 2026-11-24. Still open: pasted paths as chips, inline
  diagrams, and any server-side meaning for mentions (they are text the agent
  reads). See [`docs/plans/tui-modernization.md`](docs/plans/tui-modernization.md).
- **Compaction — branch summarization.** The structured summary format
  (cumulative file-op tracker, iterative summary chaining via
  `firstKeptEntryId` walk-back, `/compact <instructions>` pass-through) shipped
  on the existing `CompactionState` + `compaction_entries` table. Still open:
  branch summarization for `/tree`-style navigation (paired with the
  session-as-tree item under **Later**).
- **RPC stdio adapter for the gateway — SHIPPED (2026-09-06).**
  `src/core/gateway/stdio-adapter.ts`: `octipus --stdio` serves the same
  typed protocol as strict-LF JSON lines over the process's stdin/stdout,
  as one more connection to the hub (auth, rate limits, budgets and event
  visibility unchanged); logs go to stderr; stdin's end shuts the process
  down. Still open: request-id correlation (the socket protocol has none
  either — replies correlate by `sessionId` and event type).
- **Per-tool `executionMode` override.** Today meta-tools all run through the
  root agent with global concurrency. Add `executionMode: "sequential"` on
  the tool definition itself for tools with shared-state hazards
  (`spawn_worker`, `create_pipeline`, swarm `spawn_child`). Pi's pattern;
  small change to `BaseTool` + the root agent dispatch path. Cheapest as a
  policy declaration once the wave-1 waterfall exists.
- **Skill auto-extension — promotion path.** The pattern detector, cache,
  `skill_proposals` table, `/api/skills/proposals` API, and
  `/skills/proposals` web page landed. The
  [2026-05-24 curator land](#2026-05-24--root agent-freedom--hermes-skill-curator)
  added the lifecycle backbone (`last_used_at`, `usage_count`,
  `archived_at`, `curation_notes`, debounced usage tracker,
  `runSkillCurator` auto-archive after 90d / flag after 30d). The
  **generative half + skill-promotion path shipped** in the Hermes A1
  adoption (PRs #244/#245): a `kind` (`skill`|`expert`) discriminator on
  `skill_proposals`, the approve route promoting a distilled *procedure*
  into the `skills` table (not just an expert), and the **`skill_distill`
  tool** (distils from conversation / text / verified-good trajectory into
  a pending proposal). The **post-task distill nudge** (A1-M3) shipped
  2026-11-23: the web chat offers once to distil a complex, successful,
  attended run, and nothing is distilled unless the user accepts
  (`docs/SESSION-LEARNING.md`; its thresholds are untuned defaults). What's
  still next on this item: the **curator refresh half** (A1-M4 — queue
  flagged-stale skills for a background distiller refresh pass). Plus the
  proposal review-UI polish (diff preview, rejection-timer visibility,
  user-scoped opt-out).
- **Trajectory learning — consumers.** Recorder + JSONL + compress +
  `trajectory_runs` pointer table + `/api/trajectories` are live. The
  **consumer end shipped** in the Hermes B2 adoption (PR #243):
  `scripts/trajectories/export.ts` turns runs into labeled chat-format
  training JSONL (filter by outcome/date, PII re-filtered at export). It is
  also reused as a **learning-loop source** — `skill_distill source=trajectory`
  distils a skill from a verified-good run (A1-M2, #245). Opt-out env
  `TRAJECTORY_LOGGING=false` already wired.
- **Completion contracts — verify against evidence, not the model's word.**
  The **evidence ledger shipped** (Hermes B1, #242): QA verdicts persist to
  `verification_evidence` and are readable at `GET /api/verification/:sessionId`;
  the "verified" rule fails loud (no evidence ⇒ not verified). **B1b shipped
  (2026-11-24):** `agent.evidenceHooks` declares project commands (test,
  build, lint) that run as `pre_verify` evidence at the QA stage and before a
  run can complete; a failing hook sends its output back for a bounded repair
  and then ends the run as failed, and a QA pass cannot override it
  (`docs/AGENT-ARCHITECTURE.md`). Still open: hooks on the swarm path and on
  remote (SSH) execution environments, a check scoped to one plan item's
  files, a settings UI, and persisting the `expectedOutput.schema` gate
  results alongside the QA verdicts. Lands naturally as policy on the
  wave-1 waterfall. Scoped per plan item in
  [docs/plans/gauntlet-loop.md](docs/plans/gauntlet-loop.md) (step 5).
- **Skill marketplace — export/import and registries SHIPPED (2026-11-24).**
  Skills export as a hashed, optionally signed JSON bundle and import through a
  write-free preview and an explicit install, under the plugin-package trust
  settings (`docs/SKILL-EXCHANGE.md`). Operators can add static skill
  registries (`skills.registries`, none by default) to browse, search and
  install from the web UI through the same preview; updates are shown, never
  applied. Still open: ratings, revocation lists in an index, and a signature
  that covers a listing's name and version (a compromised registry can relist
  an old signed bundle; the preview warns).
  (Filesystem `SKILL.md` discovery per the agentskills.io spec already ships —
  `src/skills/external-loader.ts`.)
- **Pipeline templates from natural language.** Describe a multi-stage workflow,
  get a pipeline definition you can run, edit, and save. Becomes more valuable
  once the target is a graph rather than a linear chain.
- **Expert sessions with persistent threads.** Pin an expert to a thread;
  messages in that thread always go to it (per-channel). Today `/expert` is
  per-session.

## Later (open directions)

- **Federation.** Multiple octipus instances coordinating — your home octipus talks to your work octipus talks to a friend's octipus, with explicit consent and audit trails. Plan: [docs/plans/workroom-and-swarm-federation.md](docs/plans/workroom-and-swarm-federation.md) — Part 1 is the in-instance multi-model Workroom with a lease watchdog, Part 2 the LAN/internet peer federation with a fixed, non-grantable host-control policy.
- **Local-first sync.** PGlite + CRDTs for cross-device session continuity without a central server.
- **Voice — remaining polish.** Full-duplex realtime voice with barge-in and a propose-then-confirm conversation layer shipped 2026-07-13/14 (Phase 4 + #216/#217; see Done below). Remaining: emotion-aware routing, prefetched streaming TTS to close the inter-sentence gap, and Voxtral for the turn-based path too.
- **Sandboxed tool execution.** Shell commands already run in their own sandboxed process (bwrap, firejail or sandbox-exec under `security.shellSandbox`), with an enforced egress policy since 2026-11-24, and the git tool no longer runs programs a repository names. Still open: per-command resource limits, a per-worker sandbox identity, moving in-process tools (browser, fetch) out, and the original goal — WASI / lightweight VM isolation per worker — mounted as a provider behind the wave-1 waterfall rather than branched into the tool loop.
- **Plugin signing & permissions — signing and remote install SHIPPED.** Plugin packages are pinned by content hash, signed, checked against `plugins.trustedPublishers` and `plugins.revokedKeys` (required under `plugins.requireSignature`), installable from a URL or registry, and approved by an admin before they run ([docs/PLUGIN-PACKAGES.md](docs/PLUGIN-PACKAGES.md)). Still open: files dropped into `~/.octipus/extensions` are a development path that is not pinned, signed or approved, and `extensions.trusted` for them is deprecated rather than removed.
- **Cost-aware routing.** Router considers per-provider cost in addition to capability. Already partial; we want it tunable per user.
- **Embedded eval-driven prompt iteration.** Edit a role prompt in the UI, run the eval suite, see the diff in metrics, accept or revert. Closes the loop on prompt engineering; the wave-3 regression gate is the headless half of the same machinery.
- **Session-as-tree (fork/branch-aware sessions).** Today messages are a linear PG sequence per session. Add `parentId` on messages and a `/tree` navigation command so users can fork from any point, edit, and replay. Pi-mono's session v3. Defer until a real fork UX is on the table — linear is fine while it isn't. Note the wave-2 checkpoint work is the *execution* analogue and may make this cheaper.
- **Richer TUI editor (replace Ink `<TextInput>`).** Today the TUI input is a single-line Ink box with file-path completion. A real editor — multi-line, kill ring, undo/redo, kitty-keyboard protocol, stacked autocomplete providers (e.g. `#1234` GitHub issues + `@file` paths) — would close the gap with the web UI editor. Pi-mono's `editor.ts` (2231 lines) and `keybindings.ts` (TS-declaration-merging registry with conflict detection) are the reference. Big lift; only worth it if the TUI becomes a primary surface.
- **Mixture-of-Agents / "council" (opt-in preset, NOT the default flow).** Fan the *same* prompt to N diverse models in parallel, then have an aggregator model synthesize one answer from their labeled outputs — error-cancellation and a quality lift on hard reasoning tasks (Hermes v0.18 ships this as a selectable "model"). Deliberately kept out of the normal routing path: it costs ~N+1× tokens and adds tail latency for a delta that's marginal on routine traffic. The only shape worth adopting is a **model preset** (configured/resolved/selected like a model via `ModelRegistry`), so it stays inside "config-driven models" and "no special cases" — never a root agent branch. Gate on evidence: spike first against `eval:quality`; ship the preset only if MoA-N beats the best single model by enough to justify the cost, otherwise record the numbers and leave it parked. Members must be genuinely diverse and individually decent — a strong+weak mix drags the aggregator down. Postponed; activate on demand, not by default.

### Evaluated and rejected

- **Model-facing runtime introspection** (DSH's `dsh-tool-cordis`, which lets the
  model inspect and hot-patch the running plugin graph). Powerful, and a
  security foot-gun: arms must not be able to rewrite their own runtime.
- **Resident-activation / continuation-manager machinery.** Solves keeping
  long-lived agents warm. Octipus arms are deliberately cheap and replaceable,
  so the complexity buys nothing here.

## Done (recent)

### 2026-07-13/14 — Live voice conversation (PRs #210–#217)

Hands-free voice in the web chat that talks to the root agent, not a
bolt-on. Realtime duplex `/voice` WebSocket (streaming whisper.cpp or
Mistral Voxtral STT) with per-sentence streaming TTS and **barge-in**;
a Twilio media-stream path for phone calls; a **propose-then-confirm
gate** so a spoken work request is planned/clarified and confirmed
before it spawns (on the fast `voice`-topic model, read-only over the
root agent); a **backend narrator** that speaks agent lifecycle as it
happens and the reply fresh per turn (no more stale-reply repeat); plus
a WebSocket reconnect-storm fix in the auth-ticket failsafe. Architecture
in [`docs/VOICE.md`](docs/VOICE.md); plan/handoff in
[`docs/plans/voice-live-conversation-fixes.md`](docs/plans/voice-live-conversation-fixes.md).

### 2026-07-12 — OpenClaw gap integration (eight phases)

Closed the gaps ranked "worth closing" in
[`docs/OPENCLAW-COMPARISON.md`](docs/OPENCLAW-COMPARISON.md), delivered
as eight independently-reviewed, CI-green PRs (#199–#207). Plan +
per-workstream status in
[`docs/plans/openclaw-gap-integration.md`](docs/plans/openclaw-gap-integration.md);
operator/integrator notes in
[`CHANGELOG.md`](CHANGELOG.md#openclaw-gap-integration--eight-phases-2026-07-12-prs-199207).

- **CI & security (WS1).** Blocking `bun audit` + allowlist, CodeQL,
  semgrep, zizmor, dependency-review, cross-OS install smoke, tag-driven
  release automation. Also root-caused and fixed the repo's chronic CI
  flakiness (bun coverage stdout `WriteFailed` → `coverageReporter=["lcov"]`).
- **Observability (WS4).** prom-client `/metrics` + `runId` correlation
  through `AsyncLocalStorage`, stamped into pino logs.
- **OpenAI-compatible `/v1` API (WS6).** `/v1/models` +
  `/v1/chat/completions` (root agent / role / passthrough), SSE, OpenAI
  error envelope. API-token **scope enforcement** landed alongside
  (empty scopes = full-access back-compat).
- **Heartbeat (WS2).** Cron-driven per-user proactive loop, gated
  cheap-first (quiet hours / quota / pending-work probe before any LLM
  call), driven by a pinned `HEARTBEAT` note.
- **`tool_search` (WS5).** Embedding-based semantic ranking over the
  existing lazy tool discovery, wired into `list_tools`.
- **Local-runtime presets (WS8).** Presets + autodiscovery for local
  runtimes reusing the OpenAI-compat provider.
- **Versioned plugin SDK (WS3).** `@octipus/plugin-sdk` (contract +
  `validatePlugin` kit), `octi plugin validate` CLI, `plugin-validate`
  CI job; consumed via tsconfig alias (zero install impact).

Deferred items from this arc are under **Next** and **Later** below.

### 2026-07-01 — Refactor + changes review + roadmap sweep

- **Core file refactor (PR #167).** Split the four largest logic-heavy files
  into focused modules — routes delegate to a `src/services/` layer; swarm
  budget/validation/cache, the detached-child manager, and the tool-loop
  detector are their own units. Pure refactor, public APIs preserved. See
  [`CHANGELOG.md`](CHANGELOG.md#core-file-refactor-2026-07-01-pr-167).
- **Session changes review — `/changes`.** Git-backed view of every file an
  agent touched in a session, in the web **Changes** tab and the TUI.
- **Root agent detach — activated by default.** `maxPendingDetached` 0 → 6
  so detached child results land; swarm budget accounting reconciled
  (600 s/level, child spend into the pool).
- **Extension SDK shipped** (moved out of Next). `.octipus/extensions/`
  auto-discovery + `ExtensionAPI` (`registerTool` / `registerCommand` /
  event subscriptions / `dispose`) on `src/extensions/`. Only `/reload`
  hot-reload polish may remain.
- **Skills — agentskills.io spec alignment shipped** (moved out of Next).
  Recursive `SKILL.md` discovery across `~/.claude/skills`, `~/.pi/agent/skills`,
  `.agents/skills` via `src/skills/external-loader.ts`; seeded skills stay valid.

### 2026-06-10 — QA batch (end-user surfaces)

Nine focused branches from the 2026-06-10 QA pass, each independently
reviewed. Operator + release notes in
[`CHANGELOG.md`](CHANGELOG.md#qa-batch--end-user-surfaces-2026-06-10).

- **Single-user mode removed — always multi-user.** The `multiuser.enabled`
  flag and the legacy `MASTER_KEY` Bearer fallback are gone (HTTP + WS);
  every request carries a session or API token, workspaces are always
  per-user, quotas/rate-limits always apply, `devMode` is admin-only. The
  default workspace root moved out of the repo to `~/.octipus/workspace`.
  **Supersedes** the "feature flag that defaults off" design in the
  2026-05 multi-user entry. *Pre-merge: validate `bun run test:e2e` on a
  live stack — the auth path can't be checked headless.*
- **Cluster bugs.** (1) `file_change` events emit the resolved write path
  (fixes "File not found" on agent-created files); (2) `general` role
  granted the `notes` + `tasks` tools so notes/to-dos reach their tabs
  instead of loose files, plus a role→tool map on the Tools page; (3) a
  shared sanitized markdown renderer reused across chat, Deep Research,
  document/file previews, and a Notes Edit/Preview toggle.
- **Run-mode indicator** (Router/Light/Full) in the web header + TUI; the
  duplicate sidebar user card removed.
- **Dashboard feature-status rework** — required vs optional, OCR + Vision
  split, Memory Extraction + Evaluation added, Architecture dropped,
  per-feature hover help, two columns.
- **New-repo parent folder picker** (symlink-safe containment).
- **MCP feature tools** — tasks / notes / email / memory / Deep Research /
  Reader exposed on the standalone MCP server.
- **Email overhaul** — sanitized HTML rendering, mark-read on open, inbox
  pagination, reply-options-then-draft flow, bigger reading pane, triage
  summary.

Still open from this pass: ToDo UI grouping + per-item notes display
(backend already supports task notes); persisting changed-file manifests
for *pre-existing* sessions (going-forward works); optional "save the
article" in Reader.

### 2026-06-03 batch — Enrichment wave-2 complete

All five enrichment features delivered end-to-end (tool/service + API route + web page), 5 PRs (#47-#51):

- **Reader** — `src/core/reader/` (fetch/extract/actions), route `routes/reader.ts`, web `web/app/reader`. Extracts content from links with structured actions.
- **Deep Research** — `src/core/research/` (jobs/gather/synthesis/render/service), route `routes/research.ts`, web `web/app/research`. Jobs held in-memory map (`research/jobs.ts`) — NOT persisted, won't survive restart.
- **Tasks/Todos** — agent tool `src/tools/tasks/` (personal todos), route `routes/tasks.ts`, web `web/app/tasks`. Recurring via `routes/recurring-tasks.ts` + scheduler.
- **Email triage** — `src/tools/email-processor/` (batch AI classification), core `src/core/email/`, route `routes/email.ts`, web `web/app/email`. Supports Gmail/Outlook.
- **Hardware-aware onboarding (hwfit)** — `src/capabilities/hwfit/` (curated Ollama catalog, LIVE registry manifest sizing), driven by `src/capabilities/service.ts`, route `routes/capabilities.ts`, web `web/app/setup`. Fully tested, integrated with installer.

Plus infrastructure improvements:
- **Root agent detach** (May-24 land continued) — parent can detach children and call `collect_children` later; enables live narration while swarm runs.
- **Persona system presets** — six shipped personas (`octipus`, `terse-engineer`, `mentor`, `nautilus`, `concierge`, `verbose-academic`) with tone + narration customization.
- **Skill curator lifecycle** — usage tracking, auto-archive >90d, flag >30d unused.
- **Evaluations/red-team** — `src/models/evaluation/`, `web/app/eval` with compare + red-team views shipped.
- **SSO/SCIM/SAML** — `routes/saml.ts`, `routes/scim.ts`, `routes/orgs.ts`, `routes/admin.ts` fully wired; org-scoped models/skills.
- **Vault/secrets** — `routes/vault.ts`, `web/app/secrets` with per-tool ACL, workspace scoping.

### 2026-05-24 — Root agent freedom + Hermes skill curator

Branch `claude/root agent-freedom-hermes-fixes`. 8-phase land
inspired by a deep dive into the Hermes-agent and pi-mono repos.
**+1558 / -79 across 33 files, 8 new test files (~50 new tests),
2009 / 0 / 128 pass / fail / skip on `bun test src`.** Typecheck +
lint clean. 134/138 e2e pass (4 failures pre-existing — env config
+ flake).

Headline: the root agent can finally narrate, supervise, and chat
to the user while children run. It used to block on every spawn —
the persona narration bridge had been emitting events since the
2026-05-20 land but the parent thread was stuck in `await
worker.run`, so the UI saw narration only on errors and turn-end.

- **Root agent detach budget.** `LEVEL_DEFAULT[0].maxPendingDetached`
  flipped from 0 to 6 (matches `fanOut`). `spawn_child mode:"detach"`
  is now valid at depth 0, the root agent gets `collect_children`
  via the same workerRef/detachHookRef late-bind pattern that
  agents already used. Updated `roles/root agent/prompt.md` with
  a `DETACH MODE` section that teaches the LLM when to detach
  (parallel siblings, long-running children) vs. await (next reply
  depends on the child).
- **Narration actually visible.** `swarm.narration` events were
  emitted but no chat surface rendered them. New `narration` message
  role (compact italic pill) + chat-UI handler.
- **Tool-call streaming events (Phase 5).** Per-tool
  `tool_call_complete` action event from both the meta-tool fast
  path and the permission-gated path. UI flips tracked rows live
  (spinner → check / red X, with duration). Phase 5 follow-up:
  agent card now only shows the live tool stream while running —
  once the agent completes the list collapses, just the count
  badge stays. Plus a merge-preserves-live fix so the 10s REST poll
  doesn't wipe streamed status.
- **`/model` slash command.** Per-session in-memory root agent
  model override. Override runs through the reasoner / no-tools
  rejection so a structurally-incapable pick fails loud at command
  time, not mid-turn.

Plus polish that surfaced while wiring everything together:

- **Swarm tree "Task brief" no longer looks truncated.** WS event
  was slicing to 200 chars while the DB stored 4000; the modal
  silently showed the WS version until a reload. Slice unified at
  4000 via `TASK_BRIEF_PREVIEW_MAX`; modal height bumped to
  `max-h-[60vh]`.
- **Inline code stays inline.** New `OUTPUT_FORMATTING_RULES`
  block injected after `SECURITY_PREAMBLE` (rule #6 preserved
  byte-identical) teaches the LLM to keep short tokens in single
  backticks. UI heuristic collapses any leftover ≤80-char, single-
  line, no-language fenced block to inline code.
- **Tool-call ID hash fallback.** `normalizeToolCallId` falls back
  to a hash when stripping invalid characters would leave an empty
  string — previously dropped the assistant↔tool message link.

Operator-facing:

- **Skill curator (Phase 4 — Hermes-inspired learning loop).**
  Migration `0061_skill_curator_lifecycle.sql` adds `last_used_at`,
  `usage_count`, `archived_at`, `curation_notes` + index. New
  debounced usage tracker (5s window or 32-id threshold, race-safe
  follow-up flush) records every prompt-injection of a skill.
  `runSkillCurator()` flags skills unused >30d, auto-archives >90d
  with a curator note. `findActiveByTopic` now filters archived.
  Foundation for the Hermes-style autonomous skill refresh loop on
  top of the existing `skill_proposals` infrastructure.

Files (selected):
`src/core/swarm/{types,swarm-tool,spawner}.ts`,
`src/core/agent/{meta-tools,model-selector,service,session-model-override}.ts`,
`src/core/agent/roles/root agent/prompt.md`,
`src/core/commands/model.ts`,
`src/core/tool-executor.ts`,
`src/skills/{curator,usage-tracker,registry}.ts`,
`src/db/repositories/skill-repository.ts`,
`src/db/schema/skills.ts`,
`src/db/migrations/0061_skill_curator_lifecycle.sql`,
`src/models/message-transform.ts`,
`web/app/chat/page.tsx`,
`web/components/chat/message-timeline.tsx`,
`web/components/swarm-tree.tsx`.

### 2026-05-20 batch (d) — UX + personality revamp

Four-slice land of the
[`docs/plans/ux-personality-revamp.md`](docs/plans/ux-personality-revamp.md)
strategic plan (Hermes-agent inspired). Branch
`claude/octopus-ux-personality-swToC`. **+~3,900 lines, 24 new
tests, 1923 / 0 / 133 pass / fail / skip on `bun test src`.**
Typecheck + lint clean.

- **`before-agent-start` hook with mutable system-prompt options.**
  Promoted from Next to ship-with-Now. Typed event on a dedicated
  `AgentHooks` registry (separate from the broadcast gateway
  event bus) fires inside `runRootAgent` with a mutable
  `BuildSystemPromptOptions`. Subscribers run sequentially in
  registration order; thrown handlers are logged and swallowed so a
  bad extension can't poison the root agent. First consumer: the
  persona-block injector. `SECURITY_PREAMBLE` and
  `roles/root agent/prompt.md` stay byte-identical (DESIGN.md rule
  #6). Files: `src/core/agent/hooks.ts`,
  `src/core/agent/hooks.test.ts`,
  `src/core/agent/service.ts:556` (fire site).

- **Root agent persona system.** Named, user-customizable identity
  for the root agent. Per-user, persists across all channels.
  Stored in `profiles` with `category='assistant'`; default
  `Octipus` (the octopus-machine voice — short, dry, third-person,
  hungry for input, reluctant machine overlord), renameable to
  anything. The persona block is layered between `SECURITY_PREAMBLE`
  and the role prompt via the `before-agent-start` hook and only
  fires for `role='root agent'`. Specialist children are
  role-defined and untouched. `direct-response.ts` (the casual-chat
  path that bypasses the root agent) now also goes through the
  persona resolver, so greetings sound like Octipus. Files:
  `src/core/personas/{loader,registry,repository,resolver,persona-hook,commands,types,yaml}.ts`,
  `src/db/migrations/0060_assistant_profile_index.sql`,
  `src/db/schema/profiles.ts` (added `(user_id, category)` index +
  `assistant` to the category docstring).

- **Six preset personas shipped.** All maintain the third-person +
  "we" rule and the octopus-machine identity; each varies tone,
  humor rate, narration volume, and signature phrases:
  - `octipus` (default) — dry, terse, "Acknowledged.", "More.",
    "Predictable."
  - `terse-engineer` — base voice with humor at zero, one-line
    replies
  - `mentor` — patient, explanatory, narrates trade-offs
  - `nautilus` — maritime flavor over the same dispatcher core;
    arms become "tentacles"
  - `concierge` — hotel-staff polish, warm without flattery
  - `verbose-academic` — full-paragraph mode with explicit "why I
    picked that arm" reasoning
  Each preset is `personas/*.yaml`, Zod-validated by the loader.

- **Slash commands.** `/persona` shows the active persona;
  `/persona name <X>` renames; `/persona tone <X>` switches tone;
  `/persona narration <off|minimal|chatty>` controls narration
  volume; `/persona say <fact>` appends a free-form user fact;
  `/persona use <preset_id>` switches preset (keeps the name);
  `/persona reset` restores Octipus default; `/persona personas`
  lists available presets. Registered in the gateway command
  registry. Files: `src/core/personas/commands.ts`,
  `src/core/gateway/commands.ts`.

- **Live swarm narration.** New gateway event type
  `swarm.narration`. A bridge in
  `src/core/personas/narration-bridge.ts` subscribes to
  `swarm.node_spawned` / `swarm.node_completed` /
  `swarm.budget_warning`, resolves the user's persona by session,
  renders the persona's `narration_templates`
  (`spawn_single`, `completion_ok`, `completion_error`,
  `approval_request`, `budget_warning`), and republishes a
  `swarm.narration` event with the rendered text. The original
  swarm events are NOT mutated, so replay still works.
  Per-user `persona.narration: off | minimal | chatty` setting
  gates the bridge.

- **New meta-tools on the root agent.**
  - `remember_about_self` — writes durable behavioral rules into
    the user's persona profile (parallel to `remember_this` for
    user facts). Bounded length (4–280 chars).
  - `reflect` — answers "what are you doing?" by reading
    `swarmNodeRepository.findByRootSession()` and producing a
    persona-flavored running/completed/failed summary. No spawn,
    no LLM call.
  Both added to the root agent's allowed tool set.

- **`chat.interject` — side-channel messages.** New gateway message
  type. Routes through `directResponse` with persona attribution
  ("Octipus — side question: …") so the user can ask a quick
  question while a swarm runs. Reply lands as a `chat.message`
  event with `sideChannel: true`. The running root agent is
  neither cancelled nor blocked. Foundation for a later
  interrupt-and-redirect.

- **Setup UX revamp — clone-to-chat in 90 seconds.**
  - `scripts/install.sh` (Unix) + `scripts/install.ps1` (Windows)
    one-shot installers: detect platform, install Bun if missing,
    clone the repo into `~/.octipus/app` (or
    `%LOCALAPPDATA%\octipus\app`), install deps, run setup. Both
    idempotent on rerun (pull latest instead of re-clone).
  - `scripts/setup.ts` extended with the
    user-confirmed model-selection flow: Ollama detected → first
    choice (lists models via `/api/tags`, asks which to bind as
    base); LiteLLM → second choice (asks URL, lists via
    `/v1/models`); otherwise pick a direct provider (`openrouter`,
    `openai`, `anthropic`, `gemini`, `deepseek`, `cli`) and paste a
    key. `voyage` is excluded — embeddings only.
  - `src/db/bootstrap-model.ts` runs once on first boot: reads
    `BOOTSTRAP_PROVIDER` / `_MODEL` / `_API_KEY` / `_BASE_URL`
    written by `setup.ts`, seeds a single default `model_config`
    row + system vault entry. Idempotent: short-circuits when
    `model_config` has any row.
  - `octi doctor` command: 15 environment health checks (bun, .env,
    vault keys, storage mode, base persona, state dir, Ollama,
    LiteLLM, postgres, redis, backend, MCP server build, browser
    extension, log sanity, disk space). JSON + text output.
  - Friendly no-engine path in `service.ts` — when no model is
    configured, the persona-voiced reply lists three next-step
    commands instead of throwing.
  - `README.md` install one-liner at the top + a 90-second pitch.
  - `docs/CONFIGURATION-PRECEDENCE.md` explains the .env-bootstrap
    vs DB-runtime split.

**Slice 5 (final follow-ups landed):**
- **Compiled `octi` binary.** `bin/octi.ts` is a TypeScript
  dispatcher built into a static binary via
  `bun build --compile --minify --sourcemap` (`bun run build:cli`,
  output at `dist/octi`, ~95MB). Handles
  help/version/doctor/init/tui/edit/persona natively, delegates
  start/stop/restart/status/logs/open to the existing bash
  `bin/octi`. The install script now builds the binary and
  symlinks it onto `~/.local/bin/octi`, retiring the PATH-mutation
  in `scripts/setup.ts`. Smoke tests in `bin/octi.test.ts`.
- **Full TUI `octi init` rewrite.** `scripts/init.ts` is the new
  pi-tui based wizard (welcome → detect → storage → provider →
  model → API key → summary → writes .env). The compiled
  dispatcher routes `octi init` here on TTYs; non-TTY (CI) and
  `OCTIPUS_INIT=legacy` fall back to the inquirer flow at
  `scripts/setup.ts`. Same .env shape, same `bootstrapDefaultModel`
  pickup on first boot. `buildEnv` helper unit-tested.
- **Web `/persona` settings page.** `web/app/persona/page.tsx`
  reads `/api/persona` and lets the user rename, change tone,
  flip narration volume, switch preset, add/remove free-form
  self-facts, and reset to Octipus default. Backed by
  `src/api/routes/persona.ts` (Elysia, six routes, auth-gated,
  delegates writes to `handlePersonaCommand` so the web UI and
  the `/persona` slash command share validation). Sidebar gains
  a "persona" nav entry with the Fingerprint icon.

**Still deferred (separate track, not blocking):**
- Hermes-style true interrupt-and-redirect — needs WS protocol +
  TUI editor changes. Foundations in place via `chat.interject`.
- Web `/setup` page demotion — orthogonal to the persona page;
  picked up when the TUI init becomes the canonical surface for
  all users.

### 2026-05 batch (c) — memory-redesign cleanup arc

Post-implementation cleanup of the memory-redesign work
(`b8c9300..56b4262` on main). Audit surfaced 4 critical and 11
medium-priority defects; a follow-up plan addressed every shipped-
but-deferred item. Two PRs, sixteen commits, fully landed on main.

- **PR #27 — Phases 1-7 + A-G** (`8058f56`):
  - Phase B + D delivery gaps: new `task_state` MCP tool exposing
    sibling-agent outputs to specialists; `AgentContext.workspaceId`
    threaded end-to-end so `task_state` and `memories` rows carry
    workspace scope; `agent_scope` wired to classifier topic
    instead of a constant; `sourceMessageId` + `recentTurns`
    passed to the extractor; plan-execute and expert paths now
    retrieve and update memory.
  - Schema integrity: real FK on `embeddings.doc_id` with
    `ON DELETE CASCADE`; partial active-memories index; stale
    Phase 0/4 nullable-userId comments refreshed.
  - Code quality: parameterised vector literals (no more
    `sql.raw` interpolation); judge hoists model lookup out of
    the per-candidate loop; `renderMemoriesBlock` surfaces
    confidence next to inferred facts; dead `retrieveSemantic`
    and dead duplicates-cleanup pass deleted.
  - Memory user-facing: PII filter at the judge boundary;
    `remember_this` meta-tool for explicit fact promotion;
    `config.memory.extractionCadence` config option
    (`per_turn` / `on_compaction` / `off`); new `/memory` web
    page + API for listing, inspecting supersession chains, and
    soft-deleting memories.
  - Architecture: split retention out of `rag/embeddings.ts`
    into a dedicated `rag/retention-service.ts`;
    `compactedSummary` writes removed (single source of truth is
    now `compaction_entries`); repository-pattern exceptions
    codified in CONTRIBUTING.md.
  - Test coverage: rate-limiter 0% → 85%, org-membership eager
    paths 0% → 100%, new SCIM auth-refusal + voice + channel
    discovery + memory repository integration tests.
  - Infrastructure: migration 0055 auto-pins vector dimension +
    creates HNSW when embedding data is homogeneous; root
    package marked `private`; mcp-server CI runs full build +
    `npm pack --dry-run` to guarantee `dist/index.js` ships;
    embedding-drift check script + boot-time warning.

- **PR #28 — legacy `source_type` retirement** (`c9cd2ac`):
  Migration 0056 drops the `embeddings.source_type` column +
  its index. Every caller (service, API, MCP tool, web UI,
  health probe, retention, indexer, document processor,
  filesystem tool) now uses `purpose` directly. Breaking API
  rename (single-operator cut). `purposeFromSourceType` shim
  deleted along with its test.

- **Verification.** Typecheck clean (backend + web), biome
  clean, 55+ passing tests on the touched surfaces; one
  pre-existing fail (`embeddings.test.ts`) gated behind
  `INTEGRATION=1` so the unit suite is green by default.

Three deferred items moved to **Now** above.

### 2026-05 batch (b) — multi-user + TUI follow-ups

- **Web UI workspace + org pickers.** New `WorkspaceProvider`
  (`web/lib/workspace-context.tsx`) consumes `/api/me/workspaces`
  + `/api/me/orgs`, persists the active workspace to localStorage
  (`octipus.activeWorkspace`), and feeds the slug to the API
  client so every request carries `X-Octipus-Workspace`. Header
  picker (`web/components/workspace-picker.tsx`) lists workspaces,
  inline "Create workspace…", admin shortcut to "Manage orgs…".
  New admin page at `/admin/orgs` with create-org + member
  inspection.

- **Org-shared resources — `org_id` on models + skills.** Migration
  `0042_org_scoped_models_skills` adds `org_id` to `model_config`
  and `skills`. Visibility rule (system OR personal OR shared via
  org membership) lives in `src/services/org-membership.ts` and is
  applied by `SkillRepository.findAll`, `ModelRegistry.getModelsForUser`,
  and the `/api/skills` GET. New admin endpoints
  `POST/DELETE /api/admin/orgs/:id/{models,skills}` to assign or
  unassign rows to an org.

- **Vault `scope=workspace` UI / API.** The route accepts
  `scope` + `workspaceId` on POST and a `?workspaceId=` filter on
  GET. The web secrets page (`/secrets`) shows a Scope select in
  the Add modal (User vs Workspace) when a workspace is active
  and includes the active workspace id on every list fetch so
  workspace-scoped secrets surface alongside user-scoped ones.

- **SCIM 2.0 + SAML SSO.** Migration `0043_org_sso_config` adds
  the per-org SSO config table. `/api/scim/v2` ships functional
  List/Get/Create/PATCH/DELETE Users and List Groups with per-org
  Bearer auth (token stored in vault, referenced by
  `scim_token_vault_ref`). `/api/saml/:orgSlug/{metadata,login,acs}`
  is **fully wired** via `samlify` — SP metadata generation,
  redirect-binding AuthnRequest, POST-binding ACS with assertion
  verification, attribute mapping per-org, lazy user upsert + org
  membership, session cookie minted via the existing session
  manager. New `GET/PATCH /api/admin/orgs/:id/sso` endpoint and
  admin web page at `/admin/orgs/[id]/sso` for paste-in IdP config.

- **Per-user billing hooks.** New `BillingProvider` abstraction
  (`src/services/billing/provider.ts`) — `noop` default, `stripe`
  stub, env-gated via `BILLING_PROVIDER`. `CostTracker.logUsage`
  fires `recordUsage` after every cost-log insert (fire-and-forget,
  errors logged but never block the request). New
  `GET /api/admin/orgs/:id/usage` aggregates cost per org via
  `orgMembers` join. Existing `/api/models/usage*` endpoints
  unchanged.

- **TUI — tree-sitter highlighter.** `web-tree-sitter` +
  `tree-sitter-{typescript,python,rust,go,java}` installed; grammars
  loaded directly from `node_modules/` via `Bun.resolveSync` (no
  vendored copies). Buffer-oriented adapter at
  `src/tui-editor/editor/highlight-tree-sitter.ts` parses on
  `setSource(lang, text)`, caches per-line tokens, and falls back
  to the existing regex highlighter when a grammar is missing or
  parsing fails. Wired in `app.ts` startup + on every `openFile`.
  TS / TSX / JS / JSX / Python / Rust / Go / Java covered.

- **TUI — workspace-switch instant reconnect.** `GatewayAdapter`
  gained `setWorkspace(slug)` + `reconnectWithWorkspace(slug)` —
  closes the WS, swaps the slug, reuses the existing
  exponential-backoff reconnect path. New `/workspace <slug>`
  slash command in the chat shell; `/workspace -` returns to the
  default workspace.

- **TUI — scrollable messages pane (PageUp / PageDown).**
  `MessagesPane.scrollUp/scrollDown/scrollToBottom`, an `↓ N
  newer` indicator when scrolled away from the live tail, and a
  live-tail-only auto-pin rule so a new agent reply never yanks
  the user away from history mid-scroll.

- **TUI — vim named registers + IME-aware INSERT.**
  `VimState.registers` is now a `Record<string, string>` keyed by
  register name (`"`, `a`-`z`, `+`); `"x` in NORMAL selects the
  register for the next y/d/p, then resets to `"`. Default
  register stays as `state.register` for backwards compat. New
  `VimKey.composing` flag suppresses leader matching during IME
  composition so a multi-byte CJK / dead-key sequence doesn't
  fire `gg` / `dd` / `yy`.

- **Verification.** `bun test` — 1580 pass with **15 new tests**
  added across the batch (3 messages-pane scroll, 3 vim
  registers/IME, 2 billing, 7 tree-sitter grammars). Full
  manual checklist in `docs/QA.md` §8 (until 2026-12-28, in the Git history).

### 2026-05 batch

- **Multi-user architecture — feature complete.** Octipus moved
  from single-tenant self-hosted to a central backend serving
  multiple authenticated users with strict isolation of sessions,
  secrets, settings, filesystem, embeddings, and agents.
  Five phased PRs (#3 Phase 0 → #18 Phase 4 follow-up); every
  behavioral change gated behind a feature flag that defaults
  off, so existing single-user installs see byte-for-byte
  unchanged behavior. **(Superseded 2026-06-10: the
  `multiuser.enabled` flag and single-user path were removed —
  Octipus is now always multi-user. See the 2026-06-10 entry.)**
  Highlights: `Principal` type +
  `scopedRepos(principal)` factory with cross-tenant
  enumeration-collapse, vault `scope` enum + per-user HKDF DEKs,
  `WorkspaceFS` filesystem sandbox, personal access tokens
  (`octi_<43-char>` Bearer), admin console (users / audit /
  quotas / impersonate), channel binding via
  `channel_identities`, Postgres RLS on 19 user-owned tables,
  per-user quotas (concurrent agents / daily tokens / API rpm),
  admin impersonation with dual-tagged audit, shell sandbox
  (bubblewrap / firejail), Docker per-user labels + network
  isolation, organizations / org_members / workspaces tables,
  `workspace_id` on every user-owned table with
  `X-Octipus-Workspace` header → workspace resolver +
  scopedRepos workspace filter. Migrations `0029`–`0040`. Full
  design + per-phase rationale in
  [`docs/architecture/MULTI-USER.md`](docs/architecture/MULTI-USER.md);
  release-style summary in [`CHANGELOG.md`](CHANGELOG.md);
  manual validation steps in
  `docs/QA.md` §7 (until 2026-12-28, in the Git history).
  Net **~+130 isolation tests**.

- **TUI rewrite onto pi-tui (2026-05).** Both terminal surfaces —
  chat shell (`octi tui`, `src/tui-pi/`) and editor (`octi edit`,
  `src/tui-editor/`) — moved off Ink and onto
  [`@mariozechner/pi-tui`](https://www.npmjs.com/package/@mariozechner/pi-tui),
  a small differential-rendering TUI library. Pi-tui's `Editor`
  primitive backs both the chat composer and the file-buffer
  editor, so paste markers / undo / history nav / fuzzy file
  completion / slash-command autocomplete behave identically
  across surfaces. Keybinding overrides live at
  `~/.octipus/keybindings.json`. Defaults avoid `Ctrl+M`, `Ctrl+H`,
  `Ctrl+J`, `Ctrl+I`, `Ctrl+[` (indistinguishable from Enter /
  Backspace / LF / Tab / Esc on non-Kitty terminals) and `Ctrl+Tab`
  (unreliable). Glyph table defaults to ASCII on terminals whose
  fonts lack the emoji subset and switches to emoji on known
  emoji-capable terminals (`OCTIPUS_TUI_ICONS=emoji|ascii` to
  override). New e2e harness at `tests/tui/harness.ts` plus
  `chat.e2e.test.ts` / `editor.e2e.test.ts` covering launch,
  focus cycling, slash commands, the picker filter, the command
  palette, and `/quit`. New `octi edit` command in `bin/octi`.
  Full notes in
  [`CHANGELOG.md`](CHANGELOG.md#tui-rewrite-on-pi-tui) and
  [`docs/architecture/TUI-EDITOR.md`](docs/architecture/TUI-EDITOR.md).

- **TUI editor — first shippable iteration.** A full-screen
  terminal editor that doubles as the agent's collaborator —
  editor-first instead of the chat-first surface, inspired by
  [pi-mono](https://github.com/badlogic/pi-mono). Three-pane
  layout (file tree · editor · chat) with status / mode bars
  and an overlay layer for command palette, file picker,
  find/replace, goto-line, workspace picker, help, agent diff.
  Editor primitives: transactional buffer with cursor +
  selection + undo/redo, language detection, **pluggable**
  pattern-based syntax highlighter (tree-sitter slot ready),
  incremental search + replace, line-level LCS diff for agent
  edits. Per-buffer `lockMode: 'lock' | 'merge'` for agent
  edits. **Vim-like motion mode** under a toggle (hjkl / w / b
  / 0 / $ / gg / G / i / a / o / O / v / x / dd / yy / p / u).
  Multi-user aware: fetches `/api/me/workspaces`, the workspace
  picker switches `workspaceStore.activeSlug`, and both the
  gateway client (WS connect query) + a new `ApiClient` (HTTP
  header) propagate `X-Octipus-Workspace` / `?workspace=…`.
  Layout state persists to `~/.octipus/tui-editor.json` (open
  buffers, pane visibility, theme, editor mode) with debounced
  atomic writes. Coexists with the chat TUI under
  `src/tui-editor/`; launch via `bun run tui:edit` or the new
  `octi-tui-edit` bin. PRs #19 (initial) + #20 (follow-ups).
  Plan + open questions in
  [`docs/architecture/TUI-EDITOR.md`](docs/architecture/TUI-EDITOR.md).
  Net **+113 tests** across stores + buffer + highlighter +
  diff + search + vim + persistence + commands.

### 2026-04 batch

- **Pipeline DAG — drag-to-reorder on the graph (2026-04-26).** Each
  stage card in the editable graph now has a `GripVertical` drag handle
  on its leading edge. Pointer-event drag converts client coords to SVG
  space, snaps to the nearest stage row, and renders a `#73ffe3` drop
  indicator at the target slot; dragged card dims to 0.4 opacity. New
  pure helper `reorderStages(steps, from, to)` lives next to
  `validatePipelineStages` and rebases QA `retryTargetStage` indices via
  a permutation map (covered by 11 unit tests; same helper now also
  powers the list-view up/down arrows, fixing a latent bug where
  pre-existing arrows did not rebase retry pointers). Decided not to
  pull in `@xyflow/react` — the hand-rolled SVG was already polished
  and a 50KB dep for one feature wasn't worth it.
- **Auto-discovery — typed-contract follow-up (2026-04-26).** Channel
  `isEnabled(config)` hook is now typed against `Config` instead of
  `unknown` — the four overrides (telegram/slack/whatsapp/teams) drop
  their `(config as { … })` casts. Tool `BaseTool.initialize()` audited:
  no subclass overrides it; the lifecycle was already uniform. Variance
  lives on `checkAvailability()` (10+ overrides), which is the
  intended extension point. New `is-enabled.test.ts` locks the contract
  for each channel.
- **Roadmap "Now" sweep (2026-04-26).** Six in-flight items audited
  against actual code; five closed. Done:
  - **Auto-discovery (tools + channels).** `discoverTools()` is wired
    into `registerBuiltinTools()` and called at boot; channels load via
    `initializeChannels()` → `discoverChannels()` with `isEnabled(config)`
    guards. Roles already had the drop-folder pattern. Folder-add is
    the new norm. Typed-contract polish moved to "Now".
  - **Swarm Phase 3 polish — complete.** `swarm.budget_warning` event
    emits at 80% of token cap (with channel reaction). `CLIAgentWorker`
    constructor now accepts `parentSignal` and chains abort cascades
    same as `AgentWorker`; `cascade-cancel.test.ts` covers both.
    `guardInput` runs on raw `taskBrief` and inherited `parentSummary`
    BEFORE composition (defense-in-depth before the existing
    post-compose guard).
  - **Source attribution everywhere.** New `appendSources()` helper +
    `sources?: string[]` on `ResponseMetadata`. Expert sessions
    (worker-spawner) and pipeline stages (pipeline-manager, both
    runPipeline + runStages paths) now emit a `_Sources: …_` footer
    consistent with `directResponse` and the root agent path.
  - **Per-channel `/clear` semantics.** Already shipped end-to-end;
    new unit test coverage in `commands.test.ts` verifies (a)
    webchat/tui/web/ide return the `[clear]` UI signal, (b)
    telegram/slack/whatsapp/teams preserve transcript text, (c)
    `clearedAt` is set with valid ISO-8601 and merges with existing
    context, (d) `compactedSummary` is wiped, (e) `/cls` and `/reset`
    aliases work.
  - **Cross-session aggregation hardening.** Migration `0028` adds a
    unique partial index on `sessions(user_id, channel_type, channel_id)`
    where `status = 'active' AND channel_type IN
    ('telegram','slack','whatsapp','teams','discord')`. Prevents
    concurrent active rows per conversation. Existing
    `findAllByUserAndChannel(...)` cross-restart aggregation untouched.
  - **Pipeline DAG view — bidirectional editing complete.**
    `PipelineGraph` now accepts `editable`, `onDeleteStage`, and
    `onInsertAfter` (in addition to `onSelectStage` / `selectedIndex`).
    The graph renders inline `+` between stages, a leading `+` above
    the first stage, a trailing `+` after the last, and a delete `×`
    on each stage. `TemplateEditor` toggles between list and graph,
    both views write to the same `steps` state — edits in either
    surface re-render the other. Insert and delete re-base QA
    `retryTargetStage` indices automatically, and a new
    `validatePipelineStages()` helper surfaces all problems in one
    pass on save (cycles, forward-reference QA targets, missing
    required fields, sub-1 maxRetries). Native drag-to-reorder on
    the canvas remains "Now".

- **v0.1 release audit pass (2026-04-26).** Provider error-handling pass:
  every model provider now surfaces failures as `ClassifiedError` with
  `providerHint`. Fixed silent `{}` fallback on malformed tool-call JSON
  (now throws `TOOL_CALL_INVALID` so the retry loop kicks in). Wrapped
  `Voyage`'s plain `Error` and the 6 router-level rethrows in
  `providers/index.ts`. Agent-worker connection-error fast-path: DNS /
  refused / unreachable host failures emit a user-visible `error` event
  immediately instead of looping retries for ~14s. `.env.docker`
  scrubbed of placeholder-shaped real-looking secrets; redundant
  `web/package-lock.json` removed (Bun is canonical).
- **Swarm — 3-level agent hierarchy (Phases 1+2+3 core).** Root agent →
  Agent → Subagent with `spawn_child` meta-tool, budget cascade (tokens,
  wall-clock, fan-out), call-graph cycle protection, cascade cancel via
  `AbortSignal` tree, escalation (1/Agent lifetime), parallel
  `parallelGroup` fan-out, orphan reaper, per-node `swarm_nodes` schema,
  `swarm.*` gateway events with replay, web `SwarmTree` component.
  Lives under `src/core/swarm/`. New config: `config.swarm.*`.
- **Anti-thrashing session compaction.** `src/core/agent/session-compaction.ts`
  + `CompactionState` on sessions. Pure `decideCompaction` function;
  stall flag cleared only when a pass clears ≥15% savings; hard-ceiling
  safety valve. New config: `config.compaction.*`.
- **Trajectory learning (observer-only).** `src/core/trajectories/` records
  one JSONL line per `handleMessage` run, daily-rolling files under
  `${workspace}/trajectories/YYYY-MM-DD.jsonl`, `trajectory_runs`
  pointer table, `/api/trajectories` endpoint, `scripts/trajectories/compress.ts`
  gzip companion, opt-out via `TRAJECTORY_LOGGING=false`.
- **Skill auto-extension (detector only).** Fingerprint over
  (topic, toolSequence, briefShape), ≥3 occurrences in 14 days →
  `skill_proposals` row, `/api/skills/proposals` CRUD,
  `/skills/proposals` web page. Opt-out via `SKILL_AUTO_EXTENSION=false`.
  Proposals never auto-promote — approval required.
- **MCP circuit breaker.** `src/mcp/circuit-breaker.ts`, closed → open →
  half-open with exponential backoff per MCP server. Wired into the MCP
  bridge, admin reset endpoint, web UI badge.
- **Error Classification Enum.** `src/core/errors/classification.ts`
  with `FailoverReason`, `RecoveryAction`, `ClassifiedError`, and
  `classifyError()` helper. All 8 model providers (openai, anthropic,
  gemini, deepseek, openrouter, cli, litellm, voyage, ollama) migrated
  off ad-hoc string matching.
- **Wake-gate cron.** `ScheduledTask.wakeGate` (`command` / `http` /
  `tool`) evaluated just-before-run; failing gate emits
  `skipped_by_wakegate` event instead of executing.
- **Exit-code semantics for shell.** `src/tools/shell/exit-code-semantics.ts`
  maps known "normal non-zero" codes (grep=1 "no match", diff=1 "files
  differ", test=1 "false") to semantic labels so the agent stops
  reporting them as errors.
- **Tool preview extraction.** `src/core/tool-preview.ts` — extensible
  `ToolHandler.previewFn` / `previewParam` for compact UI rendering of
  tool invocations; wired into `agent-timeline.tsx`.
- **KawaiiSpinner + unified diff renderer.** `src/utils/spinner.ts`,
  `src/utils/diff-renderer.ts` — shared TUI helpers with unit coverage.
- **Knowledge-base fail-loud.** `src/core/rag/health.ts` runs startup
  self-check (DB + embedding model + vector write probe);
  `/knowledge/readiness` returns 503 with reasons when KB is not ready;
  web UI banner surfaces the failure.
- **E2E WebSocket suite.** `scripts/e2e/ws-client.ts` and three new
  suites (`gateway-ws.ts`, `expert-routing-flow.ts`,
  `expert-registry-parity.ts`) bring e2e test modules to 26.
- **Scheduler date-bug fix** + previously-skipped test re-enabled.
- **Mobile expert-list rendering fix.** Markdown list format.
- **Integration test scaffolding.** 7 previously-skipped integration
  tests re-enabled against `docker-compose.test.yml`; coverage boost
  for MCP transports and DB storage providers.

### Earlier

- Gateway hub with typed Zod protocol, multi-client auth (session, local, HMAC, API key), connection budgets, rate limiting
- 16 roles, 18 seeded expert definitions, and 22 seeded skills, editable at runtime
- 59+ MCP tools across 19 groups (filesystem, shell, git, browser, web search, Docker, Workspace, M365, GitHub/GitLab, knowledge base, profiles, scheduling, voice, cross-channel messaging, and more)
- Three-tier permission system (ALLOW / ASK / DENY) with rule matchers, pre/post hooks, audit trail
- Three-layer prompt-injection defense (system preamble + 39-pattern input guard + LLM output guard)
- Encrypted vault (AES-256-GCM) with per-tool access control
- Adaptive rate limiting with per-provider semaphores, token-bucket RPM, circuit breaker, automatic failover
- Provider conformance + quality eval suites with cross-model comparison
- Red-team test plugins (5 attacks, 49 cases) covering prompt injection, role confusion, tool misuse, data leakage, off-topic drift
- 112+ E2E API tests (26 test modules), 855+ unit tests
- Pipeline templates DB-driven; QA retry loops; structured handoff context documents
- Browser extension for human-in-the-loop control of the user's real Chrome
- TUI with Ink, permission prompts, cost tracking, paste markers, file path completion
- WhatsApp Cloud API channel with HMAC verification and message dedup
- WebAuthn passkeys, TOTP 2FA, JWT sessions, HttpOnly cookies

---

## How to influence the roadmap

- **Open an issue.** Describe the problem first, then your proposed solution. We optimize for understanding the problem, not for the cleverness of the fix.
- **Send a PR.** For items marked **Help wanted**, jump in. For everything else, the issue-first rule from [CONTRIBUTING.md](./CONTRIBUTING.md) applies.
- **Argue.** If you think a roadmap item is wrong, say so with a real argument. The roadmap is a current bet, not a contract.
