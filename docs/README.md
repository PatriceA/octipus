# Octipus Documentation

The map for everything under `docs/`. Start with **Getting Started**, then jump to the area you need. For repo-wide context see the top-level [`README.md`](../README.md) and [`AGENT.md`](../AGENT.md).

Current improvement sequence: [Product consolidation](plans/product-consolidation-2026-09.md).
Phases 1–4 are implemented; live-provider measurements and the broader execution
review remain open in the [status report](reports/consolidation-2026-09-10.md).
The current execution reference is [Agent Architecture](AGENT-ARCHITECTURE.md).

## Getting Started

| Doc | What it covers |
|-----|----------------|
| [INSTALLATION.md](INSTALLATION.md) | Supported runtime, installer, manual setup, upgrades, and desktop prerequisites. |
| [CONFIGURATION.md](CONFIGURATION.md) | Environment variables, ports, Docker services, and the settings you set before first boot. |
| [CONFIGURATION-PRECEDENCE.md](CONFIGURATION-PRECEDENCE.md) | How `.env` (first-boot seed), the DB `settings` table, and the vault interact — and why the DB wins at runtime. |
| [DOCKER.md](DOCKER.md) | Running Octipus and its services (Postgres, Ollama, LiteLLM) with Docker. |
| [SMALL-MODELS.md](SMALL-MODELS.md) | Local text-model setup, embedding requirements, and capability limits. |

## Channels

| Doc | What it covers |
|-----|----------------|
| [CHANNELS.md](CHANNELS.md) | Telegram, Slack, Discord, Mattermost, Teams, WhatsApp, and WebChat setup — where each setting lives (vault / DB / `.env`-seed), account linking, and troubleshooting. |
| [WEBHOOKS.md](WEBHOOKS.md) | Receiving inbound events (GitHub, GitLab, generic) via HMAC-verified webhooks and reacting with agents. |
| [RELAY.md](RELAY.md) | The optional hosted relay: enrolling with an invite, what the relay sees, leaving, and the policy switch. |
| [VOICE.md](VOICE.md) | Hearing and speaking: speech engines (local, cloud, your own server), voices, the live conversation pipeline, and phone calls via Twilio / Telnyx / Plivo. |
| [BROWSER-EXTENSION.md](BROWSER-EXTENSION.md) | The companion browser extension for real-browser control. |

## Providers & Models

| Doc | What it covers |
|-----|----------------|
| [DIRECT-PROVIDERS.md](DIRECT-PROVIDERS.md) | Native provider connections and credentials. |
| [CLI-AGENTS.md](CLI-AGENTS.md) | External CLI workers, sessions, permissions, and failure behavior. |
| [MODEL-ROUTING.md](MODEL-ROUTING.md) | Per-topic primary/backup/executor model bindings, resolution order, and the planner→executor cost split. |
| [LITELLM.md](LITELLM.md) | Routing every model call through a LiteLLM proxy; authentication and the "401 unreachable" fix. |
| [OLLAMA.md](OLLAMA.md) | Running Octipus on Ollama: model sizing, tool support, context length, iGPU, and lazy tool discovery. |
| [CUSTOM-PROVIDERS.md](CUSTOM-PROVIDERS.md) | Custom OpenAI-, Gemini-, and Anthropic-compatible endpoints that aren't backed by a first-party provider; running your own models with llama.cpp. |
| [EVALUATIONS.md](EVALUATIONS.md) | Model evaluation and provider conformance testing. |
| [CAPABILITY-COMPARISON.md](CAPABILITY-COMPARISON.md) | Feature-by-feature comparison against other platforms. |
| [OPENCLAW-COMPARISON.md](OPENCLAW-COMPARISON.md) | Feature, quality, and architecture comparison vs OpenClaw, with gap analysis. |

## Features

| Doc | What it covers |
|-----|----------------|
| [WAYS-TO-WORK.md](WAYS-TO-WORK.md) | Chat, pipeline, to-do, goal or schedule: which one to use for what. |
| [SPACES.md](SPACES.md) | Personal and shared spaces, access, registration, and personal models. |
| [PROJECT-CONNECTIONS.md](PROJECT-CONNECTIONS.md) | MCP servers that the agents of a shared space read from and propose changes to, with a practice server. |
| [MONITORS.md](MONITORS.md) | Scheduled checks and their delivery behavior. |
| [WORK-PLANS.md](WORK-PLANS.md) | Visible execution plans, proposals, and feedback in web and terminal clients. |
| [CHAT-COMMANDS.md](CHAT-COMMANDS.md) | The `/`-commands available in chat (skills, think, persona, compact, …). |
| [RAG.md](RAG.md) | The knowledge base: auto-indexing and hybrid (BM25 + vector) search. Also long-term memory retrieval — what goes in the block of user facts every turn, and how it is ordered. |
| [CONTEXT-HOOKS.md](CONTEXT-HOOKS.md) | What is put in front of every agent before it starts (knowledge-base recall, the notes index, context notes), and the numbers on how agents use it, with a recall eval. |
| [CONTEXT-INSPECTOR.md](CONTEXT-INSPECTOR.md) | The chat's Context panel: what each API or CLI agent's measured request was made of, by category, how full the context window is, and the text the model read. |
| [SESSION-MODEL-CONTROLS.md](SESSION-MODEL-CONTROLS.md) | Session-only CLI model and reasoning effort, topic/agent scope, pipeline launch boundaries and context reuse. |
| [MISSION-CONTROL.md](MISSION-CONTROL.md) | Mission control: every agent run of the day and what started it (chat, another agent, heartbeat, schedule, webhook, pipeline, Companion). |
| [KNOWLEDGE-GRAPH.md](KNOWLEDGE-GRAPH.md) | Notes, `[[wikilinks]]`, authored edges, graph traversal, Obsidian/Canvas interop. |
| [DOCUMENTS.md](DOCUMENTS.md) | Document ingestion, OCR, management, and exporting a deliverable as .docx / .xlsx. |
| [DATA-TOOLS.md](DATA-TOOLS.md) | Read-only SQL against a registered database or a workspace CSV, and how a connection is registered. |
| [ENRICHMENT.md](ENRICHMENT.md) | Deep research (the Research example plugin), tasks, email triage, and the web-read fetch behind the Reader example plugin. |
| [EMAIL-TRIAGE.md](EMAIL-TRIAGE.md) | Email triage with a small local decision model: the questions, the confidence gate, the training set, and calibrating it (backlog labelling, review, fitted thresholds). |
| [INLINE-UI.md](INLINE-UI.md) | Interactive answers: small widgets inside a reply in the web chat and rooms — how they are written, isolated, saved as artifacts and switched off. |
| [ARTIFACTS.md](ARTIFACTS.md) | Live hosted HTML artifacts produced by agents. |
| [ARTIFACTS-COOKBOOK.md](ARTIFACTS-COOKBOOK.md) | Worked examples and recipes for building artifacts. |
| [HOOKS.md](HOOKS.md) | Event hooks and scheduled / recurring tasks. |
| [ONBOARDING.md](ONBOARDING.md) | The setup guide on the home page: use cases, questions, what it sets up and how. |
| [HEARTBEAT.md](HEARTBEAT.md) | Proactive periodic checks for due tasks and notifications, with per-user standing instructions. |
| [CASES.md](CASES.md) | Cases ("Vorgänge"), contacts and follow-ups: the shared records business modules build on, who sees them in a space, the `cases` tool and the API. |
| [RECORDS.md](RECORDS.md) | Record types with fields a business defines, records validated against them, and public form links that save a record (and open a case) without sign-in. |
| [MAIL.md](MAIL.md) | Mailboxes over IMAP, POP3 and SMTP: personal and functional (shared) mailboxes, the sync, drafts and approved sends, and which hosts an account may use. |
| [CALENDAR.md](CALENDAR.md) | The Google and Microsoft 365 calendar page, confirmed event changes, and calendar access for agents. |
| [GUEST-LINKS.md](GUEST-LINKS.md) | Read-only links to one of your chats for someone without an account, ending after at most 24 hours; guests' messages wait for you to send or dismiss them. |
| [plans/modules.md](plans/modules.md) | Design: a lean core (the agent runner and dock) and modules a profile switches on; what is core, the first modules, how off is enforced. |
| [plans/tui-modernization.md](plans/tui-modernization.md) | Plan: the terminal chat and editor — audit findings, whether to stay on pi-tui, the screen and selection model, and the phases. |
| [plans/ecosystem-learnings-2026-11.md](plans/ecosystem-learnings-2026-11.md) | Plan (after the Rust port): what to take from T3 Code, Orca, OpenBot, OpenMausBot and Hermes Agent — provider terms and subscription logins, agent runtimes (Codex app-server, ACP), Companion, connectors, adoption, business. |
| [plans/store-plugins-and-core-extensions-2026-11.md](plans/store-plugins-and-core-extensions-2026-11.md) | Plan: bringing the plugin store onto the Rust host, store plugins from the Hermes plugin catalog (Home Assistant, board views, Composio, audio, search, Apify, Snyk, Spotify), the host API extensions they need, and core features (video and podcast notes, OTLP restore, secretary mode, output compaction, signed receipts); with the Hermes top 50. |
| [plans/harness-adapters-local-models-2026-12.md](plans/harness-adapters-local-models-2026-12.md) | Plan: adapting local open-weight models to the Octipus harness with LoRA adapters — measure released adapters now (Phase 0), full-trace trajectories, and, if that pays off, Octipus as an RL training harness. |
| [plans/workspace-projects-2026-12.md](plans/workspace-projects-2026-12.md) | Plan: personal workspaces as projects — a home with the Companion conversation and grouped threads, light threads, workspace instructions and repositories, a worktree per coding thread, schedules per workspace, pull request tracking, and quick workspace switching on the web and in the mobile app. |
| [plans/steering-v2-2026-11.md](plans/steering-v2-2026-11.md) | Plan (after the Rust port): messages sent while a CLI turn runs — three-state steer result, capability contract, durable editable queue, composer UX, Codex and Claude delivery; with a five-app comparison. |
| [PROTECTION-LEVELS.md](PROTECTION-LEVELS.md) | Protection levels 1-4 on documents, cases, records and mail (unclear = 4): where they come from, who may change them, and what they will decide (privacy gateway). |
| [BACKUP.md](BACKUP.md) | Daily backups of the database (with the vault) and the workspace files, checked by loading them back; retention, the admin API and restore. |
| [MODULES.md](MODULES.md) | The core and the modules an install switches on (cases, mail, scan folders, protection levels); Settings → Modules and the API. |
| [SCAN-FOLDERS.md](SCAN-FOLDERS.md) | Scan folders: server directories a scanner or fax service drops files into, filed into the documents of a personal or space scope. |
| [PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md) | Plugin packages: out-of-repo connections that run as their own fenced-in MCP server, with declared tool effects, settings and vault secrets. The example plugins are in [`rust/plugins`](../rust/plugins/README.md); your own plugins live outside the repository. |
| [PLUGIN-DATA-ACCESS.md](PLUGIN-DATA-ACCESS.md) | User and agent troubleshooting: approve supported data levels and trusted connections in Settings, keep the existing conversation, and recover after plugin updates without editing signed files. |
| [TASK-BOARD.md](TASK-BOARD.md) | The work board on the To-dos page: assignees, checkout leases, comments, dependency wakeups, the audit trail, and role agents that work their tasks. |
| [SPEND-BUDGETS.md](SPEND-BUDGETS.md) | Dollar spend budgets per user, role or workspace: warn and pause, what users see, and the admin screen. |
| [PLUGINS.md](PLUGINS.md) | Deprecated host-side plugins (`~/.octipus/legacy-plugins`) and in-process extensions (`~/.octipus/extensions`); neither loads from the Octipus checkout. |
| [MCP-INTEGRATION.md](MCP-INTEGRATION.md) | Connecting external MCP servers (client side) with lazy tool discovery. |
| [MCP-SERVER.md](MCP-SERVER.md) | The standalone MCP server Octipus exposes to CLI models. |
| [PROFILES.md](PROFILES.md) | People & profiles. |
| [PROMPTING.md](PROMPTING.md) | Prompting guidance, including the root agent persona. |
| [DESKTOP.md](DESKTOP.md) | The native desktop client (Tauri): thin-client connection to any backend, installation, and configuration. |

## Architecture

| Doc | What it covers |
|-----|----------------|
| [AGENT-ARCHITECTURE.md](AGENT-ARCHITECTURE.md) | The root agent → agent → subagent swarm model and how a message becomes work. |
| [EXECUTION-RELIABILITY.md](EXECUTION-RELIABILITY.md) | Execution outcomes, persistence, and reliability boundaries. |
| [ACTION-RECOVERY.md](ACTION-RECOVERY.md) | Failed actions and recovery controls. |
| [CHAT-CONTINUITY.md](CHAT-CONTINUITY.md) | Conversation continuity across turns and clients. |
| [SESSION-LEARNING.md](SESSION-LEARNING.md) | Session learning and review of reusable guidance. |
| [FLOW-GUARD.md](FLOW-GUARD.md) | Execution flow checks and their limits. |
| [SWARM-RELIABILITY.md](SWARM-RELIABILITY.md) | Swarm receipts, scorer gates, and the crash-resume ledger. |
| [LANE-ROLE-SKILL-ROUTING.md](LANE-ROLE-SKILL-ROUTING.md) | How a request picks a role, a model lane, and its skills. |
| [SKILL-EXCHANGE.md](SKILL-EXCHANGE.md) | Exporting and importing skills as signed JSON bundles (or a SKILL.md): preview, trust settings, collisions; browsing static skill registries and the index format. |
| [POLICY.md](POLICY.md) | The managed policy file: locking settings, turning off chat bots and browser tools, capping vendor CLIs' permission mode, and `octi policy check`. |
| [AGENT-PACKAGES.md](AGENT-PACKAGES.md) | One file with a persona, roles, skills, connectors, schedules and sample tasks: what it may hold, the warnings, and installing. |
| [TOOL-ROUTING.md](TOOL-ROUTING.md) | How roles expose tools and resolve models for agents. |
| [MULTI-REPO.md](MULTI-REPO.md) | Working across a suite of repos: the repo registry, dependency graph, and how agents navigate it. |
| [API.md](API.md) | REST + WebSocket API reference, and how to get an API token. |
| [architecture/gateway.md](architecture/gateway.md) | The gateway WS hub and command registry. |
| [architecture/MULTI-USER.md](architecture/MULTI-USER.md) | Multi-user model and per-user isolation. |
| [architecture/TUI-EDITOR.md](architecture/TUI-EDITOR.md) | The TUI code editor internals. |

## Development

| Doc | What it covers |
|-----|----------------|
| [DEVELOPMENT.md](DEVELOPMENT.md) | Project layout, commands (`octi`, `npm run …`), and how to add tools, skills, and roles. |
| [TESTING.md](TESTING.md) | Unit, integration, E2E, and web test suites. |
| [QA.md](QA.md) | The checklist before a release: what only a person and real services can show. |
| [OBSERVABILITY.md](OBSERVABILITY.md) | Prometheus metrics, run correlation, and logging. |
| [guides/channel-adapter.md](guides/channel-adapter.md) | Guide: writing a new channel adapter. |
| [guides/harness-fit.md](guides/harness-fit.md) | Guide: measuring whether a harness adapter helps a local model in Octipus. |
| [guides/tui.md](guides/tui.md) | Guide: the TUI client. |
| [guides/todos-notes-today.md](guides/todos-notes-today.md) | Guide: to-dos, notes and the Today page as a daily driver (note lines made to-dos, linked notes, what agents see). |
| [guides/small-business.md](guides/small-business.md) | Guide: a small company's inbox, ideas and approvals on autopilot (heartbeat, inbox watch, role agents, pipelines). |
| [CHANGELOG.md](CHANGELOG.md) | Release history. |

## Troubleshooting

| Doc | What it covers |
|-----|----------------|
| [TROUBLESHOOTING.md](TROUBLESHOOTING.md) | Diagnosing connection, auth, model, and delivery issues; `octi doctor`. |

## Keeping the website aligned

Shared reference pages are published from this repository with
`scripts/sync-website-docs.mjs`. Edit the
repository guide, then sync it into the Astro website checkout:

```bash
node scripts/sync-website-docs.mjs /path/to/octipus-website
node scripts/sync-website-docs.mjs /path/to/octipus-website --check
npm --prefix /path/to/octipus-website run build
```

The page map (`scripts/website-docs-map.json`) preserves existing website URLs
and adds missing feature guides. The sync rewrites relative documentation links
to website routes; source and historical references link back to GitHub. Generated
pages use Markdown rather than MDX so code examples remain literal. Do not edit
the generated website copies directly. Website-only quick-start, runtime, security,
pipeline, tools, and web UI guides still need a code review when behavior changes.
Release notes and historical plans remain snapshots, not current feature references.

A successful sync check proves the shared text matches; it does not verify the
implementation or publish the website. Build and deploy the website separately.
