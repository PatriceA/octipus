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

## Testing stage — 2026-12-03

Added four deterministic tests; production handlers and the native-route
registry are unchanged in this stage.

- `routes/skills.rs`: `skill_schema_rejects_each_invalid_text_and_array_field`
  checks every text/array field, nulls, wrong scalar/container types and mixed
  arrays for create and update.
- `routes/skills.rs`: `skill_schema_keeps_create_and_update_boundaries_distinct`
  checks required create fields, optional update fields, empty strings/arrays,
  duplicate strings, Unicode and ignored server-owned members.
- `tests/pipeline_pg.rs`:
  `skill_patch_preserves_locks_and_rejected_writes_are_atomic` uses its own
  Postgres container to check rejected-write row equality, foreign-owner denial,
  empty content/arrays, preservation of omitted fields and existing owner locks,
  ignored forged identity/system/embedding fields, name-change embedding reset,
  a web owner's refreshed lock, and later API-token writes preserving that lock.
  It includes 16 authenticated DB-backed PATCH requests with no timing threshold.
- `tests/pipeline_pg.rs`:
  `skill_patch_embedding_exponents_match_node_driver_json` compares the native
  PATCH response's 768 embedding values with JSON produced by the real Node
  Drizzle `vector` converter in `src/db/schema/embeddings.ts`. Fixtures include
  exponent notation, float32 extrema, subnormals, signed zero and ordinary
  values. This closes the earlier exponent-form numeric-parity gap; it compares
  parsed JSON values, not lexical number spellings.

Existing Principal tests and
`skill_create_and_edit_stamp_owner_edits_only_in_person` remain the checks for
web sessions, absent/exact/near-match MCP user agents, API tokens, impersonation
and another owner's admin edits. The Node extra user re-read race remains the
previously documented deviation.

## Gate record

HEAD at gate launch: `0747defa243faee9cf54c74e0224de91fe40544b`, on
`octipus/lane-aafe34f8-d4880f61`. The QA tests were working-tree additions at
launch. The tested Rust subtree, including all four tests, is
`5763e837114cacdf2f759e7b7652229148c9ae9e` (index root tree before this
documentation append: `0ab3451585224e546e28fda0900bec6d04dc6c84`).
The QA commit also contains this evidence document; do not mistake
the pre-commit HEAD for a claim that the tests were absent from the gate.

Commands from `rust/`:

| Command | Exit | Evidence |
|---|---:|---|
| `cargo fmt --all --check` | 0 | final test source formatted |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | corrected final test source checked |
| `cargo deny check` | 0 | `advisories ok, bans ok, licenses ok, sources ok` |
| `cargo nextest run --workspace --no-fail-fast --test-threads 8` | 0 | `1466 tests run: 1466 passed (6 slow), 41 skipped`; 1098.867 s, run `20261203T104047Z-2635485-16238` |
| `cargo nextest run -p octipus-api --no-fail-fast` | 0 | intermediate run: `343 tests run: 343 passed (5 slow), 2 skipped`; before the fourth, embedding-exponent test was added |
| `cargo test -p octipus-api --test pipeline_pg skill_patch_ -- --nocapture` | 0 | `2 passed; 0 failed; 0 ignored; 0 measured; 46 filtered out` |

Focused run `20261203T102800Z-2289454-12667` printed:
`skills PATCH benchmark: 16 authenticated DB-backed requests in 1.562385243s`.
This observational measurement ran alongside other gates; it is not a latency
budget or a performance sign-off.

Commands from `conformance/`:

| Command | Exit | Evidence |
|---|---:|---|
| `npm test` | 0 | `ℹ tests 317`, `ℹ pass 317`, `ℹ fail 0` |
| `npm run lint` | 0 | `Checked 71 files`, no fixes |
| `npm run typecheck` | 0 | no type errors |
| `npm run coverage` | 0 | native-group gate passes; skills 26/26 |
| `CONFORMANCE_TARGET=rust npm run compare` | 0 | run `20261203T103049Z-2372666-17356`: 43 recordings, `No differences from the baseline` |
| `CONFORMANCE_TARGET=rust npm run compare` | 0 | run `20261203T103513Z-2529195-5474`: 43 recordings, `No differences from the baseline` |

Contract coverage: HTTP 220/797 (27.6%), WS client-to-server 26/26,
WS server-to-client 24/24, MCP 88/88. No Rust line/branch coverage was measured.
Existing conformance dependencies and `mcp-server/dist` were present and
verified before comparison; no dependency installation or baseline rewrite
was needed.

### Retained failed attempts and launch requirements

| Actual command | Run | Exit | Result |
|---|---|---:|---|
| `cargo nextest run --workspace --no-fail-fast` | `20261203T101251Z-1894291-17216` | 100 | 1,456 passed, 6 failed, 41 skipped; detached starter's temporary directory was deleted |
| `cargo nextest run --workspace --no-fail-fast` | `20261203T102508Z-2182190-17919` | 100 | 1,454 passed, 12 failed, 41 skipped; invalid long project-local TMPDIR workaround |
| `cargo nextest run --workspace --no-fail-fast` | `20261203T103125Z-2393981-13430` | 100 | 1,465 passed, 1 failed, 41 skipped; Node startup port collision |
| `CONFORMANCE_TARGET=rust npm run compare` | `20261203T102335Z-2128708-2935` | 1 | 25 recordings differ with the project-local TMPDIR override |

The initial detached `gate-run.sh start` inherited the managed shell command's
private TMPDIR, which disappeared when that starter exited. Six process tests
reported `No such file or directory` from tempfile creation. An overly long
project-local TMPDIR then caused Chromium's `Socket path too long`, Git's
non-repository fixtures to discover this checkout, and other path-sensitive
fixture differences. It also changed the conformance Workspace folders section
from 1,035 chars / 259 tokens to 1,111 chars / 278 tokens. These were invalid
verification environments; their failures are retained, not counted as passes.

The corrected launch uses `shell__run_background` with
`rust/scripts/gate-run.sh run -- <command>`, preserving the managed short
private temporary directory until the whole command exits. Do not override
TMPDIR/TEMP/TMP with a path inside the checkout. Both successful comparisons
used this launch and restored the 1,035-char / 259-token workspace section.
A wait helper initially used 1,000 seconds and the codemode wrapper reported
`Execution timed out after 300000 ms`; the detached gate continued, and its
real exit/status was subsequently retrieved. Later polling used `status`.

The corrected default-concurrency full run still found
`node_with_workers_on_consumes_the_same_topic` failing with:
`listen EADDRINUSE: address already in use 127.0.0.1:46775`.
Node's log records that at 2026-12-03T10:32:46.791Z. This is a separate
startup-port race; the subsequent eight-worker pass does not close it.
`tests/common/mod.rs:128` obtains a port from a temporary `TcpListener` that
is dropped before spawning Node. The eight-worker limit was for this run only;
nextest configuration and its serial-parity group are unchanged.

An intermediate Clippy invocation exited 101 (E0599 and E0277) because the
new exponent test initially treated `World::scalar`'s `Option<String>` as a
string. The test now unwraps the required seeded value; Clippy subsequently exited 0.
The two format-check invocations and the two deny invocations all exited 0.

### Proxy, deviations and cleanup

Testing makes no proxy delta: `POST /api/skills` and
`PATCH /api/skills/{id}` remain native. Reload-mounted, markdown, exchange and
proposal operations retain the implementation stage's delegation behavior.
No Node reference source or conformance baseline changed.

Every completed gate-run ID above reported `cleanup=ok`. The stage-owned long
persistent scratch directory was removed after its runs finished. Gate logs
and exit/cleanup records remain under `rust/target/gate-runs/<id>/`.
Final workspace run reported `state=success exit=0 cleanup=ok`. All stage-owned
containers were handled by the runs' cleanup; no arena cleanup was requested.

### Added pipeline follow-ups

- `35dd4387-e959-445a-a5d9-eaa6898d5c4e`: detached gate temporary-directory
  lifetime; any owned scratch must be short and outside Git repositories.
- `e491b9ae-6aab-4541-8c7b-b1d3d2d8efd8`: document/pin the conformance
  temporary-root contract without hiding semantic prompt changes.
- `1f52a043-afea-4138-ba78-76ff06ae1acb`: prevent or narrowly handle the
  Node interop startup port reservation race.

These follow-ups are outside item #36; no production fix for them was made.
No push or GitHub action was performed.
