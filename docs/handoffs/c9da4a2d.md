# c9da4a2d — Dark root prompt composition and tool registration for AgentService turns

## Scope

The Rust `AgentService` now composes a personal root turn the way Node's
`runRootAgent` does (dark port, no `native-routes.json` change):

- `rust/crates/octipus-agent/src/service/compose.rs` ports the `PromptBuilder`
  tiers with `freezeDrift`, `splitBasePrompt`, part categorization, the
  `withoutOffModules` filter for `<!-- module:x -->` and `<!-- cap:x -->`
  markers, the default persona block, the delegation policy, output and spoken
  directives, the workspace listing, `selectCoreToolIds`,
  `stickyCoreToolIds`, `selectLane`, the composition measurement
  (`promptComposition`, chars/4) and the native conversation prefix
  fingerprint. `ComposingFactory` implements `RootAgentFactory` with it.
- `src/service/root_tools.json` is the root's registered tool set recorded
  from Node by `tests/root-tools-peer.ts` (142 general-role tools, the
  discovery pair, the lite or full meta-tools, `capabilities`, the worker
  globals and `codemode`). The root advertises the same 15 definitions Node
  advertises on a fresh install (codemode compaction and the `requires`
  capability filter are ported); the registered count is 153 as in Node.
- `AgentService::run_turn` stores `promptContext` and `promptComposition` on
  the user row, patches the session context (`toolGroups`, `staticPrompt`),
  sets the turn's topic to the selected lane, writes the
  `native_conversation` snapshot after a successful turn, and records the
  context fill that `session.stats` publishes as `contextTokens` and
  `contextWindow`.
- `SessionStore` gains `MessageCursor` (id and createdAt from
  `create_message`) and `patch_context_if_generation`.
- `tests/agent_service_pg.rs` compares messages, sessions and agents rows with
  Node's without the `promptComposition`, `promptContext`, `context`,
  `native_conversation` and `topic` exclusions (clocks are masked; the
  fingerprint is checked as 32 hex then masked). Only `agents.duration_ms`
  stays excluded, as before.
- `tests/agent_service.rs` drops the `without_context_fill` cut: the
  Node-recorded chat and steer replays run on `ComposingFactory` and match
  Node's `session.stats` including `contextTokens` 6976 and 6937. The steer
  replay strips the two composition keys from the stored rows because Node's
  recorder (`agent-service-record-peer.ts`) strips them from its fixture; the
  test asserts that the keys are present and checks the token total.

## Deviations from Node

- Tool executors are not wired: every catalog tool answers
  `Tool "<name>" is not available on this backend yet.` until its group's
  native handler replaces the entry. Definitions, advertisement and
  measurement match Node.
- The native conversation snapshot stores the user message and the final
  assistant reply, not tool-call intermediates.
- No history sections are measured (`historyTokens` 0); the ported turns
  start with an empty history, as the recorded ones do.
- The decision-model lane path, the small-model capability cap, spaces, dev
  mode, memory recall, inline UI and learned skills are not ported. The
  persona is the default preset only.
- The context-fill map keeps the last 200 sessions (Node keeps one entry per
  live session).

## Gate record

`HEAD` before commit: `b430853c` (changes in the commit that adds this file).
Run from `rust/`, `OCTIPUS_LANE_ID=c9da4a2d`:

| Command | Exit | Result |
|---|---|---|
| `cargo fmt --all --check` | 0 | |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `scripts/gate-run.sh start -- cargo nextest run -p octipus-agent --no-fail-fast` (run `20261208T204410Z-2139483-9839`) | 0 | 347 passed, 7 skipped, cleanup ok |

The full workspace suite was not run (implementation stage, D11).

## Known-issue candidates

None.

## Parked follow-ups

- `src/service/compose.rs`: wire native tool executors per tool group as their ports land (owner: the tool-group port items).
- `src/service/mod.rs`: native conversation snapshot without tool-call intermediates.
- `src/service/compose.rs`: decision-model lane selection, small-model capability cap, spaces, dev mode, memory recall, inline UI and learned skills sections.
- `src/service/compose.rs`: persona presets other than the default.
- `tests/agent-service-record-peer.ts`: re-record the steer rows with the composition keys masked instead of stripped, so the replay compares them too.
