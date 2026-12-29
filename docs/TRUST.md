# What Octipus does by default

Checked against the code on 2026-12-29 (plan item E5). People who try AI agent
apps complain most about three things: data sent out without asking, agents
that may do anything from the start, and "open source" that turns out to be a
non-commercial licence. This page says what a fresh Octipus install does about
each, and how to change it. Each line names the setting.

## Your data stays on your machine

| What | Default | How to change it |
|---|---|---|
| Telemetry, analytics, crash reports | **None.** Octipus has no usage analytics, crash reporter or phone-home. | — |
| Tracing (OpenTelemetry) | **Off.** On only when you set the `OTEL_*` variables; spans carry ids, counts and status, not prompt text. See [OBSERVABILITY.md](OBSERVABILITY.md). | `OTEL_EXPORTER_OTLP_ENDPOINT` |
| Metrics (`/metrics`) | **Off** (404) until you set a token. | `METRICS_TOKEN` |
| Plugin marketplace | **On.** The Plugins page reads the index at `plugins.octipus.cc` when you open it. Once a day the server asks the source of each installed plugin for a newer version; with no plugin installed it fetches nothing in the background. | `PLUGINS_MARKETPLACE=false` |
| Desktop app updates | **None.** The desktop app has no auto-updater. | — |
| Fonts | Served by Octipus itself; the app loads nothing from Google or other CDNs. | — |
| Model lists, voice models | Fetched when you open the page that needs them (OpenRouter's model list, the Ollama registry, Whisper models from Hugging Face), not at start. Image and vision calls to OpenRouter name `octipus.cc` as the referring site. | — |
| Prompts on disk | **Not written.** The backend has no prompt dumps; the `agent.promptDumps` setting has no effect. | — |
| Model calls | Go only to the providers you configure, with your keys or logins. | Settings → Models |

## Agents start with limits

| What | Default | How to change it |
|---|---|---|
| Shell commands | **Confined when the machine can do it** (`auto`). With bubblewrap or firejail installed and working, a command sees a read-only system, a writable workspace and no network unless the call asks for it. Where the runner cannot start (Docker's default seccomp profile, for example), commands run unconfined as the server's user, and the log says so. | `security.shellSandbox`: `required` refuses to run unconfined |
| Commands that run without asking | `ls` and `echo`. Chained with another command (`;`, `&&`, `|`, `$(…)`, a redirect) they ask. Everything else asks, `git`, `cat`, `sudo` and `docker` included; `rm -rf /`, `mkfs` and similar are refused. The git tool reads repositories without asking (with hooks and fsmonitor switched off); commits ask, and pushes ask every time. | `permissions.rules` |
| Files | The file tools read and write inside the workspace (`~/.octipus/workspace`) without asking; deleting asks. | `permissions.rules`, Settings → Environments & Access |
| Network from agents | **Open.** Agents may search the web and fetch pages without asking. An agent that reads a hostile page could be talked into sending workspace content out, so restrict this where that matters. | `security.egressPolicy` per tool, role or host; see [EGRESS-POLICY.md](EGRESS-POLICY.md) |
| Browser tools | Navigating and clicking ask; screenshots do not. | Tool permissions |

### Vendor CLIs

When a chat runs on a vendor CLI, that CLI's own permission mode applies:

- **Claude Code:** edits in the workspace are accepted (`acceptEdits`); other
  actions ask through Octipus. Bypassing permissions is switched off in the
  settings Octipus writes for it.
- **Codex:** `workspace-write` sandbox; a step that needs more asks
  (`on-request`) in an unlocked workspace and is refused elsewhere.
- **Antigravity, Grok Build, Copilot, Muse Code:** run with only Octipus's
  tools, so Octipus's own permissions decide. They are started with their own
  approval prompts off, because they have no tools of their own to approve.
- **Mistral Vibe:** with no mode set it runs `auto-approve`, and its own tools
  are not limited unless you list them. Octipus's shell guard cannot cover it.
  Pick a stricter mode or list its tools in the model's settings.

The permission modes are described in [CLI-AGENTS.md](CLI-AGENTS.md).

## The server is not on your network until you say so

| What | Default | How to change it |
|---|---|---|
| Listening address | `127.0.0.1`: reachable from this machine only. The Docker image listens on every interface inside its container, and Compose publishes the ports on `127.0.0.1`. | `API_HOST` (or `HOST` when `API_HOST` is unset: some shells, such as tcsh, set `HOST` to the machine's name, which listens on the network); for Compose `OCTIPUS_BIND` ([DOCKER.md](DOCKER.md)) |
| Database (Compose) | PostgreSQL is published on `127.0.0.1` only. | — |
| First account | Becomes the administrator. From this machine (`localhost` or `127.0.0.1` in the address bar) it is created as usual; the installers create it this way. From another machine, through a proxy, or from a browser outside a Docker container, it needs the one-time setup code that the server writes to its log at start. | — |
| Later accounts | Anyone who can reach the server may register (`open`). | `security.registration`: `invite_only` or `closed` |
| Cross-origin requests | Only the web origin you configure and the desktop app. | `CORS_ORIGINS` |

## Licence

Octipus is open source under the [MIT licence](../LICENSE), which the Open
Source Initiative approves: use it, change it and sell it, commercially too.
The backend, web app, desktop app and plugin SDK all carry it.

## What to check yourself

- With Docker, find out whether the shell sandbox works:
  `docker compose exec octipus bwrap --ro-bind / / true`. If it fails, shell
  commands run unconfined inside the container; see the note in
  `docker-compose.yml`.
- Before you expose the server, create the first account, choose a
  registration mode, and put it behind a reverse proxy with TLS.
- If agents work on content you would not want sent out, restrict egress.
