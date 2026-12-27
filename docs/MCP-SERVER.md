# MCP Server

The standalone Rust binary `octipus-mcp` that exposes Octipus capabilities as MCP tools for CLI models like Claude Code and Antigravity (`agy`).

## Tools

| Tool | Description |
|------|-------------|
| `octipus_search` | Search the web via SearXNG |
| `octipus_fetch_page` | Fetch and extract text from a URL |
| `octipus_list_agents` | List running agents with status |
| `octipus_spawn_agent` | Spawn a new autonomous agent |
| `octipus_stop_agent` | Stop a running agent |
| `octipus_send_agent_message` | Send a task to an idle/completed agent; returns a processing receipt. Read agent events for the outcome. Busy agents return an error. |
| `octipus_get_agent_events` | Get agent events (polling with cursor) |
| `octipus_list_sessions` | List recent chat sessions |
| `octipus_get_messages` | Get messages from a session |
| `octipus_list_models` | List available AI models |
| `octipus_model_health` | Get model health status |
| `octipus_chat` | Send a message through the root agent. `mode` (`queue`, `steer`, `auto`) decides what happens while a turn of yours runs in the session; the answer's `Delivery` says what happened |
| `octipus_list_tools` | List available tools |
| `octipus_execute_tool` | Execute a registered tool subject to caller permissions |
| `octipus_list_skills` | List domain knowledge skills |
| `octipus_get_skill` | Get skill details |
| `octipus_create_skill` | Create a custom domain knowledge skill |
| `octipus_update_skill` | Update an existing skill |
| `octipus_delete_skill` | Delete a custom skill |
| `octipus_search_knowledge` | Search the RAG knowledge base |
| `octipus_index_file` | Index a file into the knowledge base |
| `octipus_create_recurring_task` | Create a scheduled task |
| `octipus_list_recurring_tasks` | List recurring tasks |
| `octipus_update_recurring_task` | Update a recurring task |
| `octipus_delete_recurring_task` | Delete a recurring task |
| `octipus_generate_image` | Draw with the Image generation lane; returns MCP `image` parts |
| `octipus_describe_image` | Have the Vision lane describe a base64 image |
| `octipus_transcribe_audio` | Transcribe base64 audio with the Transcription lane |
| `octipus_speak` | Speak text with the Speech lane; returns an MCP `audio` part |

The server names no workspace, so its tools work in the account's default
workspace and see what applies to everything. Entries of other workspaces do not
appear.

The table above shows commonly used tools. The [MCP tool contract](../contract/mcp-tools.json) lists 88 tools. Ask the running server for `tools/list` to see the tools available to its account.

### Compact toolset (`--toolset compact`)

A client that loads every tool schema up front pays for all 88 of them on each
request. Start the server with `--toolset compact` (or
`OCTIPUS_MCP_TOOLSET=compact`) and it offers three tools instead, after the
search-and-execute pattern:

| Tool | What it does |
|------|--------------|
| `octipus_search_tools` | `query` (and optional `limit`, default 10) → matching tool names and one-line descriptions, plus how many are available |
| `octipus_describe_tool` | `name` → that tool's description, input schema, and output schema/annotations when it has them |
| `octipus_call_tool` | `name`, `arguments` → that tool's own result, unchanged (text, images, audio, `isError`) |

The full set is registered on an inner server reached over an in-process MCP
connection, so a compact call is validated, time-bounded and module-gated
exactly like a direct one: a tool whose module or capability is off is neither
found nor callable. An unknown name or rejected arguments come back as a tool
error. The default stays `full`; an unknown toolset name stops the server.

Use it for clients without tool search or code mode of their own. Claude Code
already defers MCP schemas (tool search), and its code mode calls MCP tools as
functions, so it needs neither.

### Media (`media` group)

The four media tools ([MEDIA.md → Over MCP and HTTP](MEDIA.md#over-mcp-and-http))
are each shown only while their capability is configured (`draw`, `see`,
`hear`, `speak`, read from `GET /api/modules` every minute), so a client never
sees one that would answer 409. Transcription and speech are also hidden while
the voice module is off. Images and audio travel as base64: the server reads no
local files.

### Retries without duplicates (`clientRequestId`)

`octipus_chat`, `octipus_spawn_agent`, `octipus_create_task`,
`octipus_create_pipeline` and `octipus_create_recurring_task` take an optional
`clientRequestId`, sent to the backend as `Idempotency-Key` (see
[API](API.md#idempotency-keys)). Use a fresh value per new request and the same
value when retrying it: the first call's result comes back instead of a second
message, agent, task, pipeline or hook. When none is given the tool generates
one for that call.

The server gives up on a backend request after 25 s, but a chat turn keeps
running. A timed-out tool now answers that the work may still be running and
names the `clientRequestId` to retry with; the retry waits for the running turn
(up to ~20 s) and returns its answer, or says it is still running and in which
session (`octipus_get_messages`).

Inside a CLI agent run, every Octipus tool that changes something also takes an
optional `clientRequestId`: a retried call whose first response was lost gets
that response instead of running again (kept for the run; the same key with
different arguments is refused with `CLIENT_REQUEST_ID_REUSED`). `create_pipeline`
keeps its key for 24 h, so a retry on a later turn returns the existing
pipeline.

Direct execution runs unattended: ASK actions return an approval-required error.
Configure reviewed permissions before automation; possession of an MCP/API token
does not bypass the permission gate. See [Tools API](API.md#tools).

## Setup

Use the `octipus-mcp` binary from your Octipus installation. Make it available on the MCP client’s `PATH` or use its absolute path in the client configuration. Stdio is the default transport. For HTTP mode, supply the transport key through the service environment before starting the listener.

## Backend authentication

Set `OCTIPUS_API_KEY` to a personal access token (preferred) or a session JWT.
Alternatively, set both `OCTIPUS_USER` and `OCTIPUS_PASSWORD` for an account without
TOTP; the bridge uses `/api/auth/login-mobile` and refreshes according to the
returned expiry. Credential mode retries a backend `401` once after refreshing.
API-key mode takes precedence and does not retry authentication failures.

## Claude Code (`.mcp.json`)

```json
{
  "mcpServers": {
    "octipus": {
      "command": "octipus-mcp",
      "env": {
        "OCTIPUS_URL": "http://localhost:3005",
        "OCTIPUS_API_KEY": "<your-jwt-or-api-key>"
      }
    }
  }
}
```

## Antigravity / agy (`.gemini/settings.json`)

```json
{
  "mcpServers": {
    "octipus": {
      "command": "octipus-mcp",
      "env": {
        "OCTIPUS_URL": "http://localhost:3005",
        "OCTIPUS_API_KEY": "<your-jwt-or-api-key>"
      }
    }
  }
}
```

## Browser Extension via MCP

CLI models can interact with your real browser through the MCP bridge:

```
octipus_execute_tool(tool_id="browser-ext", tool_name="get_tabs", args={})
octipus_execute_tool(tool_id="browser-ext", tool_name="screenshot", args={})
octipus_execute_tool(tool_id="browser-ext", tool_name="extract_content", args={"selector": "main"})
octipus_execute_tool(tool_id="browser-ext", tool_name="navigate", args={"url": "https://example.com"})
```

Requires the Chrome extension to be connected. See [Browser Extension](BROWSER-EXTENSION.md).

## HTTP transport

```bash
octipus-mcp --transport http
```

The legacy HTTP+SSE listener defaults to `127.0.0.1:3010`; use `--host` (or
`MCP_HOST`) and `--port` to change it. `MCP_API_KEY` is mandatory for HTTP mode
and must accompany both `GET /sse` and `POST /messages?sessionId=<id>` as a Bearer
token. Each SSE connection owns a separate protocol session; requests dispatch
through the SDK and results return over that connection.

`CORS_ORIGINS` defaults to `http://localhost:3007`; requests declaring another
origin are rejected. Native clients without an Origin header still need the
key. All clients use the same backend account configured through `OCTIPUS_*`;
this is not per-user authentication. Use TLS for remote deployment. This is
the legacy HTTP+SSE transport. See the [Rust entry point](../rust/crates/octipus-mcp/src/main.rs) for configuration and lifecycle.

**Last updated 2026-12-27.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
