For supported runtime requirements and the complete user setup, see [Installation](docs/INSTALLATION.md).

# Contributing to Octipus

> **Note.** Parts of this doc were drafted fast to get the public release out the door. If you have the time and taste to rewrite any of it more cleanly, a PR that improves the writing is as welcome as one that fixes a bug.

Thanks for even considering it. Octipus is opinionated, moves fast, and every external eye makes it better. This document covers setup, repo layout, and rules of engagement for pull requests.

If anything in here is wrong, unclear, or out of date, that is itself a bug — open an issue.

---

## Before you start

- **Read [DESIGN.md](./DESIGN.md).** Design principles are not decoration. Every PR runs through them. If a change fights one, it gets reshaped or dropped.
- **Check the [roadmap](./ROADMAP.md), open issues and [`docs/plans/`](docs/plans/).** Someone may already be working on it; in-flight designs are written up in `docs/plans/` before they land. Ask first for large changes.
- **Small changes: open a PR.** Typos, doc fixes, obvious bugs, missing error messages. Go.
- **Medium / large changes: open an issue first.** Describe what and why. Wait for a thumbs up. Protects your time — no one likes closing a 500-line PR because the approach doesn't fit.

---

## Getting set up

Use the [development guide](docs/DEVELOPMENT.md) to build the Rust workspace,
start a local backend and install the client dependencies. See
[Testing](docs/TESTING.md) for the frozen reference, focused checks and CI gates.

## How to add a role or skill

Follow the role and prompt examples in the [agent crate](rust/crates/octipus-agent).
Use the [API](docs/API.md#skills) to create and inspect skills. Shipped seed
data lives in [`contract/seeds.json`](contract/seeds.json).

## How to add an MCP tool

Follow an existing group in [`octipus-mcp`](rust/crates/octipus-mcp/src),
check the schema and group definitions in the [MCP contract](contract/mcp-tools.json),
and exercise the change with the crate and conformance tests.

## Commit, branch, PR

- **Branch naming:** `fix/short-desc`, `feat/short-desc`, `docs/short-desc`, `refactor/short-desc`. Branches created by a coding-agent session (`claude/…`, `ccr-…`) keep their generated name. One logical change per PR; a branch reused for a follow-up PR starts after the previous one merged.
- **Commit messages:** short imperative summary line ("Fix classifier crash on empty input", not "Fixed"), blank line, body explaining the *why*.
- **One thing per PR.** A refactor and a feature in the same PR is two PRs. Stacked PRs: see [AGENT.md](./AGENT.md#workflow-expectations) for the merge order.
- **Fix every bug you find** ([house rule 11](./AGENT.md#house-rules-must-follow)). A bug or failing test you meet is fixed in the same session, in its own commit with a test that fails without the fix, whether or not your change caused it. This is the one exception to "one thing per PR". An environment gap is reported as one; a fix too large for the session becomes a linked issue.
- **Link the issue.** `Closes #123` in the PR body if applicable.
- **AI-assisted work is welcome; you own it.** Most changes here are written with coding agents ([AGENT.md](./AGENT.md) is their guide). The person opening the PR reads the diff, runs the checks, and claims only what was verified. Keep the agent's attribution footer.

### PR description

There is no template; recent PRs follow this shape:

- **Why** — the problem or gap, in a few sentences.
- **What changes** — behavior, not a file list; include migration or default changes operators must know.
- **Limits** — what is not covered, not run, or deliberately left out.
- **Validation** — the exact commands and their counts (tests passed/skipped, eval scores including failures), browser or live checks, and anything CI could not run. "Eval not run: needs a live model" is a valid line; a silent omission is not.

### PR checklist

- [ ] Affected checks pass locally (see [Testing](docs/TESTING.md))
- [ ] New code has tests; a bug fix has a test that fails without it
- [ ] Every bug or failing test found on the way is fixed in its own commit (or is an explained environment gap, or a linked issue)
- [ ] Changes to HTTP, WebSocket or MCP interfaces are reflected in the corresponding contract and conformance coverage
- [ ] User- or operator-visible changes have an entry under `## Unreleased` in `CHANGELOG.md`, and the affected docs are updated
- [ ] Routing, prompt, role or tool-selection changes report their eval results (or say why none ran)
- [ ] Public functions/types have one-line docs where useful (no essays)
- [ ] No unrelated formatting churn
- [ ] No commented-out code
- [ ] No `TODO` / `FIXME` without a linked issue
- [ ] No secrets in commits (scan with `git diff --cached` before pushing)

---

## Cutting a release

The [release workflow](.github/workflows/release.yml) runs for `v*` tags
and can be dispatched for an existing tag. Curate the versioned entry in
[CHANGELOG.md](CHANGELOG.md) before tagging. The workflow extracts release
notes from that file and creates the GitHub Release with the Windows sandbox
binary and its checksum. The workflow compares the tag against the root
package version. Use the existing tag
when recovering a failed release workflow.

## Lint policy

Rust uses Clippy with warnings denied. The TypeScript clients use Biome through `npm run lint`. The advisory rules deliberately disabled:

- **`noExplicitAny`** — off in lint, but **no new `any` casts** in PRs (review enforced). Existing `any`s are tracked technical debt; clean as you touch.
- **`noEmptyBlockStatements`** — off; we have a stricter manual policy from `DESIGN.md` ("fail loud — log every catch").
- **`useAwait`** — off; abstract base methods are marked `async` for subclass uniformity.

Active rules that must pass:

- `noUnusedVariables`, `noUnusedImports` (warn) — auto-fixable with `npm run lint:fix`.
- `noUselessCatch` (error).
- `useConst`, `useImportType` (style hygiene).

If you disagree with any of these, open an issue — don't silently re-enable.

## What not to do

- Do not bypass the permission system with a "quick fix". Fail loud, surface the ask.
- Do not add libraries for things doable in 20 lines.
- Do not add silent fallbacks. If the world is broken, say so.
- Do not duplicate types between backend and web. Import shared definitions.
- Do not add feature flags for work you plan to finish next week — ship it or don't.
- Do not check in `.env`, credentials, or private tokens. Ever.
- Do not leave a bug you found because your change did not cause it. Fix it, in its own commit.

---

## Database access pattern

Put shared queries in the [database crate](rust/crates/octipus-db) and
follow the [SQL migration guide](rust/crates/octipus-db/migrations/README.md)
for schema changes.

## Getting help

- **GitHub Issues:** bugs and concrete feature requests
- **GitHub Discussions:** longer-form proposals and design conversations
- **Security:** see [SECURITY.md](./SECURITY.md) — do not file security issues publicly

---

## Ground rules

This project runs on **constructive confrontation**. A 30-minute argument that ends in alignment beats three weeks of polite avoidance that ends in a shipped mess. Not a "nice" culture — a **respectful** one. Read [CODE_OF_CONDUCT.md](./CODE_OF_CONDUCT.md).

Thanks for showing up. The project is better because you did.

**Last updated 2026-12-21.** Checked CI, release and repository paths. The release workflow was not run.
