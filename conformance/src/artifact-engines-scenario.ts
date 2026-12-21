/**
 * The artifact engines (item 3j-3b-6d-r, docs/handoffs/5d1366fd.md): bundling a page's JavaScript, the toolbox's
 * transforms and widgets in an embed, exports, and refreshes of toolbox, tool and mcp sources, also under the
 * operator's egress policy.
 *
 * Nothing reaches outside: every URL a source fetches is either loopback (refused by the SSRF guard) or refused by
 * name under a deny-default egress policy before it is resolved. The tool and mcp sources name tools and servers that
 * do not exist. Widgets, transforms, exports and toolbox sources have no API of their own (the `art_toolbox_*` agent
 * tools write them), so they are seeded with SQL, with snapshots for the sources they read.
 *
 * The bundle's bytes and its pinned SHA-256 differ between esbuild (Node) and oxc (Rust), an accepted deviation. So
 * the embed of a page with a script is read unrecorded, and what is recorded is what the bundle does (run in a `vm`
 * against a stub `document`) and that the CSP pins exactly the inlined script. A script that does not parse is
 * saved unrecorded as well: its warning carries the bundler's own message.
 *
 * Runs after settings-leftovers; last, so no earlier recording changes. Bundles go under the run's work dir
 * (`artifacts.bundlesDir`, reset at the end).
 */

import { createHash } from 'node:crypto';
import { runInNewContext } from 'node:vm';
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { unrecordedFetch } from './recorder.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const BOARD = 'conf-eng-board';
const PAGE = 'conf-eng-page';
const REFRESH = 'conf-eng-refresh';
const BUILD_FAILED = "The page's JavaScript did not build, so it will render without behaviour: bundler: build failed: ";

const ISSUES_OLD = [
  { id: 1, title: 'Crash on save', state: 'open', n: 5, labels: [{ name: 'bug' }] },
  { id: 2, title: 'Docs typo', state: 'closed', n: 1, labels: [{ name: 'docs' }] },
  { id: 3, title: 'Slow list', state: 'open', n: 3, labels: [] },
];
const ISSUES = [
  { id: 1, title: 'Crash on save', state: 'open', n: 5, labels: [{ name: 'bug' }, { name: 'ui' }] },
  { id: 3, title: 'Slow list', state: 'open', n: 3.5, labels: [{ name: 'perf' }] },
  { id: 4, title: 'Add <export> & more', state: 'open', n: 8, labels: [{ name: 'bug' }] },
  { id: 5, title: 'Login, "quoted"', state: 'closed', n: 2, labels: [{ name: 'Bug' }, { name: 'auth' }] },
];
const NEWS = {
  items: [
    { title: 'Release 2.0', link: 'https://e.test/r?a=1&b=2', pubDate: 'Mon, 07 Dec 2026', summary: 'Big <b>one</b>' },
    { title: 'No link', link: '', pubDate: null, summary: '' },
  ],
};

const q = (v: unknown) => JSON.stringify(v).replace(/'/g, "''");

/** The inline (bundle) script of an embed page, the CSP's script hashes and the viewer token's presence. */
function embedParts(html: string): { script: string | undefined; hashes: string[] } {
  const scripts = [...html.matchAll(/<script>([\s\S]*?)<\/script\s*>/gi)].map((m) => m[1]);
  const csp = /http-equiv="Content-Security-Policy" content="([^"]*)"/.exec(html)?.[1] ?? '';
  const hashes = [...csp.matchAll(/sha256-([A-Za-z0-9+/=]+)/g)].map((m) => m[1]);
  return { script: scripts[0], hashes };
}

/** What a bundle does to a stub page: the text it writes into each element it looks up. */
function runBundle(source: string): Record<string, string> {
  const written: Record<string, string> = {};
  const document = {
    getElementById: (id: string) => ({
      set textContent(v: string) {
        written[id] = String(v);
      },
    }),
  };
  runInNewContext(source, { document, window: {} }, { timeout: 1000 });
  return written;
}

export async function testArtifactEngines(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = (process.env.API_URL ?? '').replace(/\/api\/?$/, '');
  const request = async (doFetch: typeof fetch, method: string, path: string, body?: unknown, token: string | null = fixtures.authToken) => {
    const res = await doFetch(`${base}${path}`, {
      method,
      redirect: 'manual',
      headers: {
        Connection: 'close',
        ...(body !== undefined ? { 'Content-Type': 'application/json' } : {}),
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await res.text();
    let data: Body = {};
    try {
      data = JSON.parse(text) as Body;
    } catch {
      data = { text };
    }
    return { status: res.status, data, text };
  };
  const take = async (name: string, method: string, path: string, body?: unknown, ok: Ok = () => true, token: string | null = fixtures.authToken) => {
    let out: Body = {};
    await runner.test(name, async () => {
      const { status, data } = await request(fetch, method, path, body, token);
      check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
      out = data;
    });
    return out;
  };
  const step = async (name: string, method: string, path: string, body?: unknown, ok: Ok = () => true, token: string | null = fixtures.authToken) => {
    await take(name, method, path, body, ok, token);
  };
  const is = (code: number): Ok => (s) => s === code;
  const A = '/api/artifacts';
  const idOf = (b: Body) => ((b.artifact as Body | undefined)?.id as string | undefined) ?? '';

  await step('POST /modules/enable artifacts', 'POST', '/api/modules/enable', { ids: ['artifacts'] }, is(200));
  await step('PUT /settings/artifacts.bundlesDir to the run', 'PUT', '/api/settings/artifacts.bundlesDir', {
    value: `${process.env.CONFORMANCE_WORK ?? ''}/bundles`,
  }, is(200));

  // ── bundling ──
  const script = "<script>document.getElementById('sum').textContent = String([1, 2, 3].reduce((a, b) => a + b, 0));</script>";
  const page = await take('POST /artifacts page with a script', 'POST', A, {
    slug: PAGE, title: 'Conf <Page>', type: 'html',
    htmlTemplate: `<h1>{{title}}</h1><x-widget id="kpi"/><p id="sum"></p><x-widget id='md'></x-widget>${script}`,
    css: '.mine{color:red}',
  }, is(201));
  const pageId = idOf(page);
  check(pageId !== '', 'no page id');
  await runner.test('page embed: the bundle runs and the CSP pins it', async () => {
    const { status, text } = await request(unrecordedFetch, 'GET', `/a/${PAGE}/embed`);
    check(status === 200, `embed ${status}`);
    const { script: bundle, hashes } = embedParts(text);
    check(bundle !== undefined, 'no inlined bundle');
    const sha = createHash('sha256').update(bundle ?? '').digest('base64');
    check(hashes.includes(sha), `CSP ${hashes.join(',')} does not pin ${sha}`);
    const written = runBundle(bundle ?? '');
    check(JSON.stringify(written) === '{"sum":"6"}', `bundle wrote ${JSON.stringify(written)}`);
    check(!text.includes('[1, 2, 3].reduce'), 'the unbundled script reached the page');
  });
  await step('PUT /artifacts/:id css only keeps the bundle', 'PUT', `${A}/${pageId}`, { css: '.mine{color:blue}' }, is(200));
  await runner.test('page embed after a css-only update: the bundle still runs', async () => {
    const { text } = await request(unrecordedFetch, 'GET', `/a/${PAGE}/embed`);
    check(JSON.stringify(runBundle(embedParts(text).script ?? '')) === '{"sum":"6"}', 'bundle lost');
  });
  // nosemgrep: javascript.lang.security.audit.unknown-value-with-script-tag.unknown-value-with-script-tag -- test harness; pageId is the id the server under test returned, the <script> is the artifact body being saved
  await step('PUT /artifacts/:id script with an import', 'PUT', `${A}/${pageId}`, {
    htmlTemplate: "<p id=\"sum\"></p><script>import x from 'y'; document.getElementById('sum').textContent = x;</script>",
  }, is(200));
  await runner.test('PUT /artifacts/:id script that does not parse: saved with a build warning', async () => {
    // nosemgrep: javascript.lang.security.audit.unknown-value-with-script-tag.unknown-value-with-script-tag -- test harness; pageId is the id the server under test returned, the <script> is the artifact body being saved
    const { status, data } = await request(unrecordedFetch, 'PUT', `${A}/${pageId}`, {
      htmlTemplate: '<p id="sum"></p><script>let = ;</script>',
    });
    check(status === 200, `PUT ${status}`);
    const warnings = (data.warnings as string[] | undefined) ?? [];
    check(warnings.length === 1 && warnings[0].startsWith(BUILD_FAILED), `warnings ${JSON.stringify(warnings)}`);
  });
  await runner.test('page embed after a failed build: no bundle', async () => {
    const { status, text } = await request(unrecordedFetch, 'GET', `/a/${PAGE}/embed`);
    check(status === 200 && embedParts(text).script === undefined, `embed ${status} still carries a script`);
  });
  await step('GET /artifacts/:id/versions page', 'GET', `${A}/${pageId}/versions`, undefined, is(200));

  // ── toolbox: transforms, widgets, exports ──
  const board = await take('POST /artifacts board without a template', 'POST', A, { slug: BOARD, title: 'Board <1>', type: 'dashboard' }, is(201));
  const boardId = idOf(board);
  check(boardId !== '', 'no board id');
  await runner.test('seed sources, snapshots, transforms, widgets and exports', async () => {
    seedSql(`
      INSERT INTO artifact_data_sources (id, artifact_id, name, kind, principal_id)
        SELECT 'e1e1e1e1-0000-4000-8000-000000000001'::uuid, '${boardId}'::uuid, 'issues', 'http'::artifact_source_kind, created_by_user_id FROM artifacts WHERE id = '${boardId}'
        UNION ALL SELECT 'e1e1e1e1-0000-4000-8000-000000000002'::uuid, '${boardId}'::uuid, 'news', 'rss'::artifact_source_kind, created_by_user_id FROM artifacts WHERE id = '${boardId}'
        UNION ALL SELECT 'e1e1e1e1-0000-4000-8000-000000000003'::uuid, '${boardId}'::uuid, 'empty', 'http'::artifact_source_kind, created_by_user_id FROM artifacts WHERE id = '${boardId}'
        UNION ALL SELECT 'e1e1e1e1-0000-4000-8000-000000000004'::uuid, '${pageId}'::uuid, 'issues', 'http'::artifact_source_kind, created_by_user_id FROM artifacts WHERE id = '${pageId}';
      INSERT INTO artifact_data_snapshots (source_id, payload_json, captured_at) VALUES
        ('e1e1e1e1-0000-4000-8000-000000000001', '${q(ISSUES_OLD)}', '2099-01-01T00:00:00Z'),
        ('e1e1e1e1-0000-4000-8000-000000000001', '${q(ISSUES)}', '2099-01-02T00:00:00Z'),
        ('e1e1e1e1-0000-4000-8000-000000000002', '${q(NEWS)}', '2099-01-02T00:00:00Z'),
        ('e1e1e1e1-0000-4000-8000-000000000004', '${q(ISSUES)}', '2099-01-02T00:00:00Z');
      INSERT INTO artifact_transforms (artifact_id, name, tool_id, input_name, params_json, position) VALUES
        ('${boardId}', 'open', 'art_transform_filter', 'issues', '{"where":{"field":"state","op":"eq","value":"open"}}', 0),
        ('${boardId}', 'ranked', 'art_transform_sort', 'open', '{"by":"n","dir":"desc"}', 1),
        ('${boardId}', 'top', 'art_transform_top_n', 'ranked', '{"n":2}', 2),
        ('${boardId}', 'labels', 'art_transform_group_count', 'issues', '{"by":"labels[].name"}', 3),
        ('${boardId}', 'delta', 'art_transform_diff', 'issues', '{}', 4),
        ('${boardId}', 'first', 'art_transform_jsonpath', 'issues', '{"path":"0.title"}', 5),
        ('${boardId}', 'nothing', 'art_transform_jsonpath', 'issues', '{"path":"9.title"}', 6),
        ('${boardId}', 'ghost', 'art_transform_nope', 'issues', '{}', 7),
        ('${boardId}', 'orphan', 'art_transform_sort', 'missing', '{"by":"x"}', 8),
        ('${boardId}', 'wrongfam', 'art_widget_table', 'issues', '{}', 9),
        ('${boardId}', 'broken', 'art_transform_sort', 'first', '{"by":"x"}', 10),
        ('${boardId}', 'empty', 'art_transform_top_n', 'issues', '{"n":1}', 11);
      INSERT INTO artifact_widgets (artifact_id, slot, tool_id, bind_json, params_json, position) VALUES
        ('${boardId}', 'top_table', 'art_widget_table', '{"rows":"top"}', '{"columns":["id","title","labels.0.name"],"span":2}', 0),
        ('${boardId}', 'news', 'art_widget_list', '{"items":"news.items"}', '{}', 1),
        ('${boardId}', 'kpi', 'art_widget_kpi_card', '{"value":"labels.0.count","delta":"first"}', '{"label":"Top label","precision":2,"span":"3"}', 2),
        ('${boardId}', 'bars', 'art_widget_bar_chart', '{"data":"labels"}', '{}', 3),
        ('${boardId}', 'pie', 'art_widget_pie_chart', '{"data":"labels"}', '{"span":9}', 4),
        ('${boardId}', 'heat', 'art_widget_heatmap', '{}', '{"data":[{"x":"w10","y":"b","v":3},{"x":"w9","y":"a","v":1},{"x":"w9","y":"b","v":0.5}]}', 5),
        ('${boardId}', 'md', 'art_widget_markdown', '{}', '{"text":"## Notes\\n- **bold** and \`code\`\\n- [link](https://e.test)"}', 6),
        ('${boardId}', 'diagram', 'art_widget_mermaid', '{"source":"missing.path"}', '{}', 7),
        ('${boardId}', 'tree', 'art_widget_json_tree', '{"data":"delta"}', '{"expandDepth":2}', 8),
        ('${boardId}', 'unknown', 'art_widget_nope', '{}', '{}', 9),
        ('${boardId}', 'wrong', 'art_export_csv', '{}', '{}', 10),
        ('${pageId}', 'kpi', 'art_widget_kpi_card', '{"value":"issues.0.n"}', '{"label":"First n"}', 0),
        ('${pageId}', 'md', 'art_widget_markdown', '{}', '{"text":"*page* notes"}', 1);
      INSERT INTO artifact_exports (artifact_id, export_id, tool_id, bind_json, params_json) VALUES
        ('${boardId}', 'csv', 'art_export_csv', '{"rows":"issues"}', '{"columns":["id","title","labels"],"filename":"issues.CSV"}'),
        ('${boardId}', 'json', 'art_export_json', '{"data":"labels"}', '{"indent":4}'),
        ('${boardId}', 'md', 'art_export_markdown', '{"rows":"top"}', '{"title":"Top issues"}'),
        ('${boardId}', 'nodata', 'art_export_json', '{"data":"nothing"}', '{}'),
        ('${boardId}', 'badrows', 'art_export_csv', '{"rows":"first"}', '{}'),
        ('${boardId}', 'notool', 'art_widget_table', '{}', '{}');
    `);
  });
  for (const prefix of ['', '/__artifacts__']) {
    await step(`GET ${prefix}/a/:slug/embed board with widgets and transforms`, 'GET', `${prefix}/a/${BOARD}/embed`, undefined, is(200));
    for (const exp of ['csv', 'json', 'md', 'nodata', 'badrows', 'notool', 'conf-none']) {
      await step(`GET ${prefix}/a/:slug/export/${exp}`, 'GET', `${prefix}/a/${BOARD}/export/${exp}`);
    }
    await step(`GET ${prefix}/a/:slug/export/csv anonymous`, 'GET', `${prefix}/a/${BOARD}/export/csv`, undefined, is(404), null);
  }
  await step('GET /artifacts/:id/data/:sourceName issues', 'GET', `${A}/${boardId}/data/issues`, undefined, is(200));
  await step('PUT /artifacts/:id page without a script', 'PUT', `${A}/${pageId}`, {
    htmlTemplate: '<h1>{{title}}</h1><x-widget id="kpi"/><p>{{data.issues.0.title}}</p><x-widget id="md"></x-widget><x-widget id="none"/>',
  }, is(200));
  await step('GET /a/:slug/embed page with widgets', 'GET', `/a/${PAGE}/embed`, undefined, is(200));

  // ── refresh: toolbox, tool and mcp sources ──
  const refresh = await take('POST /artifacts refresh board', 'POST', A, { slug: REFRESH, title: 'Refresh', type: 'dashboard' }, is(201));
  const refreshId = idOf(refresh);
  check(refreshId !== '', 'no refresh id');
  await runner.test('seed toolbox sources', async () => {
    seedSql(`
      INSERT INTO artifact_data_sources (artifact_id, name, kind, tool_id, config_json, principal_id)
        SELECT '${refreshId}'::uuid, v.name, 'toolbox', v.tool_id, v.config::jsonb, a.created_by_user_id
        FROM artifacts a, (VALUES
          ('json-loopback', 'art_collect_http_json', '{"url":"http://127.0.0.1:9/x"}'),
          ('text-loopback', 'art_collect_http_text', '{"url":"http://127.0.0.1:9/x"}'),
          ('rss-no-url', 'art_collect_rss', '{}'),
          ('scrape-no-selector', 'art_collect_html_scrape', '{"url":"http://127.0.0.1:9/x"}'),
          ('scrape-loopback', 'art_collect_html_scrape', '{"url":"http://127.0.0.1:9/x","selector":"li"}'),
          ('unknown', 'art_collect_nope', '{}'),
          ('widget', 'art_widget_table', '{}'),
          ('no-tool', NULL, '{}')
        ) AS v(name, tool_id, config)
        WHERE a.id = '${refreshId}';
    `);
  });
  await step('POST /artifacts/:id/refresh toolbox sources', 'POST', `${A}/${refreshId}/refresh`, undefined, is(200));
  await step('GET /artifacts/:id/data-sources after the toolbox refresh', 'GET', `${A}/${refreshId}/data-sources`, undefined, is(200));
  await step('POST /artifacts/:id/data-sources http', 'POST', `${A}/${refreshId}/data-sources`, { name: 'site', kind: 'http', config: { url: 'https://example.com/' } }, is(201));
  await step('PUT /settings/security.egressPolicy deny by default', 'PUT', '/api/settings/security.egressPolicy', { value: { default: 'deny', rules: [], tools: {}, roles: {} } }, is(200));
  await step('POST /artifacts/:id/refresh under a deny policy', 'POST', `${A}/${refreshId}/refresh`, undefined, is(200));
  await step('POST /settings/security.egressPolicy/reset', 'POST', '/api/settings/security.egressPolicy/reset', undefined, is(200));

  const agents = await take('POST /artifacts agent-tool sources', 'POST', A, { slug: 'conf-eng-agent', title: 'Agent tools', type: 'dashboard' }, is(201));
  const agentsId = idOf(agents);
  await step('POST /artifacts/:id/data-sources tool', 'POST', `${A}/${agentsId}/data-sources`, { name: 'tool', kind: 'tool', config: { tool: 'conf_no_such_tool' } }, is(201));
  await step('POST /artifacts/:id/data-sources mcp', 'POST', `${A}/${agentsId}/data-sources`, { name: 'mcp', kind: 'mcp', config: { server: 'conf-no-such-server', tool: 'x' } }, is(201));
  await runner.test('seed toolbox sources that run an agent or MCP tool', async () => {
    seedSql(`
      INSERT INTO artifact_data_sources (artifact_id, name, kind, tool_id, config_json, principal_id)
        SELECT '${agentsId}'::uuid, v.name, 'toolbox', v.tool_id, v.config::jsonb, a.created_by_user_id
        FROM artifacts a, (VALUES
          ('octipus-tool', 'art_collect_octipus_tool', '{"tool":"conf_no_such_tool"}'),
          ('mcp-tool', 'art_collect_mcp', '{"server":"conf-no-such-server","tool":"x"}')
        ) AS v(name, tool_id, config)
        WHERE a.id = '${agentsId}';
    `);
  });
  await step('POST /artifacts/:id/refresh tool and mcp sources', 'POST', `${A}/${agentsId}/refresh`, undefined, is(200));
  await step('GET /artifacts/:id/data-sources after the tool refresh', 'GET', `${A}/${agentsId}/data-sources`, undefined, is(200));

  await step('POST /settings/artifacts.bundlesDir/reset', 'POST', '/api/settings/artifacts.bundlesDir/reset', undefined, is(200));
}
