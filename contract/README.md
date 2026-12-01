# Octipus backend contract (Node/TS baseline)

This directory freezes the observable contract of the Node/TS backend so the Rust port can be generated from it or checked against it (docs/plans/rust-port-plan.md, Phase 0). Every file except `scripts/` and this README is generated. Do not edit generated files by hand; change the backend and regenerate.

## Regenerate

```bash
npm run contract:capture
# same as: npx tsx --import ./scripts/md-loader.mjs contract/scripts/capture.ts
# one or more steps only: npx tsx --import ./scripts/md-loader.mjs contract/scripts/capture.ts openapi ws
npm run contract:check   # tsc + biome lint over contract/scripts
```

Prerequisites: `npm install` at the root and in `mcp-server/`, and Docker (the `db` step starts and removes a `pgvector/pgvector:pg16` container). No running backend, model or network is needed beyond the Docker image.

The capture is deterministic. Keys are sorted, no timestamps are written, the fixtures run on a seeded RNG and names sort by code unit, not locale. Two consecutive full runs on 2026-11-24 produced byte-identical output: all 16 generated files and this README had the same sha256.

## Artifacts

| File | Source | Generator |
|---|---|---|
| `openapi.json` | Live route table of `createServer()` (`src/api/server.ts`) with each route's TypeBox `body` / `params` / `query` schema | `scripts/http.ts` |
| `ws-messages.schema.json` | `ClientMessageSchema` (Zod), the `GatewayMessage` / `GatewayEvent` / `GatewayEventType` TypeScript types (through the TypeScript 7 checker, `typescript/unstable/sync`), and the federation Zod schemas | `scripts/ws.ts` |
| `mcp-tools.json` | `tools/list` answered by `mcp-server/src/server.ts` `createServer()` over an in-memory MCP connection | `scripts/mcp.ts` |
| `db-schema.sql` | `pg_dump --schema-only --no-owner --no-privileges` after `scripts/migrate.ts` on a fresh Postgres 16 + pgvector | `scripts/db.ts` |
| `fixtures/*.json` | The backend's own crypto, token and manifest code with fixed inputs (`fixtures/settings-validation.json`: see `settings-registry.json`) | `scripts/fixtures.ts`, `scripts/settings.ts` |
| `seeds.json` | What the boot seeds write (`src/db/seed-*.ts`): exported inputs (`PRESET_TEMPLATES`, built-in roles, `RETIRED_TOOL_IDS`) plus the rows the real seeds wrote on a throwaway migrated Postgres for the non-exported ones (skills, default skill-topic assignments); the Rust seeds replay it | `scripts/seeds.ts` |
| `settings-registry.json` | `SETTINGS_REGISTRY` (`src/config/settings-registry.ts`) in registry order with `getFieldConstraints` and the part of the boot schema `SettingsService.set` checks, as data for the native `settings` group; `fixtures/settings-validation.json` holds 5 454 values run through the real `set` checks with their error text | `scripts/settings.ts` |
| `persona.json` | The persona preset registry (`src/core/personas/registry.ts`) in list order as the Zod schema returns each preset, the built-in role names (`ROLE_CONFIGS` before runtime roles register) and the companion appearance values, as data for the native `persona` group | `scripts/persona.ts` |
| `counts.json` | Counts reported by the steps of the last full run | `scripts/capture.ts` |

### Counts

The block below is written by `scripts/capture.ts` from `counts.json` after every full run; do not edit it by hand.

<!-- counts:start -->
- **HTTP:** 797 operations on 640 paths. 569 operations have a validator and 228 are marked `x-unvalidated: true`. By auth: 715 need a session, 73 are public and 9 are outside the `/api`/`/v1` guard (`x-auth: unguarded`). 198 operations carry the `x-admin-check` heuristic. 4 fields are file uploads.
- **WebSocket (`/gateway`):** 26 client→server message types, 24 server→client message types, 51 gateway event types and 29 shared definitions, with 0 types that could not be represented. **Federation (`/federation`):** 15 exported schemas or schema maps.
- **MCP:** 88 tools in 24 groups (one group per `mcp-server/src/tools/*.ts` file). 27 tools are gated by a module or capability. The compact toolset exposes 3 tools.
- **Database:** 214 migrations in the journal. In `public`: tables 145, views 1, indexes 482, functions 138 (the functions include pgvector's). Extensions: `plpgsql`, `uuid-ossp`, `vector`. Postgres 16.13 (Debian 16.13-1.pgdg12+1).
- **Fixtures:** 13 files.
<!-- counts:end -->

How these compare with older figures: the plan estimated ~390 routes, but the live route table matches `docs/architecture/generated/CATALOG.md`. The plan said 206 migrations and the docs state 87 MCP tools; both are older than this capture. The table count follows from the migrations: they create 146 tables, drop one (`presets`) and rename two (`pipeline_stages` → `pipeline_nodes`, `swarm_ledger` → `run_events`). The dump also contains `drizzle.__drizzle_migrations`, which is outside `public` and not counted.

Fixtures: `vault` (key_version 2 for scopes user, system, workspace and space, a trimmed plaintext, key_version 1 and 0), `password-hash`, `password-encryption`, `session-cookie`, `api-token`, `jwt-artifact-token`, `totp`, `passkey`, `passkey-registration` (option JSON, the stored credential record and 34 `verifyRegistrationResponse` outcomes: fmt none, packed self and x5c attestation, refusals), `saml` (25 login responses signed by a test IdP key with xml-crypto, each with samlify's verdict, plus the SP metadata XML and redirect `AuthnRequest` URL for six host/SSO-URL cases; the test keys are in `fixtures/saml-keys/` and protect nothing), and `plugin-manifests` (the shipped `reader` and `research` manifests plus variants).

## Conventions in `openapi.json`

- Paths use OpenAPI templating: `:id` becomes `{id}`. The router's trailing wildcard `*` appears as a parameter named `*` in the `{*}` segment.
- `x-auth`: `session`, `public` or `unguarded`. It is computed with the auth guard's own `isPublicPath` / `isPublicRoute` on a sample path, with every parameter set to 32 × `a`.
- `x-admin-check` and `x-capabilities` are **heuristics**. They come from matching `adminDenied(` / `isAdmin` / `capabilityRefused(…, '<cap>')` in the handler source and in the scoped before-hooks that cover the route.
- `x-module` is the module from `moduleOfPath`. While that module is off, the route answers 404 `{error, code: 'module_off', module}`.
- `responses` lists only what the shared layers produce:
  - 422 `{"error":"Invalid request data"}` for a validated route
  - 401 for a session route
  - 403 for a flagged admin check
  - 404 for an owning module that is off

  Success bodies are not declared anywhere in the routes (see below).
- `x-custom-body-parser`: the route parses its own body (telephony webhooks). `text/plain` request bodies come from routes declared with `type: 'text'`.

## Using the fixtures

Each fixture states its `inputs`, any `derived` keys, the `outputs` the Node code produced, and `checks`, which are the results of the Node code's own verify or decrypt path run on those outputs. A Rust implementation should:

1. Decrypt or verify every `outputs` value and get the `checks` result.
2. Where the format is deterministic given the randomness, re-encrypt or re-sign and match `outputs` byte for byte. Examples are HKDF and PBKDF2 keys, HS256 tokens, Argon2id with the recorded salt, Ed25519 signatures, and AES-GCM with the recorded IV.

The test secrets live in `scripts/lib.ts` (`CONTRACT_ENV`). They protect nothing.

## Not captured automatically

| Item | Why | Covered by instead |
|---|---|---|
| HTTP success response bodies | No route declares a response schema; handlers return ad-hoc objects | The differential conformance baseline (`conformance/`) records real responses |
| Precise admin / capability / ownership rules | Checked inside handlers. The flags here are text heuristics; some routes check `isAdmin` for a branch rather than a refusal | Conformance scenarios per role (`*.isolation.test.ts` as specs) |
| Global HTTP behaviour: CORS, security headers, rate limits, artifact-host routing, workspace resolution (`x-octipus-workspace` header, 404 `workspace_denied`), budget 429 | Implemented as hooks in `src/api/server.ts`, not per route | Conformance scenarios. The header values are listed in `server.ts` |
| Gateway event payloads | `GatewayEventBase.payload` is `unknown`. The 51 event types are listed, but each payload is built ad hoc at its publish site | Recorded WS streams in the conformance baseline |
| `/voice`, `/voice/media/:provider`, `/ws/browser-bridge` sockets | No typed message definitions exist (inline `JSON.stringify({ type: … })`) | Conformance scenarios. A port should add types first |
| MCP tool results | Tools return text content and declare no `outputSchema` | `mcp-server/test` run against both binaries |
| Session record as stored in `kv_store` | `SessionManager.create` needs the database-backed cache; the fixture records the token, hash, keys and cookies only | Conformance DB snapshot after a login scenario |
| Embedded (PGlite) schema | Only the external Postgres path is dumped | Embedded-mode scenario in the test plan |
| Seed data (roles, skills, presets) | `db-schema.sql` is schema only | Conformance seeds plus DB snapshot diff |
| Passkey with ES256 | ECDSA signatures are randomized by OpenSSL, so the fixture uses Ed25519 (COSE -8), which the same verify path accepts. A real ES256 credential's record format is identical apart from the COSE key | Add a recorded browser assertion if needed |
| OAuth/OIDC flows; SAML from a real IdP product | Need a live identity provider. SAML responses are captured (`fixtures/saml.json`), but signed by xml-crypto with a test key rather than by an IdP product such as Okta or Entra ID | Integration tests against a test IdP |
| Plugin package tarball, content hash and signature format | Needs a packed and signed package; only the manifests are captured | `plugin-sdk` tests and the marketplace fixtures |
| Config files and env names | Not requested as a fixture here; the Zod schema lives in `src/config/schema.ts` | Can be added as a `z.toJSONSchema` step |

## Notes for the port

- The HTTP server is the in-house `App` class of `src/api/http/app.ts`, exported under the name `Elysia` for the Elysia-style route API the routes were written against (`src/api/server.ts` imports `Elysia` from `@/api/http`). It runs on Hono; it is neither the Elysia package nor plain Hono routing, so route semantics come from `app.ts`.
- The handoff described the route validators as Zod. They are **TypeBox** (`src/api/http/t.ts`), which is already JSON Schema; only the WS client messages, the federation link and the plugin manifest use Zod.
- The backend issues **no session JWT**. Sessions are opaque 32-byte hex tokens, and only their SHA-256 is stored. The only JWT-shaped token is the artifact view token (`fixtures/jwt-artifact-token.json`). `JWT_SECRET` is used only as that token's HKDF input.
- `runtime: "wasm"` is refused by today's manifest parser (`fixtures/plugin-manifests.json`, case `wasm-runtime-rejected-today`). Plan decision D6 needs that contract change on the Node side first.
