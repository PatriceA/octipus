# Handoff e10bac8d — 3j-3b-5b Dark route groups topics, roles, tools (closed partial)

Status: **closed as partial (user decision 2026-12-10, "5b 2").** The item's scope is topics, roles and tools, all three ported dark (commits `15e04c32`, `95da80a2`) with run-vs-run parity against Node. sessions move to **3j-3b-5c**; agents and chat move to **3j-3b-5d**, which runs after the remaining tool-group executor items (g12). See "Partial close" at the end.

## What landed (commit `15e04c32`)

### `rust/crates/octipus-api/src/routes/topics.rs`

This file ports `src/api/routes/topics.ts`. The routes are mounted only when `OCTIPUS_RUST_DARK_GROUPS` names `topics`.

- **`GET /api/topics`**
  - Anonymous callers get 401. Non-admins get labels only.
  - Admins get the primary and backup binding from `topic_roles`, and the extras from `topics_config`. Legacy rows fold into their lane, and the canonical row wins.
  - `real` columns are read as text, because that is what node-postgres parses. `0.7` stays `0.7`.
  - For the media lanes, the answer includes the effective model and the off reason. They come from a port of `resolveMedia`:
    - see: vision lane, then the default model if it reads images;
    - ocr: OCR lane, then vision lane, then the default model;
    - draw, hear and speak: one lane each.
  - The key order matches Node's.
  - The `TOPICS` labels and descriptions were extracted verbatim from `src/models/topics.ts`.
- **`PATCH /api/topics/{topic}/config`**
  - PATCH semantics: an absent field keeps its value, and `null` clears it.
  - A retired topic name is canonicalised.
  - Errors: 404 for an unknown topic, 400 for a personal executor model.
  - A non-integer `maxTokens` gives a 500, as Node's integer-column error does.
- **`PUT /api/topics/{topic}/binding`**
  - Refusals:
    - an unknown model gives 400; a personal model gives 403;
    - primary and backup naming the same model gives 400;
    - the embedding lane refuses providers without `embed`. The list follows the router order: ollama, openai, gemini, mistral, zai, voyage, local-engine, plus litellm when `litellm.proxyUrl` is set;
    - the speech lanes refuse a model whose speech direction is wrong. The check reuses `voice::speech::direction`, now `pub(crate)`.
  - Only the rows that change are written.
- **`POST /api/topics/assign-all`**
  - Binds the model as primary for the five single-model chat topics, demotes the other primaries, then applies `setDefaultModel`.

**Cross-process fix.** A model-row write deletes Node's `kv_store` model keys (`invalidate_node_cache`) and publishes `capabilities:changed` (`{at}`). That is the channel Node's `notifyCapabilitiesChanged` uses to reach other processes. Without it, the first comparison showed Node's `/api/knowledge/readiness` and `/search` still reporting "not configured" after a Rust embedding binding: 177 differences in `37-knowledge-native`. After the fix those HTTP differences are gone.

### Wiring and tests

- `lib.rs` `dark_api_routes`: a `topics` block, and `#[allow(clippy::too_many_lines)]` because the function holds one block per group.
- `routes/mod.rs`: the `mod topics;` line. `routes/voice/mod.rs`: `speech` is now `pub(crate)`.
- `tests/agents_dark.rs`:
  - new `dark_topics_read_and_write_like_node` covers every branch above against a throwaway Postgres;
  - `dark_switch_mounts_only_ported_groups` now expects `/api/topics` native when the group is dark and proxied (502) when it is not.

## Parity evidence (topics only; not the item's criterion 2)

Run-vs-run on the same host used `TMPDIR=/home/patrice/octi-qa-e10bac8d-aaaaaaaaaaaaaa` (45 characters, not hidden, removed afterwards) and `CONFORMANCE_ONLY=health,auth,model-setup,models,knowledge-native,skills-native,agents-recording`. These are all the scenarios that call `/api/topics`. Node was recorded with `npm run record`, then the Rust front with `OCTIPUS_RUST_DARK_GROUPS=topics`, and the two runs were compared with `compareDirs`.

| Run | Result |
|---|---|
| `20261210T082314Z-3905576-31313` (before the capabilities fix) | 2 differ: `37-knowledge-native` 177 (the readiness issue above), `36-skills-native` 1 |
| `20261210T082715Z-3919576-14504` (after the fix) | exit 1. All HTTP exchanges are equal. `53-agents-recording` ✓. The only differences are the docker container name (`-node-…` vs `-rust-…`) inside the setup-error text of 36 and 37. Those setup steps fail in both runs because the subset skips the scenarios that create `conformance_bob`. |

The whole-run comparison (all recordings) is still owed. It belongs at the end of this item, once all six groups are dark.

## Remaining scope for the next run (in suggested order)

1. **roles** (4 operations). This needs the role registry in Rust:
   - the built-in role configs in `src/core/agent/roles/<name>/config.ts` (14 folders);
   - `role-registry.ts`, `role-rules.ts`, `seed-roles.ts` `roleDefinitionOfRow` and `retired-tools.ts`;
   - plugin-contributed roles;
   - `unknownToolIds`, which reads the manifest ids of the tool registry.

   Node keeps `ROLE_CONFIGS` in memory. A Rust write is invisible to Node's spawner until a cross-process reload exists, so check whether `roles` rows have a notify channel.
2. **tools** (9 operations; the filesystem and shell execute routes are already native). This needs the tool manifests:
   - `/api/tools`, `/all`, `/{id}`;
   - the role-map;
   - reload;
   - permissions (`security` settings).

   `root_tools.json` (c9da4a2d) holds tool names, not group manifests.
3. **sessions** (31 operations). Most are database-backed: list, desk, stats, get, messages, patch, delete, plan, monitors, model-controls, execution-environment, files, changes and diff, context, inline-ui, distill-nudge, learning, attachments, complete. The running-agent check needs `AgentManager` in `octipus-api`.
4. **agents** (14 operations): spawn, message and stop need `octipus_agent::agent_manager` owned by `octipus-api`.
5. **chat** (4 operations): `POST /api/chat` runs a turn through `AgentService`. Approvals need the `PermissionManager`.

## Deviations

- Topic config writes do not reach Node's in-memory `topics_config` cache, which the agent runtime uses for executor and sampling overrides, until the cutover (c9764a53). Node keeps that cache without a notify channel.
- `resolveMedia` without a session applies no protection level. If `protection.localOnlyFrom` could be 1, Node would refuse remote rows here. The code marks this with `ponytail:`.
- The embedding provider list is static (Node's router order). `litellm` is included when `litellm.proxyUrl` is set, read from the settings service. Node decides this once, when its router is built.

## Implementation verification (D11: changed crate only)

`HEAD` `15e04c32` plus this handoff. Rust commands ran from `rust/`.

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` (gate-run `20261210T083224Z-3961396-15597`) | 0 | cleanup ok |
| `cargo deny check` | 0 | advisories, bans, licenses, sources ok |
| `cargo nextest run -p octipus-api --test agents_dark --no-fail-fast` (`20261210T083120Z-3949690-12839`) | 0 | 10 passed |
| `cargo nextest run -p octipus-api --no-fail-fast` (`20261210T083337Z-3966539-7445`) | 0 | 559 passed, 2 skipped |
| `cargo build --release --bin octipus` | 0 | |

No baseline, `native-routes.json`, `src/` or contract file changed. No push and no GitHub action.

## Known-issue candidates

None found.

## Parked follow-ups

- `rust/crates/octipus-api/src/routes/voice/speech.rs`: the Rust speech-lane bindings write `topic_roles` and invalidate the kv keys but do not publish `capabilities:changed`. This is the same gap the topics port fixes. Check it under the voice dark items.

## Second run (2026-12-10): roles and tools (commit `95da80a2`)

### `rust/crates/octipus-api/src/routes/roles.rs`

This file ports `src/api/routes/roles.ts` together with the parts of the role registry it reads: `role-registry.ts`, `role-rules.ts`, `roleDefinitionOfRow` and `retired-tools.ts`. The routes are mounted only when `OCTIPUS_RUST_DARK_GROUPS` names `roles`.

- **The registry is derived, not held.** Node keeps `ROLE_CONFIGS` in memory. The Rust side rebuilds it on every request from the `roles` table:
  - the 16 role folders, recorded in `contract/seeds.json`, with their row laid over them, as `loadRolesFromDb` does;
  - every operator row (`is_system = false`) that passes the registry checks.
  - A row that fails the checks is "not loaded" and is listed with its problems. A system row without a folder (for example `orchestrator`) is neither registered nor listed.
- **The zod schema `roleDefinitionSchema` is ported with zod 4.6.7's messages.** These cover type mismatches, trimmed string bounds in UTF-16 units, the array rule (`max` reports alone; otherwise the items, then `min`), integer checks, and unrecognised keys in schema order. The messages were checked against zod in Node.
- **Checks follow Node's order.**
  - `POST` checks in this order: registered (409), stored row (409), reserved id or lane name (400 with problems), prompt and tools (400), `unknownToolIds` against the recorded manifests (400), then the registry check (400, or 409 for a clash with a built-in id such as `companion`).
  - `PATCH` gives 404 `Role row not found` for a built-in without a row and 404 `Unknown role` for an unknown id or a retired system row. It refuses the runtime-only fields on a built-in. The core set is re-intersected with the tools in force. An operator row is re-checked before the write, and an unloaded row can be repaired by an edit.
  - `DELETE` refuses system rows.
- **List order matches `localeCompare`** (ICU root: `_` < `-` < digits < letters).

### `rust/crates/octipus-api/src/routes/tool_registry.rs` and `tool_registry.json`

- `tool_registry.json` is recorded from Node by `tests/tool-registry-peer.ts`. It holds:
  - the 40 registered manifests in registration order, with their handlers;
  - which manifests override `checkAvailability`;
  - the module that owns each tool (`MODULES`);
  - Playwright's Chromium path under its browsers directory.
- **Availability checks ported:**
  - browser: Chromium exists under `$PLAYWRIGHT_BROWSERS_PATH`, or under `~/.cache/ms-playwright`;
  - docker: `docker info` succeeds within 5 s;
  - github: `gh auth status` succeeds within 5 s;
  - google-workspace and microsoft365: the `system` vault has the OAuth client id. It is read through `vault::get_by_name`, so the access is counted as in Node;
  - email-processor: either of the two OAuth client ids is set;
  - visual: `resolveMedia('see')` finds a model, and Chromium exists;
  - voice: a provider is configured in `voice.telephonyProvider`.
- **`isToolOn`** reads `modules.enabled`, with dependencies.
- **Dark routes:**
  - `GET /api/tools`: the admin inventory with status and reason, including the environment rule; non-admins get only the tools `general` may run;
  - `GET /api/tools/all`;
  - `GET /api/tools/role-map`;
  - `GET`, `PUT` and `DELETE` on `/api/tools/permissions`: `skill_permissions`, the scope rules, the 409 when a denial is in force, and update-else-insert;
  - `POST /api/tools/reload`;
  - `GET /api/tools/{id}`.
- **The execute route is unchanged** (`routes/tools.rs`). filesystem and shell run natively. Every other tool id goes to Node until its tool group's executor is ported (g12, 15/36 done).
- `topics.rs` gains `see_none`, which `visual` uses.

### Tests

`tests/agents_dark.rs` gains two tests and updates one:

- `dark_roles_read_and_write_like_node` (new): every branch above against a throwaway Postgres;
- `dark_tools_read_and_write_like_node` (new): inventory, module gate, status, role map, permission rules, reload gate;
- `dark_switch_mounts_only_ported_groups` (updated): roles, tools and topics are native when dark and proxied (502) when not.

Unit tests are in `routes/roles.rs` (zod messages, id rules, retired tools, sort order) and in `routes/tool_registry.rs` (snapshot and modules).

### Parity evidence: run-vs-run

- Setup:
  - `TMPDIR=/home/patrice/octi-qa-e10bac8d-aaaaaaaaaaaaaa` (45 characters, not hidden; removed afterwards);
  - `CONFORMANCE_ONLY=health,auth,model-setup,models,tools,browser-ext,messaging,knowledge,mcp-tools,shell-native,agents-recording,artifacts-recording`. These are every scenario that calls `/api/roles`, `/api/tools*` (other than execute) or `/api/topics`, plus their setup.
- Runs:
  - Node: `CONFORMANCE_TARGET=node npm run record -- runs/e10b-node` (exit 0);
  - Rust: `CONFORMANCE_TARGET=rust CONFORMANCE_START_CMD="OCTIPUS_RUST_DARK_GROUPS=roles,tools,topics …/scripts/start-rust-front.sh" npm run record -- runs/e10b-rust` (exit 0).
  - Both runs report the same scenarios with failing assertions: health, tools, messaging, mcp-tools, shell-native, agents-recording, artifacts-recording. These are subset effects, identical on both sides.
- `compareDirs(runs/e10b-node, runs/e10b-rust)`:
  - 13 of 14 files are equal, including `08-tools`, `53-agents-recording`, `20`, `21`, `22`, `26` and `42`.
  - The one difference is in `54-artifacts-recording`, `$.tests[52].error`: the docker container name (`-node-…` vs `-rust-…`) inside a setup error, the same class of difference as in the first run.

This is not yet the whole-run comparison that criterion 2 requires. That comparison is owed once sessions, agents and chat are dark.

### Deviations (roles, tools)

- Rust role writes do not reach Node's `ROLE_CONFIGS` (no notify channel exists), so Node's spawner keeps the roles it booted with until the cutover (c9764a53). The same holds for a `PATCH` that clears a built-in's core set: Node's registry has none until restart, while the Rust side reads the folder's set again (marked `ponytail:`).
- The order of `ROLE_CONFIGS` for operator roles is approximated by `created_at`. Node orders roles loaded at boot by id, then roles created at runtime by creation time.
- Roles contributed by plugins, and tools registered by plugins or extensions, are not listed. The plugin runtime is still Node's (P3–P8).
- The MCP bridge's tools are not in `/api/tools/all`, because the connected servers are Node's.
- `POST /api/tools/reload` counts the extensions Node would discover. The TypeScript extensions are not loaded.
- Availability is probed on every request; Node caches it for 60 s. The visual tool's Playwright check tests that Chromium exists instead of launching it. Telephony health is not asked.
- `PUT /api/tools/permissions` accepts RFC 3339 and bare dates for `expiresAt`. V8's `Date` also accepts looser forms.

### Cargo.lock

- `lettre` 0.11.24 → 0.11.26 (RUSTSEC-2026-0665 to 0669) and `serde`, `serde_core` and `serde_derive` 1.0.229 → 1.0.230 (1.0.229 was yanked).
- The advisories were published after the last gate. Without this change `cargo deny check` exits 1 on any tree, so it blocks this item's criterion 3.
- Only `Cargo.lock` changed.

### Verification for this run (D11: changed crate only), HEAD `95da80a2`

| Command (from `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished |
| `cargo deny check` (after the lock bump; before it, 1 on the lettre advisories and the yanked serde) | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api --no-fail-fast` (gate-run `20261210T085650Z-4114496-8708`) | 0 | 564 passed, 2 skipped; cleanup ok |
| `cargo build --release --bin octipus` | 0 | |

`docker ps -a --filter label=octipus-rust-test=1` is empty, and no conformance containers are left. No baseline, `native-routes.json`, `src/` or contract file changed. No push and no GitHub action.

## Remaining scope: sessions, agents, chat

These three groups cannot reach zero diff by porting handlers alone:

- **chat.** `POST /api/chat` is called 286 times across recordings 18–54. Its turns run tool calls through the fake provider, and in Rust every tool group without a native executor answers `Tool "<name>" is not available on this backend yet.` (c9da4a2d deviation; 15 of 36 groups are ported). A dark chat therefore differs from Node in every recording that runs a tool. Approvals need the live `PermissionManager` of the agent that asked.
- **agents.** These routes need:
  - the live agents in `AgentManager`: list, get, message, stop, delete and events. While chat is Node's, those agents are Node's;
  - mission control (`overview`, `pulse`), `roster`, `triggers`, run detail and `activity` (src/core/mission-control.ts, roster.ts, triggers-overview.ts, run-detail.ts, activity-tools);
  - spawn, which starts a Rust agent run with the same tool gap as chat.
- **sessions (31 operations).** Most are backed by the database, but several read Node's in-process state:
  - the running-agent check of execution-environment;
  - monitors;
  - inline UI;
  - distill nudges;
  - the learning queue;
  - context, which reads the context fill of the live turn.

Suggested order once decided: sessions (database-backed operations first), then agents reads, then chat with agents spawn/message, after the tool groups g12 needs.

## Decision requested

Answered by the user on 2026-12-10 ("5b 2"): close this item as partial. See "Partial close" below.

## Known-issue candidates (second run)

None.

## Parked follow-ups (second run)

- `rust/crates/octipus-api/src/routes/tool_registry.rs`: an availability cache (60 s) like Node's, if probing `docker info` and `gh auth status` per request is too slow.
- `conformance/README.md`: the run-vs-run `compareDirs` call needs `< /dev/null` with `tsx` (`tsx -e` waits on stdin).

## Partial close (2026-12-10)

The user decided on 2026-12-10 ("5b 2") to close this item as partial. Its scope is now only topics, roles and tools; nothing is left to implement here.

### Closed scope

| Group | Commit | Dark switch | Parity evidence |
|---|---|---|---|
| topics | `15e04c32` (handoff `95bde966`) | `OCTIPUS_RUST_DARK_GROUPS=topics` | "Parity evidence (topics only)" above: all HTTP exchanges equal; 53-agents-recording equal |
| roles | `95da80a2` (handoff `5d6c3eff`) | `…=roles` | "Parity evidence: run-vs-run" above: 13 of 14 recordings equal |
| tools (all `/api/tools*` routes except execute) | `95da80a2` | `…=tools` | same run as roles, with `roles,tools,topics` dark |

In both runs the only remaining difference is the docker container name (`-node-…` vs `-rust-…`) inside a setup-error text that both sides hit. That is a harness artefact of the scenario subset, not a route difference. `native-routes.json` is unchanged, so none of the three groups is native; that flip belongs to cutover c9764a53.

### Owners of the rest

- **3j-3b-5c** — sessions (31 operations), dark. Database-backed operations first; the operations that read Node's in-process state (execution-environment running-agent check, monitors, inline UI, distill nudges, learning queue, live context) are listed under "Remaining scope: sessions, agents, chat" above.
- **3j-3b-5d** — agents (14 operations) and chat (4 operations), dark, after the remaining tool-group executor items (g12). Chat turns and agent spawn/message run tools, and Rust answers "not available on this backend yet" for every unported tool group, so zero diff is impossible before those land.
- The whole-run Node/Rust comparison that the original criterion 2 asked for moves with them: it is owed once all six groups are dark, at the end of 3j-3b-5d.

### Verification at close (D11: changed crate only), HEAD `5d6c3eff`

| Command (from `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished |
| `cargo nextest run -p octipus-api --no-fail-fast` (gate-run `20261210T103432Z-139629-31054`) | 0 | 564 tests run: 564 passed, 2 skipped; cleanup ok |

No code changed in this close; only this handoff. `docker ps -a --filter label=octipus-rust-test=1` is empty. No push and no GitHub action.

## Review fixes (2026-12-10)

The code review of the closed scope found two defects; both are fixed with a regression test that fails without the fix.

- **Role PATCH lost update** (`rust/crates/octipus-api/src/routes/roles.rs`, `update`). The handler read the row, merged the body into it and wrote every column back, so two concurrent PATCHes on different fields could overwrite each other with a stale read. It now locks the row (`SELECT … FOR UPDATE`) in a transaction, reads it, and writes it in the same transaction. Test: `agents_dark::dark_role_patch_keeps_a_concurrent_write` holds the row lock in a second transaction, waits until the PATCH blocks on it (`pg_stat_activity`), commits `read_only = true`, and checks that both the PATCH's description and the other write survive. Without the fix it fails with `left: (Some("patched"), false)`.
- **Omitted permission reason cleared** (`rust/crates/octipus-api/src/routes/tool_registry.rs`, `set_permission`). Node's `setPermission` passes `reason: body.reason` to drizzle's `.set()`, which skips `undefined`, so an update without a reason keeps the stored one. Rust wrote NULL. The UPDATE now uses `reason = COALESCE($6, reason)`; the body schema only allows a string or an absent reason, so this matches Node exactly. Test: `agents_dark::dark_tools_read_and_write_like_node` updates a permission without a reason and expects the stored reason. Without the fix it fails with `left: (String("ALLOW"), Null)`.

Node's role PATCH has the same read-merge-write pattern; the Rust handler is stricter there, which changes no response.

| Command (from `rust/`) | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | Finished |
| `cargo nextest run -p octipus-api --no-fail-fast` (gate-run `20261210T110246Z-863645-31527`) | 0 | 565 tests run: 565 passed, 2 skipped; cleanup ok |

`docker ps -a --filter label=octipus-rust-test=1` is empty. No push and no GitHub action.
