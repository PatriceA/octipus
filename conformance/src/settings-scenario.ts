/**
 * Settings scenario: the whole `settings` route group (plan item 2-g1),
 * including what the scripts/e2e suite leaves out — the host-bound routes
 * (egress, execution environments, companion maintenance, CLI tools), the
 * non-admin refusals (seeded non-admin `conformance_bob` of the
 * notifications-tenancy scenario), anonymous access, reads of every value
 * kind (plain, masked stored secret, vault secret before and after it
 * exists, retired key, unknown key), the value checks of
 * `SettingsService.set` (enum, range, type, retired), the refusals of
 * `PUT /:key`, batch with mixed results, reset, and the setup flag.
 *
 * Two cross-group cases write `security.shellSandbox` through this group and
 * read it back through `GET /settings/execution-environments` (`legacy.sandbox`,
 * Node's hot-reloaded config), the dependant that stays with Node.
 *
 * Runs after notifications-tenancy (its non-admin user and session); last,
 * so its writes change no earlier recording.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { crossGroupSuite } from './cross-group.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/** The routes and refusals every non-admin gets. */
const ADMIN_ONLY: Array<[string, string, unknown?]> = [
  ['GET', '/settings'],
  ['GET', '/settings/registry'],
  ['GET', '/settings/category/litellm'],
  ['GET', '/settings/logging.level'],
  ['PUT', '/settings/logging.level', { value: 'warn' }],
  ['PUT', '/settings/batch', { settings: { 'logging.level': 'warn' } }],
  ['POST', '/settings/logging.level/reset'],
  ['POST', '/settings/setup-complete'],
  ['GET', '/settings/egress'],
  ['GET', '/settings/execution-environments'],
  ['PUT', '/settings/execution-environments/conf-env', { id: 'conf-env' }],
  ['DELETE', '/settings/execution-environments/conf-env'],
  ['POST', '/settings/execution-environments/conf-env/test', {}],
  ['GET', '/settings/companion-maintenance'],
  ['PUT', '/settings/companion-maintenance', { enabled: false }],
  ['POST', '/settings/companion-maintenance/test'],
  ['GET', '/settings/cli-tools'],
  ['PUT', '/settings/cli-tools-kubeconfig', { path: null }],
  ['PUT', '/settings/cli-tools/ls', { path: '/bin/ls' }],
  ['DELETE', '/settings/cli-tools/ls'],
];

export async function testSettingsNative(runner: TestRunner, client: APIClient): Promise<void> {
  const call = (method: string, path: string, body?: unknown) => client.request<Body>(method, path, body);
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    runner.test(name, async () => {
      const { status, data } = await call(method, path, body);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });

  await runner.test('non-admin: every admin route refuses', async () => {
    for (const [method, path, body] of ADMIN_ONLY) {
      const { status, data } = await client.request<Body>(method, path, body, BOB_TOKEN);
      check(typeof data.error === 'string' && data.error.includes('Admin'), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    }
  });

  await runner.test('non-admin and anonymous: setup status is public', async () => {
    for (const token of [BOB_TOKEN, '']) {
      const { status, data } = await client.request<Body>('GET', '/settings/setup-status', undefined, token);
      check(status === 200 && typeof data.setupComplete === 'boolean', `${status} ${JSON.stringify(data)}`);
    }
  });

  await runner.test('anonymous: other routes are refused', async () => {
    for (const [method, path, body] of [['GET', '/settings'], ['GET', '/settings/logging.level'], ['PUT', '/settings/logging.level', { value: 'warn' }], ['POST', '/settings/setup-complete']] as const) {
      const { status } = await client.request<Body>(method, path, body, '');
      check(status === 401, `${method} ${path}: ${status}`);
    }
  });

  // ── reads ──
  await step('GET /settings/registry', 'GET', '/settings/registry', undefined, (s, d) => s === 200 && Array.isArray(d.registry));
  await step('GET /settings', 'GET', '/settings', undefined, (s, d) => s === 200 && !!d.settings);
  for (const category of ['agent', 'litellm', 'voice', 'security', 'nonexistent']) {
    await step(`GET /settings/category/${category}`, 'GET', `/settings/category/${category}`);
  }
  for (const key of ['logging.level', 'sessions.retentionDays', 'artifacts.tokenSecret', 'litellm.apiKey', 'voice.sttProvider', 'workspace.rootPath', 'mcp.servers', 'no.such.key']) {
    await step(`GET /settings/${key}`, 'GET', `/settings/${key}`);
  }

  // ── PUT /:key ──
  const puts: Array<[string, string, unknown]> = [
    ['enum value', 'logging.level', { value: 'warn' }],
    ['enum refused', 'logging.level', { value: 'loud' }],
    ['number refused by type', 'sessions.retentionDays', { value: '3' }],
    ['number refused by range', 'sessions.retentionDays', { value: -1 }],
    ['number refused as fraction', 'sessions.retentionDays', { value: 2.5 }],
    ['fractional number', 'learning.relatedSimilarity', { value: 0.25 }],
    ['number', 'sessions.retentionDays', { value: 4 }],
    ['boolean', 'security.shellSshAgent', { value: true }],
    ['boolean refused by type', 'security.shellSshAgent', { value: 'yes' }],
    ['json without schema', 'voice.profiles', { value: [{ id: 'p1', weight: 1.0, tags: { 2: 'b', 1: 'a' } }] }],
    ['stored secret', 'artifacts.tokenSecret', { value: 'conformance-token-secret' }],
    ['retired key', 'voice.sttProvider', { value: 'auto' }],
    ['modules are refused', 'modules.enabled', { value: [] }],
    ['environments are refused', 'security.executionEnvironments', { value: [] }],
    ['unknown key', 'no.such.key', { value: 1 }],
    ['null value', 'logging.level', { value: null }],
    ['missing value', 'logging.level', {}],
  ];
  for (const [what, key, body] of puts) await step(`PUT /settings/${key}: ${what}`, 'PUT', `/settings/${key}`, body);
  // A decoded NUL (`%00`, `\u0000`) is rejected by PostgreSQL; Node answers these (item 38).
  await step('PUT /settings/logging.level: NUL value', 'PUT', '/settings/logging.level', { value: 'a\u0000b' });
  await step('GET /settings/%00', 'GET', '/settings/%00');
  await step('PUT /settings/batch: NUL key', 'PUT', '/settings/batch', { settings: { 'no\u0000key': 1 } });
  for (const key of ['logging.level', 'sessions.retentionDays', 'artifacts.tokenSecret', 'voice.profiles']) {
    await step(`GET /settings/${key} after the writes`, 'GET', `/settings/${key}`);
  }
  await step('GET /settings/category/agent after the writes', 'GET', '/settings/category/agent');

  // ── batch ──
  await step('PUT /settings/batch: mixed results', 'PUT', '/settings/batch', {
    settings: { 'logging.level': 'error', 'sessions.retentionDays': 'x', 'no.key': 1, 'modules.enabled': [], 'security.executionEnvironments': [], 'voice.sttProvider': 'auto', 'security.shellSshAgent': false },
  });
  await step('PUT /settings/batch: nothing written', 'PUT', '/settings/batch', { settings: { 'no.key1': 'a', 'sessions.retentionDays': -5 } });
  await step('PUT /settings/batch: empty', 'PUT', '/settings/batch', { settings: {} });
  await step('PUT /settings/batch: schema refused', 'PUT', '/settings/batch', { settings: 'nope' });
  await step('PUT /settings/batch: Node-checked key', 'PUT', '/settings/batch', { settings: { 'n8n.url': 'http://127.0.0.1:5678', 'logging.level': 'info' } });
  // PostgreSQL refuses NUL in text: storage failures before and after a write stay per entry.
  await step('PUT /settings/batch: storage failures', 'PUT', '/settings/batch', {
    settings: { 'teams.appId': 'a\u0000b', 'sessions.retentionDays': 9, 'voice.language': '\u0000' },
  });
  await step('GET /settings/sessions.retentionDays after storage failures', 'GET', '/settings/sessions.retentionDays');

  // ── reset ──
  for (const key of ['sessions.retentionDays', 'artifacts.tokenSecret', 'voice.profiles', 'modules.enabled', 'voice.sttProvider', 'no.such.key']) {
    await step(`POST /settings/${key}/reset`, 'POST', `/settings/${key}/reset`);
  }
  await step('GET /settings/sessions.retentionDays after reset', 'GET', '/settings/sessions.retentionDays');

  // ── setup flag ──
  await step('GET /settings/setup-status', 'GET', '/settings/setup-status');
  await step('POST /settings/setup-complete', 'POST', '/settings/setup-complete', undefined, (s, d) => s === 200 && d.success === true);
  await step('GET /settings/setup-status after setup-complete', 'GET', '/settings/setup-status', undefined, (s, d) => s === 200 && d.setupComplete === true);

  // ── host-bound routes (Node) ──
  await step('GET /settings/egress', 'GET', '/settings/egress');
  await step('GET /settings/execution-environments', 'GET', '/settings/execution-environments');
  await step('PUT /settings/execution-environments/:id: invalid profile', 'PUT', '/settings/execution-environments/conf-env', { id: 'conf-env' }, (s) => s === 400);
  await step('POST /settings/execution-environments/:id/test: unknown environment', 'POST', '/settings/execution-environments/conf-env/test', {}, (s) => s === 404);
  await step('DELETE /settings/execution-environments/:id', 'DELETE', '/settings/execution-environments/conf-env', undefined, (s, d) => s === 200 && d.success === true);
  await step('GET /settings/companion-maintenance', 'GET', '/settings/companion-maintenance');
  await step('PUT /settings/companion-maintenance: missing directory', 'PUT', '/settings/companion-maintenance', { enabled: true, roots: ['/nonexistent-conformance-dir'] }, (s) => s === 400);
  await step('POST /settings/companion-maintenance/test: no saved scope', 'POST', '/settings/companion-maintenance/test');
  await step('GET /settings/cli-tools', 'GET', '/settings/cli-tools');
  await step('PUT /settings/cli-tools-kubeconfig: remove', 'PUT', '/settings/cli-tools-kubeconfig', { path: null }, (s, d) => s === 200 && d.success === true);
  await step('PUT /settings/cli-tools-kubeconfig: unreadable file', 'PUT', '/settings/cli-tools-kubeconfig', { path: '/nonexistent-kubeconfig' }, (s) => s === 400);
  await step('PUT /settings/cli-tools/:name: missing executable', 'PUT', '/settings/cli-tools/conf-tool', { path: '/nonexistent-conformance-tool' }, (s) => s === 400);
  await step('DELETE /settings/cli-tools/:name', 'DELETE', '/settings/cli-tools/conf-tool', undefined, (s, d) => s === 200 && d.success === true);

  // ── cross-group: a native write reaches Node's hot-reloaded config ──
  const sandbox = (want: string) => (status: number, data: unknown) =>
    status === 200 && (data as { legacy?: { sandbox?: string } }).legacy?.sandbox === want;
  await crossGroupSuite({
    name: 'security.shellSandbox written here reaches GET /settings/execution-environments',
    write: { method: 'PUT', path: '/settings/security.shellSandbox', body: { value: 'auto' }, expectStatus: 200 },
    read: { method: 'GET', path: '/settings/execution-environments' },
    observed: sandbox('auto'),
  })(runner, client);
  await crossGroupSuite({
    name: 'security.shellSandbox reset here reaches GET /settings/execution-environments',
    write: { method: 'POST', path: '/settings/security.shellSandbox/reset', expectStatus: 200 },
    read: { method: 'GET', path: '/settings/execution-environments' },
    observed: sandbox('off'),
  })(runner, client);

  // ── a vault secret: written by Node, then every read naming it is Node's ──
  await step('PUT /settings/litellm.apiKey (vault)', 'PUT', '/settings/litellm.apiKey', { value: 'conformance-litellm-key' }, (s, d) => s === 200 && d.success === true);
  await step('GET /settings/litellm.apiKey masked', 'GET', '/settings/litellm.apiKey', undefined, (s, d) => s === 200 && d.value === '••••••••');
  await step('GET /settings/category/litellm masked', 'GET', '/settings/category/litellm');
  await step('GET /settings with a vault secret', 'GET', '/settings');
}

/**
 * Plan item C4 (d9d25684): what `settings-native` left to Node — the boot
 * schemas of the URL and JSON keys, IPv6 zones in address lists,
 * `artifacts.host`, a relative or `..` `workspace.rootPath` — and the two
 * runtime probes of an enabled runtime: the readiness check of an enabled
 * host environment and the write probe of an enabled maintenance runtime,
 * both in `/tmp`. Every value it writes is reset or removed again.
 *
 * Runs after artifacts-recording; last, so its writes change no earlier
 * recording.
 */
export async function testSettingsLeftovers(runner: TestRunner, client: APIClient): Promise<void> {
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    runner.test(name, async () => {
      const { status, data } = await client.request<Body>(method, path, body);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const refused = (s: number, d: Body) => s === 200 && typeof d.error === 'string';
  const written = (s: number, d: Body) => s === 200 && d.success === true;

  // ── boot schemas (refused, then a valid value and its reset) ──
  const hook = { name: 'test', command: 'npm test', root: '/repo' };
  const reg = { name: 'r', url: 'https://r.example/index.json' };
  const refusals: Array<[string, unknown]> = [
    ['n8n.url', 'not a url'],
    ['ollama.url', ''],
    ['litellm.proxyUrl', 'https://'],
    ['agent.evidenceHooks', [hook, hook]],
    ['skills.registries', [reg, { ...reg, name: 'R' }]],
    ['security.egressPolicy', { rules: [{ action: 'allow', host: '*.10.0.0.1' }] }],
    ['security.cliKubeconfigs', [{ userId: 'u', path: 'k', resolvedPath: '/k', context: 'c' }]],
    ['security.cliRuntimes', [{ name: '-x', path: '/x', resolvedPath: '/x' }]],
    ['security.companionMaintenance', { enabled: true }],
    ['plugins.trustedPublishers', [{ name: 'p', publicKey: 'k', notAfter: '2027-02-30' }]],
    ['plugins.registries', [{ ...reg, name: ' Marketplace ' }]],
    ['plugins.marketplace', { url: 'https://u@m.example/' }],
    ['security.trustedProxies', ['fe80::1%_x']],
    ['federation.lanCidrs', ['fe80::1%']],
  ];
  for (const [key, value] of refusals) await step(`PUT /settings/${key}: schema refused`, 'PUT', `/settings/${key}`, { value }, refused);
  const valid: Array<[string, unknown]> = [
    ['n8n.url', ' http://127.0.0.1:5678\t'],
    ['agent.evidenceHooks', [{ ...hook, command: '  npm test  ' }]],
    ['skills.registries', [{ ...reg, url: ' https://r.example/index.json ' }]],
    ['security.egressPolicy', { default: 'allow', rules: [{ action: 'allow', cidr: '::ffff:10.0.0.0/104' }], tools: { shell: {} } }],
    ['plugins.trustedPublishers', [{ name: 'p', publicKey: 'k', notAfter: '2028-02-29T24:00Z', extra: 1 }]],
    ['plugins.marketplace', false],
    ['security.trustedProxies', ['fe80::1%eth0/64']],
    ['federation.lanCidrs', ['fe80::1%eth0']],
  ];
  for (const [key, value] of valid) {
    await step(`PUT /settings/${key}: accepted`, 'PUT', `/settings/${key}`, { value }, written);
    await step(`GET /settings/${key} after the write`, 'GET', `/settings/${key}`);
  }
  await step('PUT /settings/batch: boot schemas', 'PUT', '/settings/batch', {
    settings: { 'n8n.url': 'x', 'plugins.registries': [reg, reg], 'security.trustedProxies': ['::1%lo'], 'logging.level': 'info' },
  });
  for (const [key] of [...valid, ['security.trustedProxies'], ['logging.level']]) {
    await step(`POST /settings/${key}/reset`, 'POST', `/settings/${key}/reset`);
  }

  // ── artifacts.host and workspace.rootPath ──
  for (const [what, value] of [['wrong type', 5], ['not a host', 'not a host'], ['blank', ' '], ['scheme without host', 'mailto:x'], ['empty', ''], ['null', null]] as const) {
    await step(`PUT /settings/artifacts.host: ${what}`, 'PUT', '/settings/artifacts.host', { value });
  }
  await step('PUT /settings/artifacts.host: a host of its own', 'PUT', '/settings/artifacts.host', { value: 'https://Artifacts.Conformance.invalid:443/' }, written);
  await step('PUT /settings/batch: artifacts.host refused', 'PUT', '/settings/batch', { settings: { 'artifacts.host': 'a b', 'logging.level': 'warn' } });
  await step('POST /settings/artifacts.host/reset', 'POST', '/settings/artifacts.host/reset');
  await step('POST /settings/logging.level/reset', 'POST', '/settings/logging.level/reset');
  for (const [what, value] of [['relative missing folder', 'conformance-missing-dir/x'], ['dot-dot to /tmp', '/tmp/conformance-missing/../'], ['dot-dot to a file', '/etc/hostname/../hostname']] as const) {
    await step(`PUT /settings/workspace.rootPath: ${what}`, 'PUT', '/settings/workspace.rootPath', { value });
  }
  await step('POST /settings/workspace.rootPath/reset', 'POST', '/settings/workspace.rootPath/reset');

  // ── runtime probes of enabled runtimes ──
  const me = await client.request<{ id?: string; user?: { id?: string } }>('GET', '/auth/me');
  const userId = me.data.user?.id ?? me.data.id;
  const env = { id: 'conf-ready', name: 'Conformance host', userId, backend: 'host', roots: ['/tmp'] };
  await step('PUT /settings/execution-environments/:id: enabled host environment', 'PUT', '/settings/execution-environments/conf-ready', env, (s) => s === 200);
  await step('POST /settings/execution-environments/:id/test: ready', 'POST', '/settings/execution-environments/conf-ready/test', {}, (s, d) => s === 200 && d.status === 'ready');
  await step('POST /settings/execution-environments/:id/test: passing command', 'POST', '/settings/execution-environments/conf-ready/test', { command: 'printf conformance' }, (s, d) => s === 200 && d.status === 'ready');
  await step('POST /settings/execution-environments/:id/test: failing command', 'POST', '/settings/execution-environments/conf-ready/test', { command: 'false' }, (s) => s === 200);
  await step('DELETE /settings/execution-environments/:id: enabled host environment', 'DELETE', '/settings/execution-environments/conf-ready', undefined, written);
  await step('PUT /settings/companion-maintenance: enabled in /tmp', 'PUT', '/settings/companion-maintenance', { enabled: true, roots: ['/tmp'] }, (s) => s === 200);
  await step('POST /settings/companion-maintenance/test: enabled runtime', 'POST', '/settings/companion-maintenance/test', undefined, (s, d) => s === 200 && d.passed === true);
  await step('PUT /settings/companion-maintenance: disabled again', 'PUT', '/settings/companion-maintenance', { enabled: false }, (s) => s === 200);
  await step('POST /settings/companion-maintenance/test: disabled runtime', 'POST', '/settings/companion-maintenance/test', undefined, (s) => s === 400);
}
