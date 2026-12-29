# Plugin system

Use this guide to choose a plugin runtime and find the authoring and installation workflow for the Rust backend.

| Runtime | Use it for | How it runs |
|---|---|---|
| `wasm` | Tools distributed as a WebAssembly component | The Rust host runs a `wasm32-wasip2` component in Wasmtime and exchanges MCP messages over WASI stdio. |
| `package` | Tools served by a separate executable | The host starts the manifest’s MCP server over stdio with the plugin sandbox configured for the install. |
| `in-process` | Agent loop hooks | A WebAssembly component exports the hook WIT interface. The package requires a separate in-process approval for its content hash. |

## Author and validate a plugin

The [Rust SDK template](../rust/crates/octipus-plugin-sdk/template) declares a tool and its package manifest. For example, create a package source with `octipus plugin new my-plugin`, then use `octipus plugin build my-plugin` and `octipus plugin test my-plugin` with the Rust WASI target installed. The [authoring CLI](../rust/bin/octipus/src/plugin_cli.rs) defines the command options. [Plugin packages](PLUGIN-PACKAGES.md) covers manifests, content approval, host API scopes, signing and installation.

The [Reader](../rust/plugins/reader) example completes work inside one tool call. [Research](../rust/plugins/research) starts a background run and reads it back by ID.

## Provide an AI model

A `wasm` or `package` plugin can serve a model API of its own. An administrator binds its models to single lanes; they are never the chat's own agent or a fallback. An OpenAI-, Anthropic- or Gemini-compatible endpoint needs no plugin: add it as a [custom provider](CUSTOM-PROVIDERS.md). See [Model providers](PLUGIN-PACKAGES.md#model-providers) and the [example](../rust/plugins/example-provider).

## Root agent hooks

An in-process component declares `"runtime": "in-process"` and points its `entry` at a `.wasm` component. For example, a component can export the tool-result hook to transform a result before the next model call. The [hook runtime](../rust/crates/octipus-plugins/src/in_process.rs) binds the WIT interface and calls the approved component. Review the [runtime and approval rules](PLUGIN-PACKAGES.md#runtimes) before enabling it.

## Legacy plugins

The backend lists legacy JavaScript plugins from `~/.octipus/legacy-plugins/` as disabled. Rebuild legacy plugin tools as a WASM component or as a separate stdio MCP server, then install the result as a plugin package. For agent loop extensions, use an in-process WASM component. The Rust host does not execute JavaScript extension modules from `~/.octipus/extensions/`.

**Last updated 2026-12-28.** Model providers added from the source and its tests; the rest was checked on 2026-12-21 without running the examples.
