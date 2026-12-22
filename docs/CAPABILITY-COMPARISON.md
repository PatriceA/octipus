# Capability review

Use these references to evaluate the capabilities and limits of the current Rust backend against your own workloads.

| Area | Current reference | What still needs evaluation |
|---|---|---|
| Agent execution | [Agent architecture](AGENT-ARCHITECTURE.md) | Task correctness, suitable delegation, and provider-specific tool reliability |
| Tool permissions | [Tools API](API.md#tools) | Coverage of each integration and external execution boundary |
| Swarm evidence | [Swarm reliability](SWARM-RELIABILITY.md) | Independent acceptance criteria; receipts do not certify correctness |
| Knowledge and documents | [RAG](RAG.md), [Documents](DOCUMENTS.md) | Retrieval quality and extraction accuracy on your corpus |
| Channels and voice | [Channels](CHANNELS.md), [Voice](VOICE.md) | Live credentials, provider behavior, and client-specific interaction limits |
| Deployment | [Configuration](CONFIGURATION.md), [Docker](DOCKER.md) | Deployment-specific isolation, recovery, and resource requirements |
| Validation | [Testing](TESTING.md) | Live-provider quality remains separate from fixture-based CI |

The [native routes](../rust/crates/octipus-api/native-routes.json), [MCP tools](../contract/mcp-tools.json) and [WebSocket messages](../contract/ws-messages.schema.json) define the available interfaces.

**Last updated 2026-12-21.** Checked against the Rust source and local documentation links. Runtime examples were not executed.
