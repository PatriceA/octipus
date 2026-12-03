# 6fccd4f5 — 3g-1c-3 Wave 3a: visual tool group (analyze_page, compare_pages)

## Completed scope

- `octipus_tools::visual::Visual` (`rust/crates/octipus-tools/src/visual.rs`)
  ports `src/tools/visual/index.ts`, the `analyze`/`compare` parts of
  `src/visual/analyzer.ts` and the parts of `src/visual/screenshot.ts` the
  tool uses. Both handlers keep Node's names, descriptions, schemas and the
  `analyze` permission (Allow).
- Capture uses the `browser` group's shared Chromium (`Browser::scratch_page`,
  as `websearch` does): one page in a context of its own with Node's
  1920×1080 viewport at scale 1 (`Emulation.setDeviceMetricsOverride`),
  `fullPage` as the browser group's full-page clip. Under an egress policy the
  context goes through its own egress proxy; a proxy refusal is an error
  (`judge_navigation`, the same texts as `assertNotRefusedByProxy` and
  `explainProxyFailure`). Without a policy there is no served-from check, as
  in `ScreenshotCapture.navigate`.
- Every URL is judged before anything is opened: the egress judge by name
  (`precheckEgressUrl`/`enforceEgressForUrl`, the message names tool
  `visual`), then `validateExternalUrl` (`URL blocked: <reason>`, thrown).
- Without a Chromium (Node: Playwright's `Executable doesn't exist`) the
  connected extension captures through `BrowserBridge` (`navigate`, a
  1200 ms settle, `screenshot`; width and height 0, the extension's URL).
  Under a policy with `requireEnforcement` this fallback is refused with
  Node's text. Not connected: Node's "Visual capture unavailable" text.
- The model is `resolve_see` (`resolveMedia('see')` without an agent row).
  The call is `getLiteLLMClient().complete({ model, messages, temperature:
  0.3 })` with the image inlined as text (`[Image: data:image/png;base64,…]`),
  as Node's analyzer sends it; it is host-supplied (`VisualHost::complete`)
  because the LiteLLM client's router path is not native. Answer parsing
  follows the analyzer: `content || '{}'`, the fenced `json` block or the
  first-`{`-to-last-`}` span, `JSON.parse`; the analyze fallback also covers
  a `null` answer (Node's `result.issues?.length` throws there); the result
  is spread into the answer as JS object spread does.
- New shared pieces: `EgressJudge::require_enforcement` (default `false`;
  `PolicyJudge` answers `policy.require_enforcement`),
  `Browser::chromium_missing`, `browser::capture` made `pub(crate)`.

## Parity

`tests/visual_parity.rs` runs 68 ops through Node's `VisualTool`
(`tests/visual-peer.test.ts` under vitest: real `VisualAnalyzer`,
`ScreenshotCapture` on Playwright, egress proxy, browser bridge and
`resolveMedia`) and through `Visual`, each against a fresh
`tests/browser-fixture.py` and the same Chromium. The fake vision provider is
the completion both sides ask (records model, messages, temperature; answers
scripted replies or throws). Compared: results, errors, completion requests,
the extension's commands, and the fixture request log. Covered:

- analyze with fenced JSON, prefixed JSON, `fullPage` + `context`, non-JSON,
  `null`, an array, empty content, an empty fenced block, keys overriding
  `url`/`width`, a provider error;
- compare with JSON, `null` and garbage;
- missing required arguments; no `see` model (none, CLI default), a
  protection refusal, the default model with vision;
- SSRF refusals before navigation: localhost, `file:`, an invalid URL, a
  private literal, a private name, a hex literal, compare with a private
  `urlB` (the fixture log stays empty: nothing was opened); DNS rebinding is
  captured on both sides (no served-from check in `ScreenshotCapture`);
- egress policy: named-host refusals (analyze, compare), a redirect refused
  by the proxy, a denied sub-resource (page captured, `denied.test` never
  reached), an allowed redirect, default-deny;
- no Chromium: not connected, extension analyze and compare, a private URL
  still refused first, `requireEnforcement` refusal of the extension, the
  extension under a policy without it, disconnect.

Normalized on both sides, and only these: the fixture port, image data URLs
to type and pixel size (two launches render different bytes), errors to
their first line (Playwright appends a call log), Chromium's favicon requests.
Zero diff. `tests/fixtures/visual.json` (Node's side,
`RECORD_VISUAL_FIXTURE=1`) replays without Node. Both tests assert that no
`octipus-chromium-` child is left.

## Deviations (open)

- `browserType` is ignored: Rust always captures with Chromium. Node launches
  Firefox or WebKit when asked and installed (and falls back to the
  extension when that browser is not installed). Not compared.
- `networkidle` is approximated: a flat 500 ms after `load`, not Playwright's
  in-flight request counter.
- `checkAvailability` (the `see` resolution plus a backend probe) is not
  ported; the registry item decides availability.
- `getLiteLLMClient().complete` is host-supplied (router, per-model
  overrides, reasoning headroom are not native here).
- Extension images decode leniently like `Buffer.from(…, 'base64')` for
  valid input; a string result spreads by `char`, not UTF-16 unit.
- Not registered with a native executor or route; proxy table and
  native-route registry unchanged.

## Verification

Logs (git-ignored): `conformance/runs/i6fcc/`. Rust in `rust/`, npm in
`conformance/`.

| Command | Exit | Evidence |
|---|---:|---|
| `RECORD_VISUAL_FIXTURE=1 cargo nextest run -p octipus-tools --test visual_parity rust_matches_node` (first) | 100 | 9 diffs, all harness: default row without `id`, Playwright call log, missing `assertPublicAddress` mock in the peer; fixed |
| same (second) | 0 | 1 passed, zero diff; fixture written |
| `cargo nextest run -p octipus-tools --lib visual` | 0 | 3 passed |
| `cargo fmt --all --check` | 0 | after one `cargo fmt` |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 | first run 101 (`format_push_string` in the test), allowed in the test |
| `cargo deny check` | 0 | advisories ok, bans ok, licenses ok, sources ok |
| `npm test` / `npm run lint` / `npm run typecheck` / `npm run coverage` | 0 / 0 / 0 / 0 | typecheck first exited 1 (no `conformance/node_modules`); `npm ci --ignore-scripts` exit 0, then 0. 14 + 309 passed; HTTP 220/797, WS 26/26 + 24/24, MCP 88/88; native groups unchanged |
| `cargo nextest run -p octipus-tools --no-fail-fast` | 100 | 487 run: 485 passed, 2 failed, 25 skipped; both failures `CLI tool bridge is not built. Run npm run build --prefix mcp-server.` (lane had no `mcp-server/dist`; same gap as handoffs df0630b3, 0997c405). All `visual_parity` and `browser_parity` tests passed |
| `npm ci && npm run build` (`mcp-server/`) | 0 | untracked build output only |
| `cargo nextest run -p octipus-tools --test cli_agent_parity --test cli_agent_worker_parity --no-fail-fast` | 0 | 9 passed, 2 skipped |

Per D11 the full
workspace suite belongs to the Testing stage. No containers created; no push
or GitHub action.

## Known-issue candidates

None.
