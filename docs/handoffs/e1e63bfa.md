# 3j-3b-6c Dark hosted artifact pages — partial close

Item `e1e63bfa-a088c7ff`. Lane `lane-e1e63bfa-a088c7ff`, base `a76f76cd`.

## What landed

- **Hosted pages, dark** (`rust/crates/octipus-api/src/routes/artifact_pages.rs`). `OCTIPUS_RUST_DARK_GROUPS` group `a` mounts `/a/{slug}`, `/embed`, `/export/{exportId}`, `/data/{sourceName}`; group `__artifacts__` mounts the same four under `/__artifacts__/a`. All requests run behind the Node pipeline (module gate, auth, artifact-host rule). Ported from `src/api/routes/artifact-pages.ts`:
  - `authorizeForRequest`: viewable by slug for a signed-in user (personal workspaces, then non-guest space memberships), share-link token, then public by slug.
  - Outer page with its CSP and `cross-origin-opener-policy`; the session entry page (`entry-page.ts`) for an anonymous navigation without `?t=` or `X-Octipus-Artifact-Entry: 1`.
  - Embed: version template or built-in template, data bus of source snapshots, template render, viewer token (5 min, `slid` from a share link), bundle inlined under its SHA-256, SDK script and gateway meta, header CSP with `sandbox allow-scripts`.
  - Export: authorization and `Export not found`.
  - Data read with the viewer token (`artifactIdClaimedBy` + `authorizeArtifactViewerToken`), using the process-wide `VIEWER_REVOCATIONS`. Revocations made by the dark REST group now apply to Rust-served pages.
  - Per-IP token buckets (`a:`, `embed:`, `export:` 30/1 s; `data:` 60/2 s) and `recordArtifactView` (`last_viewed_at`, at most hourly per artifact, not awaited).
- `octipus-artifacts/src/page.rs`: page documents and stylesheets (`ARTIFACT_BASE_CSS`, `ARTIFACT_OUTER_CSS` with the theme tokens), entry page, `RateLimiter`, `resolve_bus_path`. A unit test compares the outer page and entry page to the Node recording in `conformance/baseline/54-artifacts-recording.json`.
- `octipus-artifacts/src/source.rs`: `parseRss` and `applyJsonPath`.
- **Native rss/http refresh** (`routes/artifacts.rs` `refresh_source`): `fetch_guarded` with the SSRF guard (5 redirects), http method/headers/body/`jsonpath`, credential-template refusal for headers, JSON or text by content type, then the snapshot insert, `last_status = 'ok'`, the `artifact.data_updated` gateway event, and pruning to 50 snapshots.
- **Gateway viewer sign-in** (`gateway/backend.rs` `authorize_artifact_viewer`): previously an internal error, it now verifies `artifact_token` against the same key and revocations.

## Hand-over to Node (parity by delegation, owner `528f474a`)

These requests go to Node through `hand_over` until their engines are ported:

- an embed of an artifact with `artifact_widgets` or `artifact_transforms` rows, and an export of an artifact with `artifact_exports` rows (the toolbox);
- `POST /api/artifacts` and `PUT /api/artifacts/{id}` whose `htmlTemplate` carries JS (the esbuild bundler);
- `POST /api/artifacts/{id}/refresh` when the artifact has a `tool`, `mcp` or `toolbox` source, or when an egress policy is active (tool registry, MCP bridge, collectors, policy judge);
- `POST /api/artifacts/{id}/agent-refresh/run` (the research worker).

These are Node-equal, because Node answers them, but they are not native. Plan item `528f474a` (3j-3b-6d) owns porting them and blocks the cutover `2e2e9836`.

## Deviations (ponytail markers)

- `artifact:viewed` / `artifact:data_refreshed` lifecycle-bus events are not emitted: Node's bus has no listeners.
- Rust-served page views do not feed Node's in-process `getLastViewMs`. Node's `artifact:refresh` task wake-gate (the task runs in Node) therefore treats artifacts viewed only through Rust as idle and skips their scheduled refresh. Owner `528f474a`.
- An http source's error `http <status>: <statusText>` uses the canonical reason phrase instead of the server's.
- `applyJsonPath` array indices are decimal only (`Number("1e0")` is not matched).
- The view-throttle map clears itself once it reaches 10,000 entries; Node evicts the oldest entry instead.
- An export or a widget added between the hand-over check and the handler is answered natively: `Export tool not registered` (500), or an embed rendered without its widgets.

## Gate record

Code commit `3d97e37c`. Run from `rust/` unless noted; TMPDIR `/home/patrice/octi-qa-e1e63bfa`. This is the implementation stage, so per D11 only the changed crates' tests ran.

| Command | Exit | Evidence |
| --- | ---: | --- |
| `cargo fmt --all --check` | 0 | no output |
| `cargo clippy -p octipus-api -p octipus-artifacts --all-targets --all-features -- -D warnings` | 0 | Finished dev profile |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `cargo nextest run -p octipus-api -p octipus-artifacts --no-fail-fast` (gate run `20261210T185338Z-3976235-2278`) | 0 | 641 tests run: 641 passed, 3 skipped |
| `cargo nextest run -p octipus-api --test artifacts_dark` | 0 | 6 passed, including `dark_pages_serve_embeds_and_viewer_reads` |
| `cargo build --release --bin octipus` (gate run `20261210T182608Z-3862032-17020`) | 0 | release profile |
| Rust compare, `OCTIPUS_RUST_DARK_GROUPS=artifacts,gateway,a,__artifacts__` (gate run `20261210T183056Z-3903771-29312`) | 1 | `✓ 54-artifacts-recording.json`; 26 ✓, 29 ✗ |
| Same compare, second run (gate run `20261210T185642Z-4096528-25060`) | 1 | `✓ 54-artifacts-recording.json`; 26 ✓, 29 ✗ |

The two compare runs exit 1 because of recordings 18–46, which are served by Node in this configuration. The first difference is in 18-chat: `promptComposition.sections[7].chars` is 1035 in the baseline and 1005 in the run. Recordings 19–46 follow with id-numbering cascades. The pages (`/a`, `/__artifacts__`) appear only in recording 54, and 47–54 all pass. The previous stage recorded the same scenario family as host drift in a worktree (e261bee9). I did not rerun Node against itself in this worktree, so this attribution is not proven here.

The compare log does not record which requests the front answered itself. That the page routes are native is shown by `artifacts_dark::dark_pages_serve_embeds_and_viewer_reads`: its Node upstream is unreachable, so any proxied page request returns 502, yet the pages return 200. The same test also shows the hand-overs answering 502.

`native-routes.json`, `src/`, `mcp-server/src/` and the baselines are unchanged. After the runs, `docker ps -a --filter label=octipus-rust-test=1` and the lane label filter were empty.

## Known-issue candidates

- Node `artifact:refresh` wake-gate depends on process-local view timestamps (`src/core/artifacts/scheduler.ts` `lastViewedAt`). It is wrong whenever another process serves the pages.

## Parked follow-ups

- `routes/artifact_pages.rs` `to_node`: the toolbox check looks at every artifact with the slug, in any workspace. This is conservative and can send a page to Node unnecessarily.
