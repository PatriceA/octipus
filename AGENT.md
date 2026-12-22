# AGENT.md

Guidance for AI coding agents (Claude Code, Cursor, Codex, etc.) working in
this repo. This is the canonical agent-instructions file (the `AGENT.md`
convention) — committed so it travels with the codebase, no per-machine setup.
It replaces the former `CLAUDE.md`; put agent guidance here going forward.
Note: Claude Code auto-loads `CLAUDE.md`, not `AGENT.md` — to auto-inject this
file there, add a one-line `CLAUDE.md` containing `@AGENT.md`.

> Read [DESIGN.md](./DESIGN.md) and [CONTRIBUTING.md](./CONTRIBUTING.md) before
> making non-trivial changes. The principles in those documents override
> anything ambiguous here.

---

## What this repo is

Octipus is a self-hosted AI workspace. The Rust backend handles HTTP,
WebSockets, agents, tools and background jobs. The `octipus-mcp` binary serves
MCP. PostgreSQL with pgvector holds application data. The backend and runtime
image operate without Node. Node is used for client tooling and for the
frozen conformance reference.

Read the [Rust crate guide](rust/README.md),
[development guide](docs/DEVELOPMENT.md), [testing guide](docs/TESTING.md)
and [Rust checks and D14 rule](AGENTS.md).

## House rules (must follow)

These come from `DESIGN.md`. They are not negotiable on a normal PR — if you
think you need to break one, open an issue first.

1. **Fail loud.** No silent fallbacks. If a tool errors, surface it. No
   `try { … } catch { /* swallow */ }`. If you must catch, log the reason.
2. **No hardcoded models.** Never write `model: 'gpt-4o'` in source. Bind to
   a topic and resolve through the model registry. Unbound
   topic ⇒ throw at spawn time (fail-loud). Default fallback applies ONLY
   to the root agent, never to worker topics.
3. **One job per role.** A role branching on flags to do five things is five
   roles. Tool allowlists are minimal — no wildcards.
4. **Typed contracts at handoffs.** Every role has an input shape and a
   typed deliverable. Pipeline stages: stage N output = stage N+1 input.
5. **Channels are adapters.** New per-channel logic that can't go through
   the gateway is wrong — fix the gateway. Available channels: Telegram,
   Slack, Teams, WhatsApp, WebChat, TUI, Voice, MCP. NO Discord.
6. **Don't edit the `SECURITY_PREAMBLE`** without an issue and an argument.
7. **No duplicated types** across clients. Reuse shared definitions and keep public contract changes in `contract/`.
8. **No `any` in new code.** Existing `any`s are tech debt — clean as you
   touch, don't add more. (`noExplicitAny` is off in lint but enforced in
   review.)
9. **No feature flags** for work you'll finish next week. Ship it or don't.
10. **No `.env` / secrets in commits.** Ever. `git diff --cached` before push.
11. **Fix every bug you find.** A bug or failing test met on the way is fixed
    in the same session, in its own commit with a test that fails without the
    fix, whether or not your change caused it. "Not from this change" and
    "already on `main`" are not reasons to leave it. This is the one exception
    to "one thing per PR": the fix rides along as a separate commit. If it is
    an environment gap rather than a repo bug (a missing browser, a tool CI
    installs), say so and show it passes once provided. If a fix is too large
    or too risky to do now, open an issue, link it in the PR, and say so; never
    drop it silently.

## Tests inside pipeline lanes

A pipeline lane removes everything it started when a stage ends and when the
lane finishes (`rust/crates/octipus-agent/src/lane_teardown.rs`). It stops processes that run
in or reference the lane worktree, and Docker containers and networks labelled
with the lane id. When `OCTIPUS_LANE_ID` is set, label every container and
network a test starts with `--label octipus.lane=$OCTIPUS_LANE_ID`. Unlabelled
containers are not cleaned up. Do not start background services that a later
stage expects to find still running; each stage starts what it needs.

## Workflow expectations

- **Branches:** `fix/...`, `feat/...`, `docs/...`, `refactor/...`. A branch
  your session was given (`claude/...`, `ccr-...`) keeps its name. One logical
  change per PR; reuse a session branch for the next PR only after the
  previous one merged.
- **Commits:** imperative summary (`fix classifier crash`, not `fixed`), blank
  line, body explaining the *why*.
- **One thing per PR.** Refactor + feature in the same PR = two PRs.
- **Stacked PRs — mind the merge order.** When PR B's base is another feature
  branch A (not `main`), GitHub does **not** retarget B to `main` when A merges.
  If you merge A→`main` and then hit "merge" on B, B merges into A's (now
  orphaned) branch, **not** `main` — its content silently never lands on `main`.
  Two safe options: (a) retarget each child PR's base to `main` and merge the
  stack **bottom-up** (A, then B rebased on `main`, …); or (b) since the
  top-of-stack branch already contains the whole stack, merge `main` into it
  (so the diff is only the new work) and land that one branch into `main`.
  Either way, **verify it actually landed**: `git cat-file -e origin/main:<a
  file from each PR>` after merging. (This has bitten us more than once.)
- **Tests:** add coverage for changed behavior and regression tests for bug
  fixes. Use [Testing](docs/TESTING.md) to select the relevant Rust, client,
  and conformance checks. Report exact commands and observed results.
- **Before declaring done:** update affected contracts and documentation.
  Add an Unreleased entry to [CHANGELOG.md](CHANGELOG.md) for user- or
  operator-visible changes. Exercise UI changes in a browser.

- **PR description:** why, what changes (defaults and migrations included),
  limits, and validation with exact commands and counts — see
  [CONTRIBUTING.md](./CONTRIBUTING.md#pr-description).
- **Fix what you find:** house rule 11. A review finding in code you did not
  write is a bug you found.
- **Don't reformat** files you aren't otherwise touching. Biome's formatter is
  off on purpose.

## Adding components

Follow the existing implementations in the [Rust workspace](rust/README.md).
Use [Development](docs/DEVELOPMENT.md#change-a-backend-component) for tools,
routes and migrations. Use [Voice](docs/VOICE.md) for speech model bindings
and client behavior.

## Things to avoid

- Adding a dependency for something doable in ~20 lines.
- Catch blocks without logging.
- New `// TODO` / `// FIXME` without a linked issue number.
- Commented-out code (delete it — git remembers).
- Silent error coercion at boundaries; reject malformed input with a specific
  message.
- Bypassing the permission system "just for now". Fail loud, surface the ask.

## Where to look first

| Area | Source |
| --- | --- |
| Agent runs and pipelines | [octipus-agent](rust/crates/octipus-agent/src) |
| Agent routing and model providers | [octipus-agent](rust/crates/octipus-agent/src), [octipus-models](rust/crates/octipus-models/src) |
| Permissions and tools | [octipus-security](rust/crates/octipus-security/src), [octipus-tools](rust/crates/octipus-tools/src) |
| Database | [SQL migrations](rust/crates/octipus-db/migrations) |
| HTTP | [Native inventory](rust/crates/octipus-api/native-routes.json), [OpenAPI](contract/openapi.json) |
| Gateway and MCP | [WebSocket schema](contract/ws-messages.schema.json), [MCP contract](contract/mcp-tools.json) |
| Architecture | [Agent architecture](docs/AGENT-ARCHITECTURE.md) |

## When in doubt

0. Read `docs/plans/product-consolidation-2026-09.md` for current improvement
   priorities and `docs/AGENT-ARCHITECTURE.md` for current execution behavior.
   The rebuild plan records historical decisions; re-check its findings against
   the implementation before using them as a description of current behavior.
1. Search `docs/` for an existing doc on the area.
2. Look at a sibling implementation (existing role, tool, channel) and follow
   the same shape.
3. If the answer still isn't obvious, ask in the PR / issue rather than
   guessing — wrong abstractions are expensive here.

**Last updated 2026-12-21.** Checked source and contract references. Runtime tests were not run.
