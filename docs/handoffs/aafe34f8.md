# Skills follow-up: POST/PATCH /api/skills native (aafe34f8)

## Completed scope

- `rust/crates/octipus-api/src/pipeline/auth.rs`: the Rust `User` now carries
  `credential` (`Credential::Session { user_agent }` from the session record's
  `userAgent`, or `Credential::ApiToken`) and `actor_user_id`. `Principal`
  gains `kind()` (`PrincipalKind::User` / `Anonymous`, the only kinds the HTTP
  derive produces, since `principalFromUser` makes API-token requests `user`
  too) and `is_in_person_write()`, the port of `isInPersonWrite`
  (src/skills/update.ts): a user principal, on a login session, whose user
  agent is not exactly `Mobile: Octipus MCP server`, and not impersonated.
  `actor_user_id` is always `None` on native requests. The derive still hands
  an impersonating admin to Node (`Derived::Impersonating`), so no native
  handler sees an impersonated principal.
- `rust/crates/octipus-api/src/routes/skills.rs`: `POST /api/skills`
  (`create_skill`) and `PATCH /api/skills/{id}` (`update_skill`, the port of
  `updateSkill`) are native. Both bodies are checked against the route schemas
  (422 `Invalid request data`). Create returns the whole row from `.returning()`,
  including `descriptionEmbedding` (null). The update keeps Node's checks and
  their order: mounted id 400, missing 404, a system or foreign skill 403 for
  non-admins, blank name/description/category 400 (ECMAScript trim), no field
  400. A name or description that differs from the stored one clears
  `description_embedding` and `description_hash`. `owner_edited_at` is stamped
  only for an in-person write by the skill's owner.
- `reads_body` now buffers every skills PATCH and `POST /api/skills`. A body
  that is not plain JSON still goes to Node through `to_node`.
- `native-routes.json` regenerated: the two routes were added to the `skills`
  group.

## Proxy delta

| Route | Before | After |
|---|---|---|
| `POST /api/skills` | Node | native |
| `PATCH /api/skills/{id}` | Node | native |

Node keeps `POST /skills/reload-mounted`, the markdown exports, the exchange
routes and the proposal routes, as before.

## Tests

- Unit tests in `auth.rs`: `anonymous_principal_is_neither_authenticated_nor_admin`
  (kind, in-person write) and
  `in_person_write_needs_an_own_login_session_that_is_not_the_mcp_server`. The second
  covers a web session, a session without a user agent, an API token, the MCP
  server login, a near-miss user agent (exact match only) and an impersonated
  principal.
- `pipeline_pg` `skill_create_and_edit_stamp_owner_edits_only_in_person`. On create,
  `ownerEditedAt` is set for a web session and null for the MCP-server login
  and an API token. The test also checks the full row with defaults,
  `descriptionEmbedding` present, a generated id, anonymous 401 from the
  pipeline guard and the 422 schema cases. On edit, the MCP and token edits
  leave the stamp null, and an admin editing Alice's skill does not stamp it.
  Alice's web edit does. A rename to the same name keeps a 768-dim embedding;
  a description change clears the embedding and hash. The error matrix covers
  403, 404, mounted 400, no field 400, blank name 400 (BOM trim) with the first
  field reported first, and 401.
- The older `skills_exports_topic_writes_and_registry_routes_native`
  assertion that both routes are proxied was removed. They are native now.

## Conformance result

Ran in this lane's `conformance/`. The first two Rust compares were invalid
because of the environment. This worktree had no `mcp-server/dist`, which
added a Node capability row (`mcp-server not built`), and no
`conformance/node_modules`, so `26-mcp-tools` crashed on
`@modelcontextprotocol/sdk` and the database state of the later scenarios
cascaded. Both were fixed with `npm ci` (+ `npm run build` in `mcp-server/`).
These are ignored build outputs. No tracked file changed.

| Command | Exit | Result |
|---|---:|---|
| `CONFORMANCE_TARGET=rust npm run compare` #1 | 0 | `No differences from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` #2 | 0 | `No differences from the baseline` |
| `npm run coverage` | 0 | `http: 220/797 covered (27.6 %)`, native group gate passes |

Baseline `36-skills-native` records both routes with session tokens only:
create and edit with `ownerEditedAt` stamped, and the schema and error cases.
The API-token and MCP-login cases are covered by `pipeline_pg`, not by the
recording. No baseline was re-recorded.

## Rust gates (item scope, per D11)

Run from `rust/`:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | — |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | — |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo nextest run -p octipus-api --no-fail-fast` | 0 | `340 tests run: 340 passed (2 slow), 2 skipped` |

The full workspace suite is left for the Testing stage (D11).

## Open deviations

- Node's `updateSkill` re-reads the user row (`userRepository.findById`)
  before the checks. Rust relies on the derive's read for the same request
  (marked `ponytail:`). This only differs if the user is deleted between the
  derive and the handler.
- `descriptionEmbedding` numbers go through `js::normalize` from pgvector's
  text form. This is not verified against Node for exponent-form floats; the
  test only covers `0.5`.

## Known-issue candidates

- A fresh lane worktree has no `conformance/node_modules` or
  `mcp-server/dist`. `CONFORMANCE_TARGET=rust npm run compare` then reports
  every recording as different, with no hint about the cause. The harness
  could check both before it runs.
