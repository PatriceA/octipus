# CLI agents

Octipus can run work through vendor CLIs using their existing login and
configuration. This is intended to make existing subscriptions useful inside
Octipus where providers allow it. Eligibility, third-party usage policies,
quotas, subscription coverage and additional charges are provider decisions.
A successful CLI login does not establish that a particular request is included
in a subscription.

Pi supplies the TUI components. It is not an additional agent integration.

## Grok Build

Install Grok Build and run `grok login` as the OS account running Octipus.
In **Models → Detected CLI Tools**, add **Grok Build** (`cli/grok-build`,
alias `cli/grok`), then select that model for a session or an agent topic.
The CLI and the xAI API provider are separate integrations: adding the CLI
needs no xAI API key in Octipus. An optional model ID in the model editor
is passed to `--model`; leaving it empty uses Grok's vendor default. Run
`grok models` to see the models your login can use. Octipus uses that same
account catalog in the detected-CLI picker and the edit dialog, without a
separate xAI API key. A free account sees only its available models. A custom model selection
in the workstation's Grok config is not imported.

Managed Grok runs advertise only the scoped Octipus MCP server and Grok's
`search_tool` / `use_tool` helpers. Files, shell commands, plans and delegation
use the session's existing Octipus tools, environment and approval policy.
Grok's native shell, file editing, web search and subagents are disabled.
Startup metadata is checked; unexpected tools or MCP servers stop the run.
Native permission-mode and external MCP settings do not apply to this adapter.

Each invocation gets a private temporary home and prompt file (no prompt in
shell arguments), a config containing only the current bridge credential,
and `GROK_AUTH_PATH` pointing to the existing `~/.grok/auth.json` login.
Grok retains its original credential locking and refresh path; no login bytes
are read or copied by Octipus. The original user/project configs, hooks, plugins and
MCP integrations are not imported. The temporary home is removed after the
run. Transcripts use a directory symlink (a junction on Windows).
`GROK_HOME` or `GROK_AUTH_PATH` can specify the source login; both `HOME` and
`USERPROFILE` are isolated for the child because the tested Grok 1.0.77 build
does not consistently honour `GROK_HOME` on its own. OS-enforced vendor policy
still applies.

Transcripts remain under `~/.octipus/grok-build/`, partitioned by login
path and project. The adapter runs in an empty internal directory;
Octipus tools resolve the real project from the session. Root conversations
and explicitly keyed children resume their saved Grok UUID with `--resume`.
Streaming text, tool activity, reported costs, turns and cache-token usage
use the same Messages-format parser as Claude, with Grok-labelled failures.
A resumed run receives a new scoped bridge configuration.

This adapter is currently for install-owned agent models. Shared-space and
personal-token models, tool-less completion lanes and native `/compact`
are not supported; these paths fail explicitly. The application enforces
turn/token/time budgets; the Grok CLI has no native dollar-budget setting.
API keys are excluded by default. Enabling **Pass server API keys** forwards
only `XAI_API_KEY`, which can change the billing path.

Verified against Grok Build 1.0.77: actual scoped-tool invocation, session
resume, plan publication and usage reporting. Vendor flags can change;
repeat the opt-in live test after upgrading the CLI.

## GitHub Copilot

Add a CLI model with the model id `cli/copilot`. Under **Model (Copilot)**,
leave Copilot's default or enter the name of a model your plan offers. Octipus runs `copilot --acp`, the
[Agent Client Protocol](https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server)
server of GitHub Copilot CLI, which GitHub calls a public preview. Tested with
1.0.129 against a local model provider, not yet with a Copilot subscription.
Octipus needs 1.0.129 or later: an older Copilot that reports its version ends
the run at start and says so.

**Sign-in.** Run `copilot login` on the machine as the user Octipus runs as.
`COPILOT_GITHUB_TOKEN` of the server is passed only for a model with
`inheritApiKeys`. `GH_TOKEN` and `GITHUB_TOKEN` are never passed, so that
Copilot does not sign in with a token meant for something else. Where Copilot
finds no login of its own it can use the one of the GitHub CLI (`gh`).

**With a seat from work**, your organisation's
[Copilot CLI policy](https://docs.github.com/en/copilot/how-tos/copilot-cli/administer-copilot-cli-for-your-enterprise)
decides whether the CLI runs at all, and every run uses up the seat's allowance.
Your organisation can see that use. Whether it allows the CLI to be driven by
another program is a question for its rules; Octipus does not check.

**What a run gets.** Only the Octipus tools
(`--available-tools=octipus`), no built-in MCP servers, and a `COPILOT_HOME` of
its own that holds the Octipus instructions and who is signed in. Your Copilot
plugins, MCP servers, hooks and instructions are not loaded. The CLI starts in
an empty directory, because Copilot runs the `.github/hooks` of the directory it
starts in, even over ACP in a folder nobody has trusted. Session history is
kept under `~/.octipus/copilot/` so that conversations continue.

**Differences from the other CLIs.**

- A message to a running agent joins the turn (`_session/steering`); the model
  reads it with its next request.
- Copilot gives up on a tool call after 3 minutes. Octipus answers after 150
  seconds that the tool is still running, and the model collects the result
  with `wait_for_tool`, one model request per wait.
- Token usage arrives when the turn ends, so a token budget is checked then, not
  between model requests.
- `--reasoning-effort` takes `none`, `minimal`, `low`, `medium`, `high`,
  `xhigh` or `max`; which of them a model accepts is Copilot's to say.
- The model form does not list Copilot's models; enter the name it uses.
- Shared spaces and personal models are not supported.
- It does not answer tool-less calls (titles, summaries): use it as an agent or
  Companion model, not on a lane.

## Executable paths and pipeline recovery

At startup, Octipus reads the user's login PATH and checks configured CLI
executables. Standard `~/.local/bin` and `~/.npm-global/bin` installations are
included. Set `cliModels.path` in Settings to use an explicit PATH instead;
restart after changing it. The executable settings are
`cliModels.claudeCode.binaryPath`, `cliModels.codexCli.binaryPath`,
`cliModels.antigravityCli.binaryPath`, `cliModels.copilotCli.binaryPath`,
`cliModels.grokBuild.binaryPath` and `cliModels.museCli.binaryPath`. Each
accepts a command name or absolute path. Their first-boot environment equivalents are `OCTIPUS_CLI_PATH`,
`OCTIPUS_CLAUDE_BINARY`, `OCTIPUS_CODEX_BINARY`, `OCTIPUS_ANTIGRAVITY_BINARY`,
`OCTIPUS_COPILOT_BINARY`, `OCTIPUS_GROK_BINARY` and `OCTIPUS_MUSE_BINARY`. Authenticated detailed health
reports executable paths or the PATH searched when resolution fails.

`create_pipeline` returns a handle after saving the graph and initial checkpoint.
Use `get_pipeline_status({id})` for stage results and remaining items, and
`resume_pipeline({id, fromStage?})` to recover a failed or stopped run.
`fromStage` accepts an exact stage name or node key within retained checkpoints;
omitting it resumes the latest checkpoint. Earlier completed outputs are reused;
the interrupted stage runs again. The coordinator collects pipeline results and
writes its own final response.

`resume_pipeline` acknowledges accepted scheduling with `status: "resuming"`
before waiting for replay consent. The durable status then exposes that consent
as `awaiting_approval` with `pendingApproval` details. A scheduling watchdog fails
a resume if no stage starts within two minutes, excluding time spent awaiting
an explicit approval. Status reads are read-only and time out after 15 seconds
if storage cannot answer; they do not acquire the runner's execution lock.

`stop_pipeline({id})` stops the run in its current session and saves the attempt
as resumable `stopped`, distinct from `failed`. `update_pipeline_items({id,
skip: [itemId], add: [{title, detail, acceptance}], order: [itemId], evidence})`
queues changes atomically for the next item boundary. The owner can use these
tools from a later root turn in the same session/workspace. Stop before skipping
or editing the active item; edits to stopped, paused or failed runs apply before
resume. `reopen: [itemId]` restores settled items to pending while preserving
their ids and evidence. `update: [{id, title?, detail?, acceptance?}]` changes
scope in place. Evidence and applied edits remain in `itemEditHistory`. Completed
items keep their results unless explicitly reopened. New items are appended; `order` lists existing items
first, followed by unlisted items.

Stage events include item id/title, attempt id/number, and the start reason.
`get_pipeline_status` exposes the durable event history in `history` and each
item's `stages`, including results, retry reasons, and approval decisions. Old
events lacking item/attempt identity remain unassigned; their provenance is
not guessed. Running summaries are derived from the current stage and item.
Use `includeHistory: false` for frequent status polling; monitor probes do this
automatically rather than fetching every previous report on each check.

For a background continuation, `monitor__create` accepts a tool source with
`name: "get_pipeline_status"`, `args: {id: "<pipeline handle>"}`, and
`condition: {path: "status", operator: "in", value: ["completed", "failed", "paused", "stopped", "awaiting_approval"]}`.
Save a continuation that inspects the result, then end the turn. The monitor reads
the same session- and workspace-scoped status without waiting for the pipeline
to finish. `collect_children` waits for completion and is not a monitor probe;
`resume_pipeline` is a mutation and cannot be used as a probe either.
A monitor wake never steers a running turn, also not while the session root
is collecting results: it waits behind that turn in the session turn queue and
then runs as its own unattended turn ([Monitors](MONITORS.md)). Delivery
includes a fresh observation beside the original match (or a specific refresh
error), so an old approval match cannot be mistaken for the current state.

Each plan item traverses the configured body stages. Stage execution-contract
failures retry with the failure reason, up to `maxRetries` (additional attempts).
Retry counts survive checkpoints. Stopping preserves the current stage for resume;
restarting the server pauses interrupted runs instead of restarting paid work.
Pipeline progress updates the work plan linked when the pipeline was launched.
The linked plan keeps its id, title, goal and step ids; only a plan the pipeline
creates itself is named after the pipeline. A stage whose handoff reports
`stopped: true` has not delivered and is retried as a contract failure, for the
same item. `plan__add_items` skips items whose title is already on the plan.

### Approvals inside a pipeline

A CLI worker cannot hold a tool call open indefinitely, so it ends its turn after
five minutes without an answer or when its CLI disconnects. A pipeline never
fails for that reason. The stage is marked `awaiting_approval`, the blocked call
is raised again as a normal permission request (approval prompt and push
notification), and `get_pipeline_status` reports it under `pendingApproval`
(`requestId`, `stage`, `item`, `toolName`, `subject` for the command or path, and
`reason`). The blocked call is the request the worker named when it gave up,
and only if that request belongs to a worker of this stage attempt; otherwise
the stage parks on a plain "continue the stage" question and nothing is
pre-approved. When the user approves, the stage attempt runs again, and the
same call runs without a second prompt.

The allowance is stored on the pipeline (`metadata.approvedCalls`), so it
survives a server restart, and it ends when the run is no longer running or
awaiting approval. It is narrow on purpose. It applies only to the stage worker
of that pipeline, stage and attempt (not the root agent, another pipeline, or a
child the stage spawned), with the same `hostServices` setting, and only to the
same tool and action with the same arguments. A different `cwd`, `env`,
`network` or `useShell` value, or different file contents, asks again. Only the
CLI's `description` label and `timeout` are ignored. A DENY rule always wins.

Every stage attempt has an id that is stored in its checkpoint. A resume after
an approval, a failure or a server restart continues the same attempt, so on a
resumable CLI (Claude Code, Codex) it reuses the attempt's CLI resume key and
continues the conversation the worker stopped in. The next item, a QA bounce, a
contract retry, or a rewind with `fromStage` starts a new attempt. While an
attempt runs, its text so far is saved to its checkpoint every 15 seconds and
when it fails. A resumed attempt gets that text back, marked INCOMPLETE, and
`get_pipeline_status` shows it under `incompleteAttempt`. It is never reported
as the stage's output, and it is cleared when the attempt finishes. A denial or
a stop leaves it `stopped` at that stage; `resume_pipeline` runs the stage again.
`answer_pipeline_approval` returns immediately with `decided: false` after
showing the existing question or opening a conversation prompt. Only the user's
answer settles the original request. Loop, human-input and stage gates expose
the same durable request ID in status. Stale questions return an explicit
stop/resume recovery path instead of claiming an instant timeout. Decisions
include the command, request id, deciding user and timestamp.

A plan approval or a stage approval also lists the pipeline's gate commands,
which are the stages' `verifyCommand` values resolved from the run's parameters.
Approving the prompt lets each of those exact commands run without asking in
its own stage for the rest of the run, through either the Octipus shell tool or
the CLI's own Bash, with the command as the only argument. A
pipeline without an approval prompt still asks the first time a gate command
runs: creating a pipeline is the model's action, not the user's, so it cannot
authorize anything. A gate command that depends on a stage's output is not known
in advance and is not listed. A changed command, such as `npm test 2>&1`
instead of `npm test`, still asks. The coordinator can call
`answer_pipeline_approval({id})` to ask the user in the conversation. The tool
forwards the question, so the user still makes the decision. After a server
restart, approving through this tool also resumes the paused stage.

`resume_pipeline({id, skipItems: [itemId], evidence})` marks plan items that
earlier work already delivered as `skipped`, and records the commit and check
given in `evidence`. Every id is checked first; if one is unknown, nothing is
skipped. The item the run stopped in (failed, or still marked running after a
restart) can be skipped too. The resume then goes on from the plan loop with
the next pending item, and the skip and its evidence are kept.

### Run permission profiles, quotas and token pools

For overnight work, pass `permissionProfile` to `create_pipeline`, or supply it
to `resume_pipeline` for an existing stopped/paused run. `POST /api/pipelines`
also accepts the profile. The user receives one consolidated approval before
stages run; a model-supplied profile is a proposal, never an authorization.
`repoPath` names the target repository. `repoPaths` can name additional repositories.
Each path must be accessible to the session's filesystem scope (including its
configured additional paths); the profile does not grant new filesystem access.
The run's repository is checked against the owner's folders when it is set and
again before each stage and lane.
Run approval uses the actual absolute execution `cwd` in an approved repository
or its subdirectories. Octipus shell defaults use its workspace resolver; native
CLI permissions use the server-observed CLI spawn directory. A profile never
invents an execution directory.

```json
{
  "repoPath": "/absolute/path/to/project",
  "executionScope": "run",
  "repoPaths": [],
  "allowTimedOutCommands": false,
  "hostServices": true,
  "rememberDecisions": true,
  "overnight": true,
  "autoApproveGates": true,
  "allowCheckpointReplay": false
}
```

New permission proposals default to `executionScope: "run"`. The single approval
explicitly covers shell work, including new scripts, remote deployment, cleanup,
privileged commands when policy permits, verification and network use of
credentials/private data read now or later. No command list is needed. It holds
across stages, retries, resumes and framework-linked stage children, for the
same owner, session, workspace and live pipeline. It is not a network destination
allowlist: arbitrary shell programs cannot be confined to destinations by
matching command text. Existing DENY rules, filesystem boundaries and shared
workspace restrictions remain authoritative; approving personal shell work does
not waive space/room consent.

Previously stored profiles retain `executionScope: "commands"`; they are never
silently widened. That legacy mode still supports exact commands and recognized
package/Compose/public-read command families, with per-operation flow consent.
The owner can change a paused run under **Run permissions** on the pipeline's
agent detail page: enter repositories, review the disclosed scope and choose
**Approve entire run**. **Revoke run-wide shell approval** removes the broad
shell grant. Saving permissions does not resume or replay work. The authenticated
owner API is `PUT /api/pipelines/:id/permission-profile` with
`{ "confirmed": true, "profile": { "executionScope": "run", "repoPath": "/absolute/project" } }`.
Changes are persisted with their approver and previous profile, take effect on
the next authorization check, and are refused while the pipeline is active.

Run approval does not remove the
template's separate `hostServices` sandbox requirement unless the user also
approves `hostServices: true` in the run profile. That run option gives stage
shells host localhost networking, the Docker socket and USB devices. The shipped Full Development Cycle enables host services on
Testing, Code Review and QA Validation, including existing preset rows missing
the flag. An explicit per-stage false is preserved during preset backfill.

Sandboxed runtime paths include read-only `~/.local/go` and `~/go/bin`, as well
as the existing Node/Python tool directories. Native CLI workers receive the
same toolchain PATH. A missing required gate prerequisite pauses with
`environmentBlock` in status and retains the current item/attempt checkpoint;
it does not consume the item's code-rework retries. Workers should report the
required command and error in the handoff's `environmentBlocked` field.

The destructive-command guard recognizes simple Node probes that create a
`const` directory with the built-in `mkdtemp` API and remove it in `finally`.
The exemption requires direct built-in calls and unmodified bindings; indirect
module access, third-party code or API mutation keeps the normal deletion check.

`rememberDecisions` keeps an actually approved command fingerprint for later
stages/attempts/items of this run. `autoApproveGates` authorizes plan/stage
sign-offs under the initial profile, not the waiver of failed QA checks.
`allowCheckpointReplay` is a separate opt-in to repeating completed stage effects;
uncertain actions still require inspection. In overnight mode, commands outside
the approved profile are denied individually and reported to the worker. Status
exposes `deniedRequests`; the conversation receives a summary when the walk ends.

Provider capacity/overload and transport failures retry with exponential backoff
inside the current stage, separately from QA's `maxRetries`, then try the topic's
configured Backup model. Subscription exhaustion retains its reported reset and
tries the configured alternative without waiting days. If no alternative works,
the pipeline pauses with its checkpoint; an attended run asks once to configure
a Backup and retry. Status includes each stage's current model/provider and quota
state. No unconfigured provider is selected implicitly.

Status exposes the run's `budget` (pool, spend, percentage and estimated remaining
cost) and each item's recorded token spend. At 80%, a warning is sent and the next
item needs acknowledgement. A current item continues through review/QA even if
it crosses the pool; exhaustion pauses before starting the next item or any
subsequent stage outside the loop. Pre-loop stages also honor the pool. Use
`resume_pipeline({id, tokenBudget: <new total>})` to request a user-approved top-up.
Old events without item identity remain unassigned rather than inventing spend.

Tool deadlines include CLI bridge queue time and MCP handler/authentication time.
The bridge clock for a running call is its base deadline (30 s) plus the tool's own
`timeout` argument or schema default, so `shell__run` with `timeout: 600000` ends
with its own timed-out result instead of an uncertain outcome. A queued call's
wait clock starts only when the call ahead settles or passes its deadline.
Human approval waits suspend the running call's bridge clock. Once answered,
the call gets a fresh execution budget; the separate five-minute approval
deadline still applies. Approval expiry returns `code: "approval_timeout"` and
`executed: false`, rather than reporting an uncertain execution outcome.
Inside a pipeline stage, `shell__run` raises any shorter limit to 30 minutes
(`PIPELINE_SHELL_TIMEOUT_FLOOR_MS`), and the bridge uses the same floor. A shell
command killed by its own timeout records an uncertain outcome by default.
An explicitly approved `allowTimedOutCommands: true` profile acknowledges a
self-timeout only when the profile covers that exact shell call. It remains a
failed command, may leave partial effects, and is never an environment block.
Cancellation and transport loss still require recovery review.
Delegation calls (`spawn_child`, `collect_children`, `invoke_recipe`, `create_pipeline`,
`escalate_to_other_lane`) get no bridge clock once running; the CLI's own tool
timeout bounds them, and calls queued behind them wait until they settle.
Monitor reads and creation stay responsive behind approval waits. A timed-out
mutation may have started: inspect its outcome before retrying. Read-only checks
and watcher creation remain available while conflicting actions need recovery.
`inspect_uncertain_actions` lists those records; `resolve_tool_action` records a
specific known outcome with inspection evidence, without granting another action.

Visible plan steps retain their item mapping through title changes. Queued skips
appear before their boundary is reached, and explicit coordinator edits survive
subsequent pipeline projection. Workers report visible-plan changes in their
handoff to the root; they use `plan__*` tools for pipeline items.

### Installed CLI tools

Open **Settings → CLI tools** to discover commands installed on the Octipus
server, search by name, and click **Approve**. Discovery checks executable files
on the server PATH without running them. **Add by executable path** also accepts
commands installed elsewhere. The page displays symlink targets, missing tools,
and a **Remove** action. No configuration file edits or restart are required.

These installation-wide approvals expose additional executable files read-only to
sandboxed shell commands and test runners. Bubblewrap gives each approved command
a PATH entry backed by its resolved executable, including when its original
symlink points outside the workspace. A changed symlink target requires approval
again. System tools and previously shared runtime directories remain available;
removing an additional approval does not revoke those baseline paths or stop a
running process. Scripts may need interpreters or runtime dependencies in addition
to their entry point. Approving a CLI does not expose its host login files, grant
network access or bypass action approvals. For example, approving `oc` makes the
binary available; cluster authentication must still be configured separately.

### Kubernetes and OpenShift CLI login

In **Settings → CLI tools → Kubernetes / OpenShift login**, choose **Use this
kubeconfig** from the discovered server files, or enter a kubeconfig path. The
file must contain a complete current context with embedded credentials and
certificate data; adjacent certificate/key files are not exposed automatically.
Selection is saved for the approving administrator's own personal shell commands
and command verification gates. Other users, shared spaces and remote/federated
turns do not receive it. Only path and context metadata are stored in settings;
no credential values are returned by the settings API or copied into the repo.

The runtime mounts that existing file read-only and sets `KUBECONFIG` for commands
and their children, so a Python runner calling `oc` uses the same identity.
Commands in that personal runtime can read the selected file. Network access and
normal action permissions still apply. **Remove kubeconfig access** revokes it
for new commands; running commands are unaffected. A changed current context or
symlink target requires selecting the file again. Token refreshes at the same
file/context remain usable. Login remains independent of vault HTTP connections.

### Host services for gate commands

The process sandbox (`security.shellSandbox`) runs shell commands without the
network and without the Docker socket. A pipeline step can opt in with
`"hostServices": true` in its template step. When set, that stage's
`shell__run` and `shell__run_background` commands and its `verifyCommand` share
the host network (for example, a local Postgres) and get
`/var/run/docker.sock` (for example, for `docker compose build`). On Linux it
also exposes `/dev/bus/usb` with device access and read-only USB sysfs topology,
so ADB/libusb can discover physical phones. It is off by
default. The Docker socket is root-equivalent on the host, so set it only on
stages whose commands you trust. It covers the stage's own commands only:
agents the stage spawns run in the default sandbox. The setting has no effect
when the sandbox is off.

ADB clients can reuse the host ADB server on `localhost:5037` through host
networking. Without `hostServices`, use `network: true` on a registered shell
call to reach that server; this does not grant direct USB access. Check
`adb devices -l` inside the actual testing sandbox. Octipus does not run ADB
as root, change udev permissions, approve a phone's authorization prompt, or
restart an existing host ADB server. Host permissions and phone authorization
still apply. Device access is consistent for foreground commands, background
commands and framework verification gates.

Android SDKs are shared read-only across sandboxed shell commands and test
gates, independently of `hostServices`. Octipus discovers installed SDKs from
the server's `ANDROID_HOME`, `ANDROID_SDK_ROOT`, or the platform's default SDK
directory (Linux: `~/Android/Sdk`). A valid installation must contain
`platforms` and `build-tools`. Both SDK environment variables point to the
selected installation inside the sandbox. Install missing components on the
host; jobs cannot modify the shared SDK. This SDK mount does not expose the
rest of the home directory.

Personal shell jobs, framework verification gates and workspace-write Codex
runs also receive writable `~/.gradle` and `~/.android` runtime directories,
plus `~/.m2/repository` and the individual `~/.robolectric-download-lock` file
for Robolectric. Maven settings and the rest of home are not mounted.
`GRADLE_USER_HOME` and `ANDROID_USER_HOME` point there. Existing Gradle downloads
and Android/adb state are reused across stages; there is no repository-local
cache or per-command download. Codex receives the same writable roots on both
fresh and resumed runs. Shared-space jobs and locked native CLI modes do not
inherit these personal directories. The rest of home remains outside these
runtime grants.

Resuming a stage paused for an environment failure starts a fresh stage
attempt and CLI conversation, while keeping the completed plan items. The
worker must execute the blocked gate again in its current runtime. A recheck
that only repeats an old failure with no new command gets one correction;
another empty recheck pauses with an explicit execution-evidence problem,
rather than treating the historical failure as a current environment failure.

Personal shell runs can opt into the host SSH agent with
`security.shellSshAgent: true` (or `SHELL_SSH_AGENT=true`). This is a separate
boolean from the existing `security.shellSandbox` mode.

On Linux, macOS and WSL2, `octi start` and `octi restart` keep a working
`SSH_AUTH_SOCK` when it has identities. For a local launch with an empty systemd
agent or Herdr relay, startup checks the following sources for a loaded agent.
An empty custom agent or an empty agent inherited from an SSH login stays selected.
Startup also checks these sources when the inherited socket is missing or broken.

| Host | Fallback sockets in order |
| --- | --- |
| macOS | The login session's `launchctl getenv SSH_AUTH_SOCK` |
| Linux | The systemd user manager's `SSH_AUTH_SOCK`, then `$XDG_RUNTIME_DIR/ssh-agent.socket` |
| Windows via WSL2 | The systemd user manager's `SSH_AUTH_SOCK`, existing [Windows agent bridges](WINDOWS-SANDBOX.md#ssh-agents), then `$XDG_RUNTIME_DIR/ssh-agent.socket` |

Discovery uses `ssh-add -l`. Among fallbacks it prefers an agent with
identities and prints the selected path. For a custom socket outside
these locations, export its path as `SSH_AUTH_SOCK` before starting Octipus.

No manual `ssh-add` is needed. When a shell command may use SSH and the agent
above is empty, missing or broken, Octipus starts its own agent and loads the
standard keys `~/.ssh/id_ed25519`, `id_ecdsa` and `id_rsa` into it. That agent
ends within seconds of the backend, and is replaced if it dies earlier. Octipus never adds a key to your own agent, which could be
forwarded from another machine. As soon as your own agent holds a key, it is
used instead. A key with a passphrase cannot be loaded unattended: add it to your
own agent, or use a key without one. This applies to `octipus serve` as well.
For containers, see [Sharing an SSH agent](DOCKER.md#sharing-an-ssh-agent).
If no agent can be used or started, the command stops with an explicit
error. The sandbox exposes only that socket and `~/.ssh/known_hosts` read-only,
allowing agent-backed signing without mounting private keys or all of `~/.ssh`.
With bubblewrap forwarding, optional `/etc/ssh/ssh_config.d` includes are masked
to avoid OpenSSH rejecting files whose owners are unmapped in a user namespace.
The main SSH config and host-key verification remain in effect.
Shared-space runs never receive this host identity, even when the setting is on.
Network access still requires the command's normal network permission. The
setting defaults to off. Octipus reads no key and starts no agent until it is on.

## Authenticate with a vault credential

Agents use a credential by its name; its value never enters their context, a
shell command or an environment variable. Placeholders such as
`{{secret:github_token}}` are refused in tool arguments, and a vendor-native
terminal cannot resolve them either.

- HTTP APIs and Git: `connections__list` shows what is set up,
  `connections__request`, `connections__git_fetch` and `connections__git_push`
  use it. See [Authenticated connections](AUTHENTICATED-CONNECTIONS.md).
- Websites: `browser__fill_login` with the name of a saved Login.
- For a missing key or login, `request_secret` opens a vault draft in the web app. See
  [An agent asks for a key](AUTHENTICATED-CONNECTIONS.md#an-agent-asks-for-a-key).

Managed CLI agents receive these instructions in their system prompt.

## How tools and context work

Each managed CLI run receives a private loopback bridge, authenticated with a
random capability that ends with the run. The bridge exposes that worker's
registered Octipus tools, including its role-specific tools, skill loaders
and applicable plan/delegation tools. Calls run through the native
`ToolExecutor` with the original agent, user, session and workspace. The bridge
never accepts an identity or session override from tool arguments and does not
use the standalone MCP server's bootstrap admin token.

Claude Code (including the GLM/Kimi variants), Codex, Vibe, Muse Code, Grok Build,
Antigravity and Copilot receive a per-run scoped MCP connection. Antigravity uses a managed
custom agent with no native tools or native subagents. Bridge credentials are
inherited privately through the environment and refreshed on each invocation,
including resumed conversations.

A CLI agent rarely calls `search_knowledge` on its own: it has its own file
and web search. The knowledge base and notes closest to each message are
therefore injected into its instructions by the context hooks
([CONTEXT-HOOKS.md](CONTEXT-HOOKS.md)), and the Recall page shows, per model,
how often an agent used them or searched itself.

For Antigravity, Copilot and Grok Build, the vendor process runs in a private empty
directory; project work goes through the scoped Octipus tools. For other
adapters the working directory remains the session's project or user workspace, except
for a coding child given its own git worktree (see
[Optional git worktree per coding child](#optional-git-worktree-per-coding-child)). System
instructions are passed with the invocation. Octipus does not temporarily
rewrite `AGENTS.md` or `GEMINI.md` in a shared project.

These controls scope **Octipus bridge calls**. They do not turn the vendor CLI
into an OS-isolated tenant: vendor-native tools, host files, account credentials,
hooks and local configuration remain subject to the vendor's runtime and
sandbox. Use a trusted local execution account. Claude, Codex and Vibe isolate
their configured MCP list for the run. Antigravity, Copilot and Grok Build exclude host
hooks, plugins, native tools and native agent spawning through their managed
configuration; they still run as the trusted Octipus OS account.
Muse Code also runs with no native tools (see below).

## Muse Code

Meta's Muse Code CLI (`muse`, model id `cli/muse`) runs as a CLI agent like
Claude Code and Codex, with one difference: **its only tools are the run's
Octipus tools**. Every file read or write, shell command, web read and
delegation goes through the Octipus bridge and its permission rules.

**Setup.** Install `muse` and run `muse login` once as the account the Octipus
server runs under (a device code you approve in the browser). Alternatively set
a metered `META_API_KEY` and turn on "Pass server API keys" on the model row;
the key takes priority over the login. Register the model from Models → Detected
CLI Tools; its limits come from muse's model catalog (1,007,997-token context,
128,000 output tokens) and images reach it as image parts of the turn
(verified).

**How Octipus drives it.** An agent run is a `muse serve` process speaking
muse's session protocol (MSP: JSON-RPC over stdio): `initialize`, then
`session/start` (first run) or `session/resume`, then one `turn/start` whose
input carries the prompt and images — on stdin, never argv, no temp file.
Octipus sends the turn only once the session is open (MSP serves requests
concurrently, so a pipelined turn races its session), and ends stdin when
`turn/completed` arrives, after which serve exits. The stream is parsed live
(`parseMuseEvent` in `rust/crates/octipus-tools/src/cli_agent/vendors.rs`): tool calls and the answer
from `item/*`, token usage per model call from `session/tokenUsage`, the
allowance from `usage/changed`. One-shot completions still use `muse exec`
(table below).

**Billing.** Mixed: a Muse Code subscription allowance through the login
(`https://accountscenter.meta.com/muse_code/`), or metered API use with
`META_API_KEY`. A subscription key used against the direct Meta API is refused
(`client_attestation_denied`); use it through `cli/muse` instead.

**How a run is isolated.** muse reads its whole user configuration from
`$XDG_CONFIG_HOME/muse`, so each run gets a private one
(`prepareMuseHome` in `rust/crates/octipus-tools/src/cli_agent/vendors.rs`), removed afterwards:

- `run.toolset` lists exactly the bridge's tools (`mcp__octipus__<tool>`). A
  tool not listed is not offered, so every native tool is gone: shell, file
  writes, web search and fetch, memory, `request_user_input`, subagents,
  workflows and scheduled tasks. A model that guesses at one anyway gets
  "unknown tool" back from muse.
- The user's own MCP servers, hooks and settings stay out; only their default
  model and reasoning efforts carry over. Foreign rules and skills
  (`~/.claude`, `~/.codex`, `~/.agents`) are off, every bundled, user and
  plugin skill is switched off by path, native subagents and cross-session
  messaging are off, and `run.reminder_roster=[]` stops muse's background
  reminder agents.
- muse loads MCP servers only in a trusted workspace, and a trusted workspace
  also loads its own `AGENTS.md`, skills and `.mcp.json` servers. So muse's
  workspace (`session/start`'s `workspaceRoots`) is an empty directory per Octipus workspace,
  trusted only in the run's own `trust.json`; the files the run works on are
  reached through the Octipus tools, and Octipus injects the project's
  `AGENTS.md` itself. The prompt tells the model where its files are.
- The login is linked, never copied or read: the run's `auth.json` is a
  symbolic link to the user's. Should muse ever rewrite it during a run, the
  new file is moved back over the user's when the run ends.
- muse's own approval prompts and LLM approval judge are off (the session's
  approval mode is `allowAll`, and `request_user_input` is withheld): Octipus
  authorizes every call. Should muse still send a request, the run fails
  rather than wait for an answer that never comes. Plan mode and the read-only modes work through the
  tools Octipus offers, so they are real read-only runs. A model row's CLI
  permission mode has nothing to act on and is refused, both when the model is
  saved and at spawn.

**Limits.**

- Token usage arrives per model call (`session/tokenUsage`), so the
  token-budget kill stops a run mid-turn (verified live on 1.4.20: a 16,000
  billable-token budget killed a five-read run after its third model call).
  MSP has no step cap; Octipus's own turn limit counts model calls
  (`turn/modelAttemptStarted`) and stops the run past it.
- Its subscription allowance (`usage/changed`: the five-hour window and the
  week, each with a used percentage and reset time) feeds the quota tracker:
  at 100 % the provider is marked exhausted until the reported reset, and a
  turn muse stops for quota (`turn/completed` with `error.quota`) does the same.
- `/compact` is muse's own compaction (`session/compact`, see
  [Compaction](#compaction)). muse compacts — by hand or automatically — only
  when it knows the model's context limit. `muse serve` reads that from the
  model catalog that `muse exec` and the interactive `muse` cache under
  `~/.local/share/muse/model-catalog`, and fetches none itself; without it,
  `session/compact` answers `compaction_unavailable` (verified on 1.4.20: a
  fresh data directory refuses, the same session with the cached catalog
  compacts). Octipus's one-shot completions run `muse exec`, which refreshes
  the cache; otherwise run `muse` once as the server account.
- Not in shared spaces and not on personal models: muse keeps one login and
  its session logs in the server account's `~/.config/muse` and
  `~/.local/share/muse`, which Octipus cannot yet separate per member or per
  credential. The model settings, the API and the personal-model form say so.
- On a multi-user install every user's Muse Code runs use that one login, as
  with Vibe.


## Plans, feedback and delegation

A CLI root receives `get_work_plan` and `update_work_plan` when the root tool set
includes them. Its durable plan appears in the same web/TUI view as a native
root's plan. CLI children receive their own assigned tools; they do not acquire
root-only plan editing privileges merely by being CLI agents.

`get_cli_run_context` returns the plan, complete feedback history and queued user
guidance. Octipus tool responses also include fresh context when its repository is available.
A failed context refresh does not turn a successful tool operation into an error. The CLI is
instructed to check before further affected work and before its final answer.
User steering targets the session's running root. It ends a pending
`collect_children` wait at once, for a root on an API model and for one in a
vendor CLI, without cancelling or automatically steering any child. The root
decides whether to use `steer_child` on one of its own pending children or handle
the change after collecting. `steer_child` reaches a child on a vendor CLI while
that CLI works, by the same ways as described below for a root.

A child's tool approvals and Claude questions go to the user in the root session,
as for any agent. Its parent is told too, and so is the parent of a child whose
own subagent asked. Requests inside a pipeline are not reported this way. A
`collect_children` wait returns early
with that child as `status="waiting"` and a `pendingApproval` or `pendingQuestion`
element (request id, kind, summary). The other children are reported as still
running, and none is cancelled. A later collect waits for the child as usual.
A parent that is not collecting gets one short notice. A CLI parent receives it
as `childNotices` in the run context of its next Octipus tool response; a native
parent receives it as system context before its next model call. It is not
steering: it neither interrupts the turn nor wakes a collect. It is dropped if
the request is answered before delivery. Automatic collection at finalize is not
woken. No path lets the parent answer the request. A CLI child is told to use `request_user_approval` only
when that tool is in its tool set. Otherwise it is told that approvals reach the
user automatically, and to state any other decision it needs in its final answer.

A person's message to Claude Code does not wait for a long command. Octipus
sends it as an urgent message (`priority: "now"`, see the
[Agent SDK reference](https://code.claude.com/docs/en/agent-sdk/typescript)). If a
tool is running, Octipus gives it 3 seconds to end by itself. Then Claude Code
moves its running commands and tool calls to the background, where they continue,
and reads the message within about a second. Claude reports on that work when it
ends, and further messages are read while it runs, for up to 10 minutes after the
last answer. An open permission request is not touched: the message waits for its
answer. A parent agent's `steer_child` message is an ordinary message. After the
same 3 seconds Octipus asks Claude Code to move running commands to the
background; an Octipus tool call finishes first.

This needs Claude Code 2.1.286 or later. For an older version Octipus wakes the
current turn through the streaming `interrupt` control request, then submits the
guidance as a new user message. There it waits for the result of a running tool
(all results for a parallel batch). In both cases an idle model is woken
immediately, a pending `collect_children` wait returns promptly while its children
keep running, and context reads and tool
response attachments do not consume guidance before live delivery. Messages
queued behind a tool become one user turn; the input stream remains open for
permission responses until that turn finishes. If an older CLI
cannot finish the interrupt within 30 seconds, Octipus submits input through the
stream and retains the unacknowledged-input fallback.
`--replay-user-messages` acknowledges receipt; a pipe
write emits `steering_submitted`, and replay emits `steering_delivered`. Inputs
not acknowledged before process exit are retained for a follow-up. Acknowledged
input does not prove the requested change was applied. See the
[Claude CLI reference](https://code.claude.com/docs/en/cli-reference).

Codex runs over its [app-server](https://learn.chatgpt.com/docs/app-server) and
takes a message into the running turn (`turn/steer`). The model reads it with its
next request; a running command finishes first. `steering_delivered` means that
Codex reported the message as read. A message that arrives as the turn ends starts
a second turn in the same process. **Stop** asks Codex to interrupt its active
turn and waits briefly for the final receipt before cleaning up the process.
Resume uses the same vendor thread ID. The app-server is the only Codex
transport: `codex exec` and the `OCTIPUS_CODEX_TRANSPORT` switch were removed on
2026-12-29. A Codex run needs the Octipus bridge, because the bridge's MCP
server and the run's scope are thread settings; when the bridge does not start,
the run ends with that reason instead of starting unscoped.

Antigravity can do the same over the
[Agent Client Protocol](https://agentclientprotocol.com); see
[Live messages for Antigravity](#live-messages-for-antigravity-acp). Copilot
always takes them ([GitHub Copilot](#github-copilot)).

Adapters without live input receive guidance through Octipus tool
responses or follow-up invocations. A running command is allowed to finish;
steering does not terminate commands or restart children. The same holds for
agents on an API model: apart from a wait for children, a running tool call
finishes before the model reads the message.

Claude/Codex can make up to two follow-up invocations when guidance or unhandled
root-plan feedback remains, within the remaining run budget. Each steering
message grants one extra iteration, matching direct-provider workers. When no follow-up
is possible (buffered adapters, an exhausted turn budget, or the follow-up
limit), the run still completes with its result. A person's steer that the CLI
was never shown (no tool response carried it and it was not written as live
input) goes back into the conversation's queue at the place it was sent, with
a `guidance_returned` event; its row leaves the history and it runs as its own
message after the turn. The same happens when the run ends on an error, a turn
limit or a budget. This needs a server that keeps queued messages and a turn
started from the chat; a stopped turn returns nothing. For what is left,
Octipus appends a visible note naming how many guidance items were not applied
and emits a `guidance_pending` event: plan feedback, steers the CLI may have
seen without acknowledging them, and steers when there is no queue. Plan
feedback stays pending in the durable record and steering text that stayed is
in the session history, so the next user message carries both. Feedback
marked `needs_clarification` remains visible for the user to answer.

Bridge calls are serialized per worker so the native executor sees one call at
a time. `get_cli_run_context` and `get_work_plan` bypass that queue, so a CLI can
still read guidance while an awaited delegation holds it.

Delegation uses the actual native `spawn_child` handler and its role, depth and
budget constraints, including detach mode: a CLI can fan out several children,
keep working, and pick their results up with `collect_children`. Every Octipus
tool response lists still-pending children in the run context. A CLI that
finishes without collecting gets one bounded follow-up turn to merge the
results (or, for adapters that report only at completion, the results appended
to its answer); children still pending after that are cancelled. Cancellation is
propagated through the worker's abort signal. Vendor-native subagents outside
Octipus's bridge are not members of Octipus's managed child tree.

## Permissions and limits

| Adapter | Octipus tools | Vendor planning mode | Activity | Vendor approval relay |
| --- | --- | --- | --- | --- |
| Claude Code / GLM / Kimi | Scoped MCP | `plan` | Structured stream | Claude permission control requests enter Octipus approvals |
| Codex CLI | Scoped MCP | `read-only` sandbox | Structured stream | One-time command and file approvals in attended install-admin workspace-write turns |
| Mistral Vibe | Scoped MCP | `plan` agent | Buffered | Vendor agent mode; no interactive relay |
| Muse Code | Scoped MCP, its only tools | Octipus withholds write tools | Structured stream | None needed: no native tools; every call is an Octipus tool call |
| Antigravity | Scoped MCP only | Octipus plan/tool policy | Structured stream | Octipus tool approvals; no native tools or agents |
| Copilot | Scoped MCP, its only tools | Octipus plan/tool policy | Structured stream | Octipus tool approvals; no native tools or agents |

All **Octipus tool** calls use Octipus permissions. Attended sessions can approve
through their existing UI/TUI/channel; unattended ASK is blocked. Eligible Codex
native approvals use the same path. Session-wide vendor grants are declined. Claude's own
tool approvals are relayed as toolId `cli-native:<Tool>` (for example
`cli-native:Bash`). The default rule set allows the read-only tools (Read, Glob,
Grep, LS, NotebookRead, WebFetch, WebSearch, TodoWrite); everything else uses the
ASK default. Operators who set their own `permissions.rules` replace that list
and can add per-tool entries such as `cli-native:Read(*)`. Rules can match
arguments, e.g. `cli-native:Bash(git:*)`. Existing `cli-native` policies and rules
remain effective: a denial under either identity wins, and legacy scoped grants
keep their conditions, expiry and usage limits. A new per-tool policy takes
precedence over a non-denying legacy policy; legacy ASK rules still take
precedence over the new read-tool defaults. Vendor-native
permissions are separate and vary by adapter. A vendor bypass/auto-approve mode
still bypasses that vendor's prompts; it does not authorize an Octipus tool that
Octipus denied. Prompt instructions tell the CLI not to work around denials, but
are not an enforcement boundary for arbitrary vendor-native shell actions.

Claude's `AskUserQuestion` is an interactive questionnaire, not a yes/no tool
approval. In the web UI, every question and option description is shown in the
answer form, with single/multiple selection and custom text. Submit answers
returns them to Claude; Cancel returns a denial. A stored ALLOW still requires
actual answers, while DENY and unattended-session restrictions remain effective.
These native tools are not entries in the built-in tool settings; native policy
uses the `cli-native:<Tool>` rules described above. Clients that only send a bare
Allow cannot answer a questionnaire; use the web form.

The `action_recovery · retry` prompt reviews earlier tool actions whose effects
are uncertain. It does not indicate that the global retry counter was exceeded.
Check whether those actions already took effect before allowing further changes.
The `litellm.maxRetries` setting instead controls automatic LiteLLM request
retries; `swarm.contractRetries` limits retries after a child fails its scorer
gate. Approving recovery changes neither limit.

Command scorers use the child's captured project/worktree and the shell sandbox.
Select the repository as the session project, then prefer `pnpm test` over an
absolute `pnpm -C /host/repo test`: a host path may not be mounted, and an
isolated child may be working in a different worktree. Explicit directory
switches for pnpm, npm, yarn, git and make are checked before dispatch when they
point outside the child's tree, and again before verification. An unavailable
directory is an environment failure, not a request to rewrite working code.
A required non-retryable gate stops contract retries even when another gate has
a fixable failure. A viable `any_of` alternative still allows verification.

The [flow guard](FLOW-GUARD.md) runs on top of these rules. If a session has
read credentials, or has mixed private data with untrusted content, it turns an
allowed egress call (for example `cli-native:WebFetch`, or a network command in
`cli-native:Bash`) into an approval. It watches Claude's and Codex's tool-use
streams, so reads that were auto-allowed still count.

When a Claude Code model row sets no permission mode, managed runs use
`workspace` (`acceptEdits`): edits inside the workspace proceed, and every other
native tool raises a permission request that the stdio relay routes through
Octipus' ALLOW/ASK/DENY rules. The previous default, `bypassPermissions`, never
emitted those requests, so the relay was inert unless an operator chose a mode.
Set `permissionMode: full` on the model row to restore bypass.

Adapters that report no token usage (Mistral Vibe) are accounted
with a character-based estimate (about four characters per token) flagged as
`estimated` on the cost row, so token budgets and pipeline pools no longer treat
those runs as free. The prompts handed to CLIs and native agent runs are not
written to disk: the Rust backend has no prompt dumps, and the
`agent.promptDumps` setting (off by default) has no effect.

Plan mode overrides the configured vendor permission mode for the invocation.
Native plan mode itself is not a complete shell sandbox; neither is this mapping.
Managed runs reject extra arguments that could override permission, MCP, input,
output, directory or budget settings, both when the model is saved and at spawn. The supported additive flags are Claude's
`--no-session-persistence`, `--no-chrome`, `--disable-slash-commands` and
`--effort`; Codex's `--strict-config` and `--color`; and Antigravity's
`--disable-slash-commands` and `--effort`; and Muse Code's `--reasoning-effort`.
Vibe has no additive flags currently.
Use the dedicated model settings for model choice and permissions.

The run's active-work timeout excludes Octipus approval and delegation waits.
Claude, Codex, Vibe and Muse Code's bridge tool requests have a separate two-hour vendor
wall-clock timeout, including those waits; exceptionally long calls can still
exceed that transport limit.
Reported usage is accumulated, with duplicate Claude message fragments deduped.
Claude/Vibe receive turn caps, and Vibe receives its own token cap. Exact token
accounting remains unavailable for adapters that do not report usage. Antigravity
reports streamed per-step usage and a final aggregate: input already includes
cache reads and output already includes thinking tokens, so neither is added
a second time. Duplicate steps are ignored and a regressing final aggregate
cannot erase usage already observed. On resume the terminal totals include
earlier turns, so only the newly streamed step reports are charged. Token limits use these measured reports;
a vendor request already in flight can still overshoot a limit. Observed bridge
file changes and permission denials contribute to execution evidence, without
counting the outer MCP envelope a second time. Native vendor telemetry can be
incomplete, so counts are observed evidence rather than a complete audit of the
host filesystem.

## Subscription logins and provider terms

Octipus does not sell, resell or pay for model usage. Each CLI signs in with
your own account or key, and your agreement with that provider covers all use
through Octipus. Octipus does not check whether your use fits a provider's
terms. It tells you what they say, and the choice is yours. A provider can
limit or close an account that breaks its terms. This page is not legal advice.

### One login per CLI

Octipus runs the vendor's unmodified CLI. An install model uses the login the
CLI has on this machine, under the OS account that runs Octipus, so there is
one login per CLI. These can run on it:

- every account marked **install** under Administration → Users → Models, which
  is the default for accounts an admin creates;
- agents in shared spaces, for a Claude Code or Codex model with
  `metadata.cliAgent.sharedUse: true`.

Someone who wants their own credential adds a personal model under **Settings →
My models**. It can be one of two CLIs:

| CLI | What the field takes |
|---|---|
| Claude Code | The token that `claude setup-token` prints, or an Anthropic API key |
| Codex | An OpenAI API key or the owner’s ChatGPT account |

For ChatGPT, choose **ChatGPT account** and **Sign in with ChatGPT**. Use the displayed code on the OpenAI verification page, then add the model. The Codex app-server manages the login in the user's private Codex home. Signing in again applies to that user's ChatGPT-backed Codex models and leaves API-key models on their keys.

Octipus stores pasted keys and tokens encrypted on the server and gives them only to the owner’s runs. A personal model on a pasted Claude token has not been tested
with a second Claude account.

### What the providers say

Read on 2026-12-23, GitHub's on 2026-12-25. None of these pages mentions family or household.

| Provider | Wording |
|---|---|
| Anthropic, [consumer terms](https://www.anthropic.com/legal/consumer-terms) | "You also may not make your Account available to anyone else." |
| Anthropic, [Claude Code legal page](https://code.claude.com/docs/en/legal-and-compliance) | Developers may not "route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users", nor "collect, store, or intermediate Claude.ai credentials or session tokens" |
| OpenAI, [terms of use](https://openai.com/policies/terms-of-use/) | "You may not share your account credentials or make your account available to anyone else" |
| GitHub, [terms of service](https://docs.github.com/en/site-policy/github-terms/github-terms-of-service) | "Your login may only be used by one person" |
| Google, [Antigravity FAQ](https://antigravity.google/docs/faq) | "sharing, pooling, or reselling individual entitlements across multiple users is not permitted". Running the unmodified `agy` from another tool is permitted |

Whether Anthropic's rule on storing tokens covers a self-hosted install is
unclear. The terms of Mistral, Meta and xAI have not been read for this page.

### Risk by use

| How the install is used | Risk with a subscription login | What Octipus does |
|---|---|---|
| Only you | Low | An ⓘ on the model card |
| Several people, each on their own credential | Low. Each request uses its requester's own plan or key | An ⓘ on the model card |
| A household on one person's login | Outside the wording above. How strictly a household is treated is unknown. The account owner carries the risk | A warning, no block |
| Schedules, webhooks and many parallel agents working for you | Moderate. Plans assume ordinary individual use | The ⓘ; your spend and turn limits apply as usual |
| Colleagues or other people on one person's login | High. One person's plan serves other people's requests | A warning, no block |
| A second login of one provider to get past a usage limit | High. The accounts can be closed | Nothing in the app. Octipus has no account switcher |

An API key, Bedrock, Vertex or Foundry for Claude, an API key for the other
providers, or a local model avoids the question.

### Where the app says so

- **Models:** each install CLI model has an ⓘ next to its login. A warning
  appears at the top when other accounts can run on a login.
- **Administration → Users:** the same warning, also while you create an
  account.
- **Topic assignments:** a note when the primary and the backup run on the same
  login, because a usage limit can then stop both.
- **Settings → My models:** the credential field says what the chosen CLI takes.

An admin can dismiss the warning. It returns when another login is shared. A
model that passes the server's API keys (`inheritApiKeys`) and the GLM and Kimi
models, which run on a key set in Octipus, show none of this. No notice changes
which model runs.

## In shared spaces

An install CLI model is the operator's personal subscription: it serves agents
in a shared space only when its model row sets
`metadata.cliAgent.sharedUse: true`. In a space each adapter runs in its
declared space mode (`CLI_SPACE_MODES` in `rust/crates/octipus-tools/src/cli_agent/vendors.rs`), where
its native tools cannot act outside Octipus's decision path: Claude-binary
tools (Claude Code, GLM, Kimi) use `--permission-mode default` with the stdio
permission tool, drop pre-approved `allowedTools`, and read no user, project
or local settings file: `--setting-sources=` with a locked `--settings` file
(no allow rules, bypass mode disabled, no project MCP servers, the shell guard
as the only hook), so neither the host's `~/.claude/settings.json` nor a
`.claude/settings.json` in the space's files can pre-approve a tool or add a
hook. (A user-level `apiKeyHelper` or `env` in those files does not apply in a
space either; log the CLI in, or set its environment on the model.) Octipus's
file tools and native writes never write a coding agent's configuration
(`.claude/`, `.codex/`, `.gemini/`, `.agents/`, `.vibe/`, `.mcp.json`) in a
space. Codex runs in the
`read-only` sandbox. Antigravity, Grok Build and Mistral Vibe do not declare
a shared-space mode and are refused in spaces. Muse Code is refused too, for its shared login and session store
([Muse Code](#muse-code)). A commenter's turn uses API models only.
See [SPACES.md](SPACES.md).

## Authentication and fallback

By default the child uses the vendor CLI's stored login/configuration. Octipus
does not automatically inject the backend's API-key environment variables.
Operators who intentionally want that behavior can set
`metadata.cliAgent.inheritApiKeys: true` on the model. Claude's explicit OAuth
token environment variable remains supported. The GLM/Kimi Claude adapters
continue to use their explicitly configured vendor credentials/endpoints.

The CLI's own configuration may itself select metered API authentication; Octipus
cannot infer the final bill from a login. There is no implicit retry from a
failed CLI to the default/API model. Explicit topic backup bindings are still
an operator-configured fallback and can have different billing.

Install the `octipus-mcp` binary beside the backend. The Rust installer builds both binaries.
Missing compiled bridge files fail at startup of the run. Capability details are
shown in the model settings and `/work-plan` for a CLI root.

## One-shot completions (lanes)

A CLI model bound to a lane also answers one-shot completions (a summary, mail
triage, a plugin's `model:complete`). These always run in the CLI's
tool-less mode: prompt on stdin, no native tools, no MCP servers, no user or
project settings, an install row's in an empty directory (a personal row's in
its owner's own one), never the workspace root. Their callers feed in fetched
pages, mail and plugin-written prompts, so a CLI that cannot run without its
own tools (Vibe, Codex) answers no completion: the call fails
with "it has no mode without its own tools". Use such a CLI as an agent model
(`/model`, a role or pipeline stage) and bind an API model, Claude Code or
Muse Code to the lanes. Muse Code reads no prompt from stdin, so its prompt
goes in a private file instead (table below).

The one exception is a plugin's `model:complete` call, by explicit approval
only: its package declares `model.trustedInput` (its prompts carry no
outside data) and an admin approved `model:cli-tools`
([PLUGIN-PACKAGES.md](PLUGIN-PACKAGES.md#model-calls-on-cli-lanes)). Such a
call still runs tool-less on a CLI that can; on Vibe or Codex
it runs with the CLI's normal arguments, in a fresh empty directory, and is
audited with `cliTools: true`. The prompt (system text included, line breaks
and all) goes on stdin, never into the command line, which still refuses any
argument with a line break:

| CLI | How the prompt arrives | Source |
|---|---|---|
| Codex | `codex app-server`: an ephemeral thread (`thread/start`, approval policy `never`, the host's MCP servers off by name; when they cannot be listed, the call is refused) and one `turn/start` with the prompt as text input; the answer is the last agent message, with the turn's token usage | codex CLI |
| Mistral Vibe | `vibe -p --output json …`: a bare `-p` reads the prompt from stdin | Vibe README ("With `-p` and no text, the prompt is read from stdin") |
| Muse Code | Always tool-less (`run.toolset: []` in a config home of its own, no MCP server, nothing trusted). muse reads no prompt from stdin (`--prompt-file /dev/stdin` is refused as not a regular file), so the prompt goes in a 0600 file in a fresh directory, removed afterwards | muse 1.4.18, verified live: "unknown tool … Session tool ids: (none)" |
| Antigravity | `agy --input-format stream-json --output-format stream-json`: one line `{"event":"user","message":{"content":"…"}}` on stdin; the answer is the `result` event's `response`, with token usage. `--print` takes the prompt only as its value and ignores stdin, so it is not used for these calls. | [Antigravity headless mode](https://antigravity.google/docs/cli/headless) |

Antigravity uses this stdin protocol for both agent runs and one-shot
completions. Completions use the managed agent with no MCP servers, verify
its startup identity, and reject any reported tool or native-agent action.
Vibe receives its agent prompt inline or on stdin on Windows. Every other plugin call is refused on a CLI
lane (`409 cli_model`), and every core completion keeps the rule above.

## Session reuse

Octipus hands the vendor CLI its own session id back on the next turn (for
adapters that support it), so the vendor continues the conversation it
already holds instead of Octipus re-sending the whole conversation as a new
prompt each time.

Claude Code, Codex CLI, Grok Build, Muse Code, Antigravity and Copilot support this. Claude and
Grok IDs are minted by Octipus itself and passed on the first run
(`--session-id`). Codex assigns its own ID, captured from `thread.started`.
Antigravity's ID is captured from `init.conversation_id` and passed back using
`--conversation`; a mismatched returned ID is treated as a failed resume,
not silently accepted as continuity. Copilot assigns its own ID too and
continues it with `session/load`. Mistral Vibe is not reused because its
resume support depends on a user-controlled logging setting.

Muse Code uses a caller-minted UUIDv7 with `session/start` and `session/resume`.
It checks that the original session log still exists before resuming and starts
cold otherwise. Non-resumed Muse runs use `--no-session-log`.

### Antigravity runtime and models

The managed integration is validated against `agy` 1.5.8. It loads a private
`octipus-managed` custom agent (`tools: []`, `subagent: false`) with only the
Octipus MCP server. The CLI's init event lists its complete native registry,
not the effective custom-agent tool set; Octipus checks the selected agent,
private working directory, conversation identity and emitted actions instead.

Each invocation gets a private HOME, Gemini configuration and settings override.
Host hooks, plugins, project instructions, status scripts and external MCP
configurations are excluded. The original `antigravity-cli` account directory
is linked as a directory, so native credential refresh locks and atomic token
replacement use the existing store; no private credential is copied. Native
conversations remain in that account store. Runs retain their own settings
files, avoiding concurrent login-mode changes to the workstation's settings.
This is an install-owned integration; personal CLI credentials and shared-space
execution are not supported.

The Models page gets its choices from `agy models`, with coalesced cached
lookups, without a separate Google API model lookup or key. Model availability
and vendor credits depend on the logged-in account. `--effort` supports `low`,
`medium`, `high`, `xhigh` and `max`.

#### Antigravity sign-in

**Models → Edit → Sign-in** offers three ways. None is blocked.

| Sign-in | What it uses | Stored on the model |
|---|---|---|
| Google account (default) | The login of this machine. Sign in once by running `agy` as the user Octipus runs as. See [Subscription logins and provider terms](#subscription-logins-and-provider-terms) | nothing |
| Gemini API key | `GEMINI_API_KEY` of the server, else `gemini_api_key` from the Secrets page | `cliAgent.inheritApiKeys: true` |
| Google Cloud (Gemini Enterprise, formerly Vertex AI) | [Application default credentials](https://antigravity.google/docs/business/authentication) of the server | `cliAgent.signIn: "google-cloud"` |

For Google Cloud, run `gcloud auth application-default login` as the user
Octipus runs as, or point `GOOGLE_APPLICATION_CREDENTIALS` to a service account
file. The project is the `quota_project_id` of the credentials, else
`GOOGLE_CLOUD_PROJECT` of the server, else the service account's own.
`GOOGLE_CLOUD_LOCATION` is optional (`global`, `us` or `eu`). Without a project
Octipus refuses the run, because `agy` would use the service for personal
accounts instead. The `vertex_service_account` secret of the Vertex API provider
is not used here.

#### Live messages for Antigravity (ACP)

Octipus defaults to `agy acp` when the configured executable reports a stable
version of 1.6.4 or newer. A message joins the running turn, and the model reads
it on its next request. The run's private Antigravity configuration gives the
scoped MCP server a 7,200-second timeout.

Older or unrecognized versions default to stream-json. Set
`OCTIPUS_ANTIGRAVITY_TRANSPORT=stream-json` and restart to force that transport
on any version. Explicit `OCTIPUS_ANTIGRAVITY_TRANSPORT=acp` on an older version
keeps the existing ACP mode, where long calls hand off to `wait_for_tool`
after 150 seconds. Below 1.5, an ACP run that reports its version ends at start
and says so. Conversations continue across both transports.

The same private home, settings and `octipus-managed` agent apply. Over ACP
Antigravity does not report which agent it loaded, so Octipus refuses every
permission request for a tool that is not its own, and ends the run at the first
such call. If Antigravity asks for a sign-in, run `agy acp --login` on the
machine as the user Octipus runs as.

`agy` 1.6.5 (checked against its changelog, not yet run here) changes these
for Octipus:

- **A failed model call sends no text over ACP.** Before 1.6.5 the reason came
  as an answer starting with `⚠ agent executor error:`, and Octipus failed the
  run with it. From 1.6.5 such a step sends nothing. A turn in which the
  model showed nothing at all (no text, thought, tool call or output tokens)
  now fails with "Antigravity ended the turn without an answer"; run `agy` on
  the machine to see the reason. A turn that fails after the model had shown
  something can still look successful.
- **Children that start together share the MCP schema cache safely.** Older
  versions could lose the Octipus server's instructions when several `agy`
  processes started at once, as parallel child agents do.
- **stream-json** streams answer text as it arrives, and a cancelled run
  reports the cancellation instead of ending as if the input had closed.

### What invalidates a stored session

Vendor reuse belongs to the root conversation. Children have isolated vendor
conversations and bridge namespaces, and start cold unless they are resumed per
role and task (see
[Resuming child sessions per role and task](#resuming-child-sessions-per-role-and-task)). A fingerprint covers model, configured
provider identity, workspace, stable instructions (the role or root prompt
before its date marker, plus the vault, bridge and skill-index blocks) and tool
schemas. A changed fingerprint starts a new persistent vendor conversation.
Permission mode and plan mode are not part of it: every invocation passes them
again, a resumed one too, so toggling plan mode keeps the conversation. For the
same reason the file-changing tools plan mode withholds are left out of the
tool schemas. Each record also tracks a clear generation and an acknowledged
transcript cursor. The record is written as soon as the vendor starts
answering a turn, so a turn that is stopped or fails after that keeps its
conversation and is not re-sent; a turn stopped before the vendor answered is
re-sent on the next one.
`/clear` invalidates old state even if an old turn finishes afterward.

### What resume actually saves

The next launch sends current guidance and messages the vendor has not yet seen.
This includes intervening answers or corrections from another provider. The
vendor may still process its stored history; actual cached-token usage and cost,
not stdin size, determine savings. A resumed turn re-sends only the volatile
tail of the system prompt (date, memory, attachments, security reminders); the
stable blocks stay in the vendor's first-run prompt. Codex's Octipus MCP
namespace stays stable across root turns, and across the runs of a keyed child
(it follows the resume key), while bridge endpoints and credentials remain
per-run.

### Compaction

When the latest root agent saved a resumable CLI session, `/compact` runs that
provider's native compaction on its exact vendor session ID. The confirmation
names that provider. Automatic Octipus summarization leaves that session alone.
For Muse Code that is `session/compact` over `muse serve` (`compactMuseSession`
in `rust/crates/octipus-tools/src/cli_agent/worker.rs`), in a config home of its own with no tools:
resume the session, compact it, and wait for the compaction item's outcome,
not the acknowledgement. Focus instructions are refused, as for Codex; "nothing
to compact" is reported as such; a missing context limit is explained (see
[Muse Code](#muse-code)).
Selection follows the latest root agent, rather than the timestamps of older
saved provider sessions. Child agents are excluded.

Interactive answers reuse CLI sessions too. Widget source may remain in the
vendor transcript; Octipus's own history stores widget references. If the
latest root has no saved vendor session, `/compact` summarizes the Octipus transcript instead of
compacting an older Claude or Codex conversation. It summarizes a contiguous
prefix, retains recent turns, and publishes a checkpoint with exact message
coverage. Older root vendor records rotate only after successful checkpoint
publication. The next launch carries that checkpoint plus its suffix. A failed,
incomplete or ineffective summary does not rotate them. Turn execution and
maintenance are serialized within one server process. Child task sessions are
kept, because they never held the root transcript.

### Cold fallback

A resumed vendor session can go missing between turns (the id expired,
or the vendor's state was lost). Octipus detects this from the vendor's own
error output, drops the stale stored id, and retries that turn exactly once,
cold, with the full prompt — so a turn is never simply lost because the
vendor forgot its session. The replacement ID is persisted, so the following
turn resumes normally.

A cold launch replays the Octipus transcript, held to half the model's context
window (never less than a 128k-token window): the checkpoint summary if there
is one, then the newest messages that fit, with a line saying how many were
left out. When the vendor reports that the prompt is too long — a cold
transcript, or a resumed conversation too full for another turn — the turn is
retried once, cold, on a quarter of that budget.

### Resuming child sessions per role and task

By default a child agent starts a fresh vendor conversation every time it is
spawned. A child on Claude Code or Codex CLI can instead continue the vendor
session an earlier child left on the same task, when the parent asks for it.

The parent (the agent calling `spawn_child`, native or CLI) sets it by passing
an optional `resumeKey`: a task id of 1 to 200 letters, digits, `.`, `_`, `:` or
`-`. Passing the same key with the same role continues that child's session;
omitting it gives a fresh child, exactly as before. The key is ignored for
native children and for CLI adapters that cannot resume.

The spawner scopes the key by the parent, so unrelated parents in one session
cannot pick up each other's task sessions. The stored key is
`<parent scope>><child role>:<task id>`, where the parent scope is:

- a root parent's role. Not an agent id, because the root is a new worker every
  turn and must land on the same key when it re-spawns the task in a later turn;
- a keyed parent's own resume key, so grandchildren carry the full lineage;
- nothing for any other parent. A non-root parent spawned without a key has no
  stable identity, so its children start cold (and the server logs that the
  key was ignored).

The vendor session is stored in the same per-session record as the root's,
under `<adapter>::<key>`. A keyed child resumes only when all of these hold:

- the stored record's fingerprint matches. For a keyed child it covers the
  model, working directory, role, tool ids (without the lazy discovery tools
  and the file-changing tools) and all stable instructions (role prompt, critical
  rules, delegation, vault and bridge guidance). Changing any of them starts
  cold. A different brief, or different brief- or session-selected skills,
  does not: those follow the prompt's volatile marker and are re-sent on each
  resumed run, as a root's per-turn blocks are;
- the session has not been cleared since the record was saved (`/clear` drops
  every child key along with the root's);
- no other live agent holds the same key. Two concurrent children with one key
  never share a vendor conversation: the second starts cold. This claim is kept
  in memory, so it only guards agents in one server process. A stopped child
  keeps the key until its vendor process exits.

When the run ends the session id is saved for the next child on the task. A
child stopped by a cancel, a timeout or a turn limit (including Claude's
`error_max_turns`) still saves it, but only if the vendor confirmed the session
during that run and no retry has taken the key since. A child stopped for
exceeding its token budget drops the key instead, so the next run starts cold
rather than inherit the spent context. At most 50 child task sessions are kept
per Octipus session; the least recently used are removed first. Compaction
keeps them (see [Compaction](#compaction)).

Root CLI fingerprints include the full tool schemas (except the file-changing
tools plan mode withholds), so any other change to a root's tools starts its
vendor session cold once. Adding `resumeKey` to `spawn_child`
was such a change: existing root Claude Code and Codex sessions started cold
once after the upgrade that introduced it.

## Optional git worktree per coding child

Parallel coding children normally share one working tree, and a Claude Code or
Codex child's edits do not pass through Octipus's own write serialization. An
operator can give each coding child its own git worktree instead. It is off by
default; turn it on with `swarm.worktreeIsolation` (env
`SWARM_WORKTREE_ISOLATION`), described in
[CONFIGURATION.md](CONFIGURATION.md#swarm-config).

A child gets a worktree only when all of these hold; otherwise it runs on the
shared tree as before:

- its role is `coding` and its model is a CLI adapter;
- the session is a dev-mode project (never the per-user sandbox) whose
  directory is itself a git repository root, not a folder inside a larger
  repository;
- the project has no uncommitted tracked changes at spawn time. A worktree
  starts at `HEAD` and would not see them;
- the spawning agent is not already working in a worktree. Descendants of a
  worktree child reuse its worktree rather than creating a nested one.

If the worktree cannot be created, the child also runs on the shared tree.

**Where.** Worktrees are created under `~/.octipus/worktrees/<id>` (the
absolute path in the `OCTIPUS_WORKTREES_DIR` environment variable relocates
this directory), on a
new branch `octipus/<id>` at the project's current `HEAD`. The CLI child uses
the worktree as its working directory. Crash, backup and contract retries of
the same child reuse it; a backup attempt on a native model runs on the shared
tree, and its result is never merged from the worktree. Agents the child spawns work there too, and their
changes are captured by its commit and merge.

**Cleanup.** When the child finishes, the server commits any uncommitted work
on its branch and reports the branch, head, diff stat, files changed and merge
outcome on the child's receipt. It merges the branch into the project's
current branch only when the child finished `ok` from an attempt that ran in
the worktree and the project is still safe to merge into; the exact
conditions and skip reasons are listed in CONFIGURATION.md. A conflict is
aborted and the branch kept. The worktree directory is then removed, and the
branch is deleted with `git branch -d` only if it was merged (or had no
changes). When it was not merged, the child's result notes name the branch
holding the work. A worktree is never removed while it has uncommitted changes
or while its `HEAD` commit would become unreachable; if removal is refused, it
is left in place and the notes say where. While the setting is on, the orphan
reaper sweeps worktrees whose child is gone (for example after a crash): it
removes one only if it is clean and merged into the project, reports the rest,
and skips any whose owning process is still alive.

**node_modules.** A fresh worktree has no dependencies installed. When the
repository root has `node_modules`, the worktree gets a single symlink
`node_modules` pointing to it, and `/node_modules` is added once, with a
comment, to the repository's `.git/info/exclude`. That file is shared with the
main tree, where the line only affects an untracked root `node_modules`.
`swarm.worktreeLinkNodeModules` (default `true`) turns the symlink off.

**Limitations.**

- `node_modules` is shared, not isolated: an install or delete inside a
  worktree changes the project's real dependencies.
- Only coding-role CLI children are isolated. Native agents write through
  Octipus's tools to the shared tree.
- Uncommitted edits in the project are not carried into a worktree; a dirty
  project disables isolation for that spawn.
- Unmerged work stays on its `octipus/<id>` branch (or an
  `octipus/<id>-detached` ref) for a person to review; Octipus never deletes
  an unmerged branch.
- Server-side git calls run with repository hooks and fsmonitor disabled, so
  project hooks do not run on the server's commits and merges.

## Builds and test runs

Several agents that build at once can fill the disk and the memory. So all agents
of an install share `agent.heavyCommandLimit` slots (default 2) for builds and test
runs. A build holds one slot while it runs. Without a free one it waits up to 8
minutes; then it does not start and the agent is told to try later. None starts
below `agent.heavyCommandMinFreeDiskMb` or `agent.heavyCommandMinFreeMemoryMb`
either, and the agent is told which one is short
([settings](CONFIGURATION.md#pipeline-config)).

A build or test run is a command that starts `cargo build`, `test`, `clippy` and the
like, `npm`, `pnpm`, `yarn` or `bun` with a `build` or `test` script, `make`,
`gradle`, `mvn`, `go build`, `pytest`, `docker build` and similar tools, also behind
`cd … &&`, `timeout` or `bash -c`. Dev servers and watchers are not counted.

| Who starts it | Slot |
|---|---|
| Octipus's shell tool, verification checks and evidence hooks | held while it runs |
| Claude Code in `full` mode, or when Claude asks before the command; Codex | held while it runs: a line in front of the command takes the slot |
| Claude Code, when one of its own allow rules lets the command through; Antigravity | starts only when a slot is free, but does not hold it |
| Other CLI agents, and Codex or Antigravity with `agent.cliShellGuard` off | not limited |
| A build in an SSH environment, or inside a script the agent wrote | not limited |

The slots are files under `~/.octipus/heavy`, locked while they are held. A crash
frees them.

## Validation scope

Deterministic tests cover private capabilities, cross-run isolation, invalid
configuration, compiled stdio transport, tool errors, context identity, plan
updates, feedback, permission denial, cancellation, follow-up turns, late
guidance reporting, unqueued context reads, Codex discovery and adapter
arguments. The vendor flags themselves (`--permission-prompt-tool stdio`,
`--input-format stream-json`, Codex `-c mcp_servers=…`, Antigravity managed custom-agent startup) are
only exercised by the opt-in live test and can drift with vendor releases. An
opt-in test (`OCTIPUS_LIVE_CLI=claude-code`, `codex`, `grok-build`, `vibe` or `antigravity` with Vitest's

Approximately 90% coverage of useful everyday workflows is the implementation
target, not a measured compatibility percentage or a promise of feature parity.

### Codemode in CLI runs

Codemode uses raw JavaScript with a first-line `// @options:` directive when
needed. `ALL_TOOLS` is an array of `{name, description}` objects. Tool names
containing punctuation have JavaScript-safe aliases; describe and call the
names returned by discovery. Pass one argument object and await each call.
Script source is limited to 256 KiB UTF-8. Successful text output defaults to
2,000 estimated tokens, with an explicit maximum of 32,000; truncation is marked.
Errors retain a bounded diagnostic even with output disabled. See the
[boundary test report](reports/codemode-boundaries-2026-11-20.md) for measured
limits, async pitfalls, combined calls, storage and repeatable checks.

Every CLI worker with tools also gets Octipus's `codemode` tool, served over the
run's Octipus MCP connection like its other tools. The vendor model writes one
JavaScript script; the script runs inside Octipus (QuickJS sandbox, no network
or files), calls the run's Octipus tools and the external MCP servers as
`tools.<name>(args)`, and only its output goes back to the vendor. Each call a
script makes goes through the worker's `ToolExecutor`: the same permission,
approval, flow-guard and protection checks as a call the CLI makes itself, and
a result withheld from a remote harness is withheld from the script too.

The initial tool list is compact: codemode, discovery and coordination controls.
Ordinary tool schemas (including core groups and direct MCP tools) stay registered
inside Octipus. In a script, `searchTools(query)` finds authorized tools and
`describeTool(name)` returns a signature on demand; `tools.<name>(args)` calls
one. Use scripts for single calls too. This does not depend on the separate
lazy-discovery setting. `ALL_TOOLS` contains only script-callable tools. Explicitly
read-only orchestration helpers, including `get_pipeline_status`, can also run
inside scripts. Control-flow tools such as `spawn_child` and `resume_pipeline`
remain direct calls outside Codemode. `call_discovered_tool` is an outer CLI
bridge wrapper, not a member of `tools` in a script; call the discovered tool
itself from the script. Handler-owned session/owner checks still apply to reads.
API workers with codemode use the same compact policy;
small API models and other workers without codemode retain their existing policy.
When a tool returns images, scripts select which ones to show with
`await showToolImage(result)`; unselected images stay out of model context. Selected images
use the usual media channel, preserving the script's plain-text output.
Read-only briefings retain their permitted direct readers. If codemode becomes
unavailable after repeated failures, the usual direct/discovery interface returns.
Already retained schemas in a resumed vendor conversation are not erased by this
change; a fresh CLI conversation is needed to reclaim that previous context.

- External MCP servers with `codemode` exposure (the default) are reached only
  from scripts; `mcp_list_tools` reports how many tools each holds for them.
- The bridge bounds a `codemode` call by the script's own `timeout_ms` (at most
  five minutes), not the default per-call budget.
- Scripts cannot call the vendor's native tools (Claude Code's Bash, Codex's
  shell): those run inside the CLI process. For Muse Code, Antigravity and Grok
  Build, whose only tools are Octipus tools, a script reaches everything the
  run can do.
- Claude Code's own experimental code mode (`CLAUDE_CODE_EXPERIMENTAL_CODE_MODE`,
  a persistent `REPL` tool) is not turned on by Octipus. Where a model row's
  environment turns it on, Claude's REPL calls the Octipus tools, `codemode`
  included, as functions; the two executors nest rather than conflict.
  Octipus does not detect it: the tool list is fetched before Claude's
  `init` event reports its own tools.

### Lazy discovery

CLI workers advertise the same core tool schemas as direct workers when lazy
mode is enabled. `list_tools`/`describe_tool` discover long-tail tools, and
`call_discovered_tool` dispatches through the original exact-membership and
permission checks. MCP discovery returns bounded summaries; exact tool schemas,
resources, URI templates and prompts are retrieved on demand. Catalog change
notifications refresh metadata without preloading resource contents.


### Approval waits in managed CLI runs

An unanswered approval pauses both the active-work budget and the bridge's
execution deadline, but a managed CLI run
waits at most five minutes for it. Expiry fails the run and cancels its pending
requests; it never grants permission or executes the waiting command. A tool
caller disconnecting during approval also fails the run immediately. Queued
calls whose callers disconnected are discarded before execution. Completion
while an approval is still pending is recorded as failure, not success.

Octipus shell tools use a separate `/tmp`. Keep test virtual environments in
the project/workspace so both the CLI and sandboxed verification can use them;
a missing host `/tmp` executable is not a reason to request elevated access.

### Chat image attachments

CLI chat turns skip auxiliary OCR. Claude receives original image bytes as
base64 image blocks in its stream-JSON user message; Codex receives original
workspace file paths through `--image`; Muse Code receives base64 image parts
in its MSP `turn/start` input. All three include newly attached
images on resumed turns. Other adapters receive explicit original file references
and instructions to inspect them with native image-reading tools.

Image paths are resolved against the session workspace before launch. Missing,
oversized, or unsupported CLI images are reported rather than converted to text.
Raw image bytes are omitted from prompt dumps. What API models get is in
[Images and audio](MEDIA.md#an-image-in-the-chat).


### Evidence, decisions, prerequisites and runtime caches

Read-only stages report evidence and proposed contract/visible-plan updates in
handoffs for the coordinator to record. They must not edit the contract or
product files. If a read-only write still occurs, the pipeline pauses with
`readOnlyViolation`, preserving the report and parsed verdict for inspection;
the item is not failed or redispatched for a cosmetic correction.

`environmentBlocked` must identify a required contract gate or declared runtime
prerequisite. An ad-hoc probe failure gets one corrective retry of the same
stage/attempt before an environment pause. Package-local dependencies must be
probed from their package cwd; unavailable coordinator-only plan tools produce
`coordinatorRequest` instead of an environment failure. Visible-plan status
criteria are rejected by the planning tool; legacy criteria are checked by the
coordinator before dispatch and omitted from workers' product checks once met.

A handoff can report `blockedOnDecision: {itemId, question, options?}` referencing
the current item or a pending user-decision item in this run. Stages use this
handoff even when item text names the coordinator-only `request_user_approval`.
The coordinator asks a real question, records its answer and actor atomically,
and continues the saved stage. The item used to route the question keeps its
status and must complete its own stages. The recorded answer is included again after
restart and in subsequent stages for both the blocked item and the routing item.
Forwarding the answer to the routing item does not waive its artifact contract.
A missing answer pauses with `pendingDecision`. This happens before artifact/command contracts,
so the worker need not fabricate edits while waiting. After a recorded decision,
verification-only implementation is valid for that attempt when it executes the
required checks; it is never asked to manufacture a file change.

Use `plan__add_items` with `beforeItemId` to insert a prerequisite before an
existing item. Root `update_pipeline_items` supports `beforeItemId` on each
addition. Edits apply at stage boundaries, including during retries. An inserted
prerequisite can defer the current item; its stage checkpoint is restored after
the prerequisite, retaining the interrupted item's implementation, QA ledger
and its own retry budget. Prerequisite retries do not consume the deferred
item's retries; global traversal counts remain intact across recovery.

Host-service shells mount `~/.cache/ms-playwright` read-only, plus an absolute
operator-configured `PLAYWRIGHT_BROWSERS_PATH`, and supply that browser location
to Playwright even with a temporary tool home. A project shell can also read the
same principal's canonical workspace for contract evidence. Package stores
default to `/tmp/octipus-pnpm-store`, outside the repository.

Environment diagnostics are scoped to the item, node and attempt that emitted
them. Completing or skipping that item clears the block, including queued
skips; a stale metadata writer cannot reinstate it. Status does not advertise a
previous item's diagnostic as the next item's blocker.


### Pipeline recovery fixes (27 October 2026)

The date-blocked item report previously duplicated issue #66. It is tracked as
**#69** here; #66 remains the unavailable stage approval-tool report.

- #54: profiles can name accessible target repositories and additional repo paths.
- #55: `allowTimedOutCommands` is an explicit, user-approved opt-in for covered
  self-timeouts. The default retains recovery review for possible partial effects.
- #62: local plan bookkeeping bypasses mutation recovery; legacy uncertain plan
  records are acknowledged as local bookkeeping, with normal permissions intact.
- #63: decision answers never finish their routing item. Root item edits can reopen
  settled work without losing its id or result evidence.
- #64: an uncertain executed command counts as run and carries its recovery record
  id. The stage parks for recovery before the zero-command evidence check. Resume
  handles and status expose `recoveryRequired`; a resume can present the review
  through its coordinator even if the stage was unattended.
- #65: personal shell sandboxes mount `~/.gitconfig` and `~/.config/git/config`
  read-only. Space runs retain their separate tool-home identity. Required gate
  variables inherited from the host are preserved in personal shells.
- #66: the stage prompt uses `blockedOnDecision` to request approvals through the
  coordinator, including for the current item.
- #67: pipeline stage workers wire detached spawning, collection and steering
  before starting the worker. `spawn_child` returns a pending handle. Replacement
  workers after provider retries also aggregate their children's execution
  receipts, including uncertain-action record ids.
- #68: failed runs accept audited item edits and reopen operations before resume.
  The visible plan shows the failed active item as blocked and follows its resume.
- #69: a stage may return `deferredUntil` (an ISO timestamp with timezone) and
  `deferredReason` in its handoff. The run pauses with `resumeAfter` and
  `deferredItemId`, without consuming an artifact failure or a retry. A durable
  30-second sweep wakes it on the date, using normal scope and replay review.
  Stopping the run prevents the wake. A wake error is exposed as
  `deferredWakeError` and stops automatic retries. An audited edit or reopen of
  the deferred item clears the date, allowing an explicit waiver before resume.

Status history defaults to the newest 20 events. Use `historyLimit` (up to 50)
and `historyBeforeSeq` with `historyNextBeforeSeq` to page older events; use
`itemOffset`/`itemLimit` for large plans. Oversized evidence is compacted inside
the JSON object, with `outputCompacted: true`, before reaching the bridge's text
limit. Detailed history remains available through the cursors and stored events.


### yakpo pipeline diagnostics (28 October 2026)

- #70: detached pipeline handles are explicitly marked as pipelines. They cannot
  be passed to `steer_child`, which targets one worker; refusal now names that
  limitation and is logged at warn level. Inspect `get_pipeline_status`; stop the
  pipeline before changing its active item through `update_pipeline_items`, keep
  its full existing detail and acceptance requirements, and resume afterward.
  This does not add live steering to pipelines or rewrite an item's requirements.
- #71–#72: process-control and elevated command checks preserve quote boundaries.
  Search patterns and test flags are data, including regex alternatives such as
  `chmod|shutdown`. Actual command positions behind supported launchers, shell
  command strings and active substitutions remain checked. Reverse-shell and
  destructive-content rules retain their conservative behavior. Heredocs and
  here-strings are checked as possible source unless their consumer is provably
  data-only; this includes shell stdin paths and indirect consumers such as find.
- #71: preflight refusals log a credential-redacted command. Trusted content-policy
  refusals also carry their rule through execution receipts; a stopped stage's
  retry names Octipus policy instead of attributing the stop to its own probe.
- #73: `grep`, `rg` and `git grep` exit 1 with empty stderr is `no_match`, logged
  at info level and counted as an executed command without a tool error. Exit 2,
  diagnostic stderr, killed processes and ambiguous compound-command failures
  remain errors.

Read-only pipeline verification checks retain their approved target when a
trailing `# octipus-fallback: reason` comment is added for the CLI network guard.
The comment does not authorize changed URLs, request bodies, headers, redirects
or additional commands.


### CLI catalog and quota status

Grok Build lists account models using `grok models`. Its `grok usage --json`
command is available in CLI 1.0.77, but can refuse plan usage without its
background service and direct the owner to interactive `/usage`. Octipus does
not infer remaining plan allowance from local token counts.

The z.ai GLM and Kimi adapters run Claude Code against their configured
Anthropic-compatible endpoint. Their model catalogs use those same credentials
and service. For Kimi Code subscriptions, configure `kimi_api_key` in Secrets &
Credentials (or `KIMI_API_KEY`); this selects the Kimi Code coding endpoint.
Choose a model from its account catalog. If exactly one model is available it
can be used directly; multiple models require an explicit selection. The old
hardcoded Kimi model is not applied to a coding-plan account.

Legacy `MOONSHOT_API_KEY` / `moonshot_api_key` bindings preserve the old Moonshot
API endpoint and default model. An explicit `MOONSHOT_ANTHROPIC_BASE_URL` always
wins. This avoids silently switching existing API users to a different service.
Save a coding-plan key under `kimi_api_key` to select the coding service. Native Kimi OAuth login is not this Claude adapter's key.

z.ai and Kimi Code report live plan windows with used percentages and reset
information. These read-only requests use the CLI's own key on its configured
official host. Requests are coalesced and cached for a minute; failures display
as unavailable, not zero. Unsupported proxy/API endpoints do not send credentials
to a different quota service. See the vendors' own implementations:
[z.ai plan usage](https://github.com/zai-org/zai-coding-plugins/blob/main/plugins/glm-plan-usage/skills/usage-query-skill/scripts/query-usage.mjs)
and [Kimi managed usage](https://github.com/MoonshotAI/kimi-code/blob/main/packages/oauth/src/managed-usage.ts).

Claude Code reports its plan windows while a run goes. Codex requests its
ChatGPT limits from the app-server when opening a run and receives updates
during the turn. Octipus keeps the latest reported windows and their reset
times. The install's login is shown in the status panel. A personal ChatGPT
account has its own quota record, separate from the user's API-key model.
A recorded subscription reset can delay a run on that account. The numbers
reflect the last report and can miss usage elsewhere. API-key sessions
may provide no subscription windows.

Separately, quota badges indicate blocks recorded by Octipus, not a remaining
subscription balance. Grok, z.ai and Kimi use their actual quota-provider IDs,
independent of their display names. Grok's managed headless runtime cannot
currently retrieve a plan balance and labels it unavailable.

**Last updated 2026-12-26.** Checked against the Rust source. Examples were reviewed in code without running a live instance.
