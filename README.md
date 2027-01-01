<p align="center">
  <img src="docs/images/hero.png" alt="Octipus" width="600">
</p>

# Octipus

A self-hosted AI workspace for projects, knowledge, and connected tools.

[![Octipus on StartupScores](https://startupscores.com/badge/octipus.svg?style=shield&v=combo&theme=dark)](https://startupscores.com/open-source/octipus)

**The backend on `main` runs in Rust.** Octipus serves its web app and API from
the same process. Use it in a browser, through the Tauri desktop app or a
terminal client, or from a connected messaging channel.

- [Install](#install)
- [Upgrade from v0.8.0](#upgrade-from-v080)
- [Architecture](#architecture)
- [Documentation](#documentation)
- [Website](https://octipus.cc)

Octipus is in alpha. The latest published release, [v0.9.0](https://github.com/PatriceA/octipus/releases/tag/v0.9.0),
is the first with the Rust backend and prebuilt install archives. See the
[release notes](CHANGELOG.md#v090--the-rust-backend-2026-12-29).

## Install

**Web search works on the direct Rust server without Docker.** The server can
search and read public articles without a local browser or API key. For
interactive sites it can use Chrome or Chromium on the server. See
[Internet and browser setup](docs/INTERNET.md) for native and Docker options.

### Docker with the web app

Install Git, Docker with Compose v2, and OpenSSL, then run the installer in a terminal.

```bash
git clone https://github.com/PatriceA/octipus.git
cd octipus
bash scripts/install-docker.sh
```

Open [http://localhost:3017](http://localhost:3017) and sign in with the account
you created during setup. Docker builds the web app and starts the Rust backend
and PostgreSQL with pgvector. See the [Docker guide](docs/DOCKER.md) for ports,
volumes, and deployment settings.

### Native install

Install Bash, curl and tar. The installer downloads the release archive for
your platform from [GitHub Releases](https://github.com/PatriceA/octipus/releases),
verifies its SHA-256, puts `octipus`, `octipus-mcp` and the `octi` launcher in
`~/.local/bin` and the web app, migrations and docs in `~/.octipus/app`. It
needs no compiler: about 170 MB of download, 330 MB on disk (before the data directory)
and a few seconds plus the download before setup.

This example uses a running Ollama with a model you have already downloaded.

```bash
curl -fsSL https://raw.githubusercontent.com/PatriceA/octipus/main/scripts/install.sh |
  OCTIPUS_SETUP_PROVIDER=ollama OCTIPUS_SETUP_MODEL='your-installed-model' bash -s -- --quick
```

Release archives exist for Linux x86_64, and when their builds succeed for
ARM Linux and Apple Silicon macOS. Quick setup on Linux x86_64 uses bundled
PostgreSQL with pgvector; elsewhere use an external PostgreSQL instance that
has pgvector. Use WSL2 or Docker on Windows. The browser UI is served at
[http://localhost:3005](http://localhost:3005).

On a platform without an archive, with `--from-source`, or when
`~/.octipus/app` is already a Git checkout, the installer builds from source
instead: that needs Git, a C/C++ toolchain and [Rust](https://rustup.rs),
about 5.5 GB of disk, up to 10 GB of RAM and roughly ten minutes on a fast
machine, and installs no web UI unless `OCTIPUS_WEB_DIST` names a built bundle.
See the [installation guide](docs/INSTALLATION.md) for building from source,
external PostgreSQL, and headless setup.

### Clients and models

After starting a native backend with `octi start`, use `octi open` for the
installed browser UI. `octi tui` opens terminal chat in your current project,
`octi edit` opens the terminal editor, and `octi desktop` starts the optional
Tauri client. Building the web or desktop client and running the terminal
clients uses Node.js. See [client setup](docs/INSTALLATION.md#clients).

In the launcher, open **Sessions** to choose a conversation or start a new one.
Each conversation opens in its own window. Place windows side by side or switch
to Free placement from the dock.

Choose a local provider such as Ollama, a hosted provider, or a separately
authenticated [CLI agent](docs/CLI-AGENTS.md). Local models and remote services
can be configured together. Connected providers and services receive the data
you send them.

## Upgrade from v0.8.0

Follow the [Node-to-Rust upgrade instructions](docs/INSTALLATION.md#upgrading-from-the-node-backend).
Back up the database or data directory together with your existing `.env`.
The native updater imports embedded PGlite data into PostgreSQL and retains the
original data directory as a backup. After upgrading a native Rust installation,
use `octi update` for subsequent updates.

## What you can do

- **Work with agents.** Use a chat for interactive work, delegate to specialist
  agents, or run staged pipelines with approvals and parallel plan items.
- **Bring work and knowledge together.** Organize projects in workspaces and
  shared spaces. Search indexed documents and link notes, to-dos, and daily work.
- **Connect tools and models.** Configure access to files, Git, shell, browser,
  and external services. Use skills and roles to package an agent's instructions
  and permissions, or connect tools over MCP.
- **Review what happened.** Open **Session tools** in chat to inspect usage,
  files and Git changes. Expand any agent in **Activity** for its recorded
  details. **Session updates** holds longer messages. Use **Plan** in the
  header to review steps, evidence and feedback.
- **Get help while you work.** Open **Help** in the workspace header for guides
  related to the current page. Search for tasks like “compare budget and
  actuals”, “connect Outlook” or “why is this waiting?” Links follow the
  current workspace, your access and the features enabled on the installation.
  [Practice a monthly report](docs/DAILY-WORK.md) with sample files and learn
  how to check the result and find it again.

The [roadmap](ROADMAP.md) tracks upcoming work. The
[changelog](CHANGELOG.md) covers shipped changes and upgrade notes.

## Architecture

```text
Browser · desktop · terminal · messaging channels
                       |
           Rust API and WebSocket gateway
                       |
     Agent runtime · tools · skills · pipelines
                /              \
     Model providers       PostgreSQL + pgvector
```

The [Rust workspace](rust/Cargo.toml) contains the server, agent runtime, and standalone
`octipus-mcp` server. The web client uses React and Vite. SQL migrations live
with the [database crate](rust/crates/octipus-db/migrations/).

## Community

Bug reports, documentation fixes, and contributions are welcome. See the
[contributing guide](CONTRIBUTING.md), [design principles](DESIGN.md), and
[code of conduct](CODE_OF_CONDUCT.md). Report vulnerabilities privately as
described in [SECURITY.md](SECURITY.md).

## Documentation

| | |
|---|---|
| **[Agent Architecture](docs/AGENT-ARCHITECTURE.md)** | Tools, skills, roles, agents, swarm |
| **[Swarm Reliability & Verification](docs/SWARM-RELIABILITY.md)** | Receipts, scorer gates, crash-resume ledger |
| **[Tool & Role Routing](docs/TOOL-ROUTING.md)** | What triggers which tool or role |
| **[Channels](docs/CHANNELS.md)** | Telegram, Slack, Discord, Mattermost, Teams, WhatsApp, WebChat, Voice, MCP |
| **[Visible Work Plans](docs/WORK-PLANS.md)** | Follow progress and give feedback in web and terminal conversations |
| **[Chat Commands](docs/CHAT-COMMANDS.md)** | Slash commands and channel availability |
| **[API Reference](docs/API.md)** | REST and WebSocket API reference |
| **[Native HTTP routes](rust/crates/octipus-api/native-routes.json)** | Mounted route inventory. See also the [OpenAPI contract](contract/openapi.json), [MCP tools](contract/mcp-tools.json) and [WebSocket schema](contract/ws-messages.schema.json). |
| **[Enrichment Features](docs/ENRICHMENT.md)** | Deep Research (the Research example plugin), Tasks, Email triage, Hardware-aware onboarding, the web-read fetch behind the Reader example plugin |
| **[Shared Spaces](docs/SPACES.md)** | Workspaces several people share: roles, invites, archive, purge |
| **[Configuration](docs/CONFIGURATION.md)** | Env vars, ports, services |
| **[LiteLLM Proxy](docs/LITELLM.md)** | Route models through a LiteLLM proxy; auth, adding models, 401 fixes |
| **[Small / Local Models](docs/SMALL-MODELS.md)** | Run on one small local model: setup, what works/degrades, single-model binding |
| **[Ollama](docs/OLLAMA.md)** | Ollama models: size tiers, tool support, context length (`num_ctx`), lazy tool discovery, iGPU |
| **[Direct Providers](docs/DIRECT-PROVIDERS.md)** | Caching, reasoning, tool schemas, usage and cost provenance |
| **[Custom Providers](docs/CUSTOM-PROVIDERS.md)** | Direct OpenAI/Gemini-compatible endpoints |
| **[Egress Policy](docs/EGRESS-POLICY.md)** | What tools may reach on the network: allow/deny by host, range, port and scheme, per tool and role; where it is enforced |
| **[Configuration Precedence](docs/CONFIGURATION-PRECEDENCE.md)** | `.env`-bootstrap vs DB-runtime split |
| **[Browser Extension](docs/BROWSER-EXTENSION.md)** | Chrome extension for real browser control |
| **[RAG / Knowledge Base](docs/RAG.md)** | Hybrid search, tiered content, auto-indexing |
| **[Knowledge Graph](docs/KNOWLEDGE-GRAPH.md)** | Notes, `[[wikilinks]]`, authored edges, graph traversal, Obsidian vault + Canvas |
| **[MCP Server](docs/MCP-SERVER.md)** | Expose Octipus as MCP tools |
| **[MCP Integration](docs/MCP-INTEGRATION.md)** | Connect external MCP servers |
| **[Hooks & Automation](docs/HOOKS.md)** | Event hooks, webhooks, cron, execution control |
| **[Webhooks](docs/WEBHOOKS.md)** | GitHub/GitLab event ingestion |
| **[Capability Comparison](docs/CAPABILITY-COMPARISON.md)** | Feature comparison vs alternatives |
| **[Development](docs/DEVELOPMENT.md)** | Project structure, commands, tech stack |
| **[Testing](docs/TESTING.md)** | Test matrix (unit, E2E, integration, red-team) |
| **[Troubleshooting](docs/TROUBLESHOOTING.md)** | Common issues and solutions |
| **[What Octipus does by default](docs/TRUST.md)** | Telemetry (none), what agents may do, who can reach the server, the licence |
| **[Self-repair & recovery](docs/RECOVERY.md)** | What happens when the backend won't start, and how to reach it remotely |

## License

Open source under the [MIT licence](./LICENSE): free to use, copy, modify, distribute, sublicense, and sell. No warranty. Use at your own risk.

Copyright © 2026 Patrice Allegue and contributors.

**Last updated 2026-12-21.** Checked the installer, launcher and runtime build configuration. Setup was not run.
