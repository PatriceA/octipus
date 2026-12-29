# The example plugins

Octipus ships two example plugins, **Reader** and **Research**: reference
implementations of a package plugin ([PLUGIN-PACKAGES.md](../../docs/PLUGIN-PACKAGES.md)).
Read them before you write your own.

They are Rust crates compiled to a WebAssembly component (`wasm32-wasip2`)
that serves MCP over WASI stdio under Wasmtime:

- [`reader`](reader)
- [`research`](research)

Each has a page in `ui/`, which runs in the browser in a sandboxed frame.

## Reader: a call that does its work at once

Reader reads a web page in a clean view and turns it into notes and tasks:

- **Tools with effects.** Its four tools are declared in
  `octipus-plugin.json` with the narrowest true effect: `read_url` and
  `reader_action` are `read`, `save_note` and `create_tasks` are `write`.
- **Host API scopes for work inside one call:**
  - `web:read`: the host fetches the page through its SSRF guard;
  - `model:complete`: the user's everyday model;
  - `notes:write` and `tasks:write`: the calling user's own data.

## Research: work that outlives the call

Research runs deep research on a question in the background and saves the
cited report to the user's documents:

- **Long work without a long token.** A call's host token lives at most 30
  seconds; research takes minutes. `start_research` (`write`) asks the host
  for a background run of its research agent (`agent:run`), as the user, and
  keeps only the run id. The host runs it under the user's permissions,
  budgets and protection routing.
- **Reading it back in a later call.** `research_status` (`read`) reads the
  run by its id: a read tool may read a run, only a write tool starts one.
- **Saving as a document.** `save_report` (`write`) saves the finished report
  with `documents:write`, and updates that same document when saved again.

## Example provider: a model of its own

[`example-provider`](example-provider) serves an AI model
([model providers](../../docs/PLUGIN-PACKAGES.md#model-providers)) from a
made-up HTTP API. It is a starting point to copy, not a bundled plugin: it is
not listed under *Bundled*. Change its host, request and reply, then `octipus
plugin pack` it and install the archive.

## Tests

The Rust tests are in `rust/crates/octipus-plugins/tests/`:
- `reader.rs` and `research.rs` cover each plugin;
- `registry.rs` installs and starts the Reader through the plugin service and
  compares its answers with the ones saved from the former Node version.

`tests/web/reader-plugin.spec.ts` and `research-plugin.spec.ts` test the pages.

## Installing them

The source has no built component. Pack each plugin from the repository root and
unpack it into `plugins/`, which git ignores. A backend started from the
repository root reads that directory:

```sh
for p in reader research; do
  octipus plugin pack "rust/plugins/$p" --target-dir /tmp/octipus-plugins --out "/tmp/$p.tgz"
  mkdir -p "plugins/$p"
  tar xzf "/tmp/$p.tgz" -C "plugins/$p" --strip-components 1
done
```

`OCTIPUS_BUNDLED_PLUGINS` names another directory.

An admin installs either under **Admin → Plugin packages → Bundled**, or with `POST /api/plugin-packages { "bundled": "reader" }` (or
`"research"`). The list of names is `SHIPPED_PLUGINS` in
`rust/crates/octipus-plugins/src/service.rs`.

Like any package, each is installed disabled, and enabling it needs its host
scopes approved:
- Reader's `web:read`, `model:complete`, `notes:write` and `tasks:write`;
- Research's `agent:run` and `documents:write`.

Shipping with Octipus gives them no other trust.

## Your own plugins

Start a plugin with `octipus plugin new <name>`: it creates a crate from the
SDK template (`rust/crates/octipus-plugin-sdk/template`). Then:

1. `octipus plugin build --check` builds it.
2. `octipus plugin test` runs its tests.
3. `octipus plugin pack` packs it.

Keep its source in a directory of yours, not here:
- the installed copy lives in `<workspace.rootPath>/plugin-packages`;
- its data lives in `<workspace.rootPath>/plugin-data`.

See [Where plugins live](../../docs/PLUGIN-PACKAGES.md#where-plugins-live).

**Last updated 2026-12-24.** Both plugins were packed, listed and installed with the steps above.
