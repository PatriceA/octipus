# Handoff e10bac8d — 3j-3b-5b Dark route groups chat, sessions, agents, roles, tools, topics

Status: **in progress, stopped after the first group.** `topics` is ported dark and verified. chat, sessions, agents, roles and tools have no Rust handlers yet. The acceptance criteria are not met. This stage reports `stopped`, so the next run continues with the remaining groups.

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
