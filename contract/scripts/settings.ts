/**
 * contract/settings-registry.json — the settings registry
 * (src/config/settings-registry.ts) as data, for the native `settings`
 * route group (rust/crates/octipus-api/src/routes/settings.rs).
 *
 * - `registry`: every definition in registry order, with the UI constraints
 *   `getFieldConstraints` derives from the boot schema and `check`, the part
 *   of the boot schema `SettingsService.set` validates against
 *   (`validateSettingValue`) in a form Rust interprets: `any` (no schema, or
 *   a `catch` wrapper that accepts everything), `number` with Zod's checks in
 *   order, `enum`, `plain` (a string, boolean or string array without checks:
 *   the type check already decides), or `node` (a schema Rust does not
 *   reproduce; writes of that key are handed to Node).
 * - A default under the home directory (`workspace.rootPath`) is written as
 *   `homeRelativeDefault` instead, so the file is the same on every machine.
 * - contract/fixtures/settings-validation.json: probe values (common ones,
 *   each check bound ±1 and ±0.5, each enum value, the default) run through
 *   the real `set` checks (retired, type check, boot schema), with the error
 *   text `set` throws or null. The Rust tests replay them against its
 *   interpretation of `check`.
 *
 * Object key order is kept (not `writeStable`): `defaultValue` is written
 * back to the `settings` table as `JSON.stringify` text on reset.
 */
import { homedir } from 'node:os';
import { join } from 'node:path';
import { applyContractEnv, report, writeText } from './lib';

applyContractEnv();

const { SETTINGS_REGISTRY, getCategories } = await import('../../src/config/settings-registry');
const { getFieldConstraints, getFieldSchema, validateSettingValue } = await import('../../src/config/schema-introspect');
const { SettingsService } = await import('../../src/config/settings-service');

type Json = unknown;
// Zod 4 keeps its graph untyped; same walk as schema-introspect.ts.
type Node = any;

const WRAPPERS = new Set(['default', 'prefault', 'optional', 'nullable', 'catch', 'readonly']);

function check(key: string, valueType: string): Json {
  let node: Node = getFieldSchema(key);
  if (!node) return { kind: 'any' };
  const wrappers: string[] = [];
  while (node?.def && WRAPPERS.has(node.def.type) && node.def.innerType) {
    wrappers.push(node.def.type);
    node = node.def.innerType;
  }
  if (wrappers.includes('catch')) return { kind: 'any' };
  const checks: Node[] = (node.def.checks ?? []).map((c: Node) => c._zod.def);
  const type = node.def.type;
  if (type === 'number' && valueType === 'number') {
    const known = checks.every((c) => c.check === 'greater_than' || c.check === 'less_than' || (c.check === 'number_format' && c.format === 'safeint'));
    if (!known) return { kind: 'node' };
    return {
      kind: 'number',
      checks: checks.map((c) => (c.check === 'number_format' ? { check: 'safeint' } : { check: c.check, value: c.value, inclusive: c.inclusive })),
    };
  }
  if (type === 'enum' && valueType === 'string') return { kind: 'enum', values: Object.values(node.def.entries) };
  const plainArray = type === 'array' && checks.length === 0 && node.def.element.def.type === 'string' && (node.def.element.def.checks ?? []).length === 0;
  if (checks.length === 0 && ((type === 'string' && valueType === 'string') || (type === 'boolean' && valueType === 'boolean') || (plainArray && valueType === 'string_array'))) {
    return { kind: 'plain' };
  }
  return { kind: 'node' };
}

const svc = new SettingsService();
// The checks of `SettingsService.set` before it touches storage.
function setError(key: string, value: unknown): string | null {
  const def = SETTINGS_REGISTRY.find((d) => d.key === key);
  try {
    if (def?.retired) throw new Error(`${key} is retired: ${def.retired}`);
    if (def) {
      (svc as unknown as { validateType(v: unknown, t: string): void }).validateType(value, def.valueType);
      if (!def.isSecret) {
        const result = validateSettingValue(key, value);
        if (!result.ok) throw new Error(`Invalid value for ${key}: ${result.message}`);
      }
    }
    return null;
  } catch (error) {
    return (error as Error).message;
  }
}

const HOME = homedir();
const registry = SETTINGS_REGISTRY.map((def) => {
  const home = typeof def.defaultValue === 'string' && def.defaultValue.startsWith(`${HOME}/`);
  return {
    key: def.key,
    category: def.category,
    valueType: def.valueType,
    ...(home ? { defaultValue: null, homeRelativeDefault: (def.defaultValue as string).slice(HOME.length + 1) } : { defaultValue: def.defaultValue }),
    description: def.description,
    isSecret: def.isSecret,
    vaultName: def.vaultName,
    envVar: def.envVar,
    retired: def.retired,
    constraints: getFieldConstraints(def.key) ?? undefined,
    check: check(def.key, def.valueType),
  };
});
if (join(HOME, '.octipus', 'workspace') !== SETTINGS_REGISTRY.find((d) => d.key === 'workspace.rootPath')?.defaultValue) {
  throw new Error('workspace.rootPath default is no longer the home workspace');
}

const COMMON: unknown[] = [null, true, false, 0, -1, 1, 1.5, -0.5, 2 ** 53, 2 ** 53 - 1, -(2 ** 53), 1e15, '', 'x', 'debug', [], ['a'], [1], {}, { a: 1 }];
// Key-specific probes of the schemas Rust ports by hand
// (settings_registry::ported_issue): each refinement, format and bound.
const ED = 'MCowBQYDK2VwAyEAERERERERERERERERERERERERERERERERERERERERERE=';
const X25519 = 'MCowBQYDK2VuAyEAIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiIiI=';
const pem = (body: string, nl = '\n') => `-----BEGIN PUBLIC KEY-----${nl}${body}${nl}-----END PUBLIC KEY-----`;
const URLS = ['https://a.example', 'http://x', 'x', ' https://a.example ', 'https://exa\nmple.com', 'mailto:a@b', 'https://', 'http://[::1]:80/p', 'http://a b', 'ftp://h/p', 'https://a.example/#f', 'https://u:p@h', `https://h/${'a'.repeat(2000)}`, '//h', 'file:///x', 'https://h:99999'];
const HOOK = { name: 'test', command: 'npm test', root: '/repo' };
const REG = { name: 'r', url: 'https://r.example/index.json' };
const RULE = { action: 'allow', host: 'example.com' };
const KEY_PROBES: Record<string, unknown[]> = {
  'litellm.proxyUrl': URLS,
  'ollama.url': URLS,
  'n8n.url': URLS,
  'agent.evidenceHooks': [
    [HOOK], [{ ...HOOK, timeoutMs: 5000 }], [{ ...HOOK, name: 'bad name' }], [{ ...HOOK, command: '  ' }], [{ ...HOOK, command: 'a\nb' }], [{ ...HOOK, command: 'x'.repeat(501) }],
    [{ ...HOOK, root: 'rel' }], [{ ...HOOK, root: 'C:\\r' }], [{ ...HOOK, root: '' }], [{ ...HOOK, root: '/r\t' }], [{ ...HOOK, timeoutMs: 999 }], [{ ...HOOK, timeoutMs: 600001 }], [{ ...HOOK, timeoutMs: 1.5 }],
    [{ ...HOOK, extra: 1 }], [{ name: 'x' }], [HOOK, HOOK], [HOOK, { ...HOOK, root: '/other' }], Array(4).fill(0).map((_, i) => ({ ...HOOK, name: `h${i}`, timeoutMs: 600000 })), Array(51).fill(HOOK),
    [{ ...HOOK, name: 5, command: 5 }], [{ ...HOOK, timeoutMs: '1' }], [{ ...HOOK, command: ' x ' }, { ...HOOK, command: 'y' }],
  ],
  'skills.registries': [
    [REG], [{ ...REG, publishers: ['p'] }], [{ ...REG, name: '' }], [{ ...REG, name: ' r' }], [{ ...REG, name: 'a\u0001' }], [{ ...REG, name: 'n'.repeat(101) }], [{ ...REG, url: 'http://r' }], [{ ...REG, url: 'x' }],
    [{ ...REG, url: `https://r/${'a'.repeat(2000)}` }], [{ ...REG, publishers: [''] }], [{ ...REG, publishers: Array(21).fill('p') }], [{ ...REG, extra: 1 }], [REG, { ...REG, name: 'R' }], Array(21).fill(REG), [{ url: 5 }], [{ ...REG, url: ' https://r ' }],
  ],
  'security.cliKubeconfigs': [
    [{ userId: 'u', path: '/k', resolvedPath: '/k', context: 'c' }], [{ userId: '', path: 'k', resolvedPath: 'k', context: '' }], [{ userId: 'u', path: '/k', resolvedPath: '/k', context: 'c', x: 1 }],
    [{ userId: 'u' }], Array(201).fill({ userId: 'u', path: '/k', resolvedPath: '/k', context: 'c' }), [{ userId: 5, path: '/k', resolvedPath: '/k', context: 'c' }],
  ],
  'security.cliRuntimes': [[{ name: 'gh', path: '/usr/bin/gh', resolvedPath: '/usr/bin/gh' }], [{ name: '-x', path: 'p', resolvedPath: '/a\n' }], [{ name: 'a', path: '/a', resolvedPath: '/a' }, { name: 'a', path: '/b', resolvedPath: '/b' }], [{ name: 'a' }]],
  'security.companionMaintenance': [{ enabled: true }, { enabled: false, userId: null }, { roots: ['rel'] }, { enabled: true, userId: '11111111-1111-4111-8111-111111111111', roots: ['/a'] }, { x: 1 }],
  'security.egressPolicy': [
    { default: 'deny' }, { default: 'x' }, { rules: [RULE] }, { rules: [{ action: 'deny', cidr: '10.0.0.0/8' }] }, { rules: [{ action: 'deny', cidr: '10.0.0.0/33' }] }, { rules: [{ action: 'allow' }] }, { rules: [{ ...RULE, cidr: '10.0.0.0/8' }] },
    { rules: [{ action: 'allow', host: '*.10.0.0.1' }] }, { rules: [{ action: 'allow', host: 'a*b' }] }, { rules: [{ action: 'allow', host: '' }] }, { rules: [{ action: 'allow', host: 'bad host' }] }, { rules: [{ action: 'allow', host: '*' }] },
    { rules: [{ ...RULE, ports: [] }] }, { rules: [{ ...RULE, ports: [0, 65536, 1.5] }] }, { rules: [{ ...RULE, ports: [443], schemes: ['https', 'ftp'] }] }, { rules: [{ ...RULE, schemes: [] }] }, { rules: [{ ...RULE, note: 'n'.repeat(201) }] },
    { rules: [{ ...RULE, x: 1 }] }, { rules: [{ action: 'nope', host: 'h' }] }, { tools: { shell: { default: 'deny' } } }, { tools: { 'bad key!': {} } }, { tools: { shell: { x: 1 } } }, { roles: { research: { rules: [RULE] } } },
    { roles: { 'r:x': {} } }, { tools: Object.fromEntries(Array(201).fill(0).map((_, i) => [`t${i}`, {}])) }, { requireEnforcement: 'yes' }, { extra: 1 }, { rules: [{ action: 'deny', cidr: '::ffff:10.0.0.0/104' }] }, { rules: [{ action: 'deny', cidr: '::ffff:10.0.0.0/64' }] },
    { tools: 5 }, { rules: [{ action: 'allow', host: 'h'.repeat(261) }] }, { rules: Array(501).fill(RULE) }, { rules: [{ action: 'allow', host: '*.example.com' }] }, { rules: [{ action: 'allow', host: 'EXAMPLE.com.' }] },
  ],
  'security.trustedProxies': [['fe80::1%eth0'], ['fe80::1%eth0/64'], ['fe80::1%'], ['fe80::1%a b'], ['1.2.3.4%eth0'], ['::ffff:1.2.3.4%x'], ['fe80::1%a.b:c-d'], ['fe80::1%_x'], ['10.0.0.1', 'fe80::1%x/200']],
  'federation.lanCidrs': [['fe80::1%eth0'], ['fe80::1%eth0/64'], ['fe80::1%'], ['fe80::1%_x/10']],
  'plugins.trustedPublishers': [
    [{ name: 'p', publicKey: 'k' }], [{ name: 'p', publicKey: 'k', extra: 1 }], [{ name: '', publicKey: '' }], [{ name: 'p', publicKey: 'k'.repeat(2001) }], [{ name: 'p', publicKey: 'k', revoked: 'no' }],
    ...['2027-01-01', '2027-02-30', '2027-13-01', '0050-01-01', '2027-01-01T10:00Z', '2027-01-01T24:00Z', '2027-01-01T24:01Z', '2027-01-01T10:60Z', '2027-01-01T10:00:60Z', '2027-01-01T10:00+24:00', '2027-01-01T10:00+23:59', '2027-01-01T10:00:00.123456Z', '2027-1-1', '2027-01-01T10:00', 'x', '2027-02-29', '2028-02-29']
      .map((notAfter) => [{ name: 'p', publicKey: 'k', notAfter }]),
    [{ name: 'p', publicKey: 'k', notAfter: 5 }], [{ name: 'p' }],
  ],
  'plugins.registries': [
    [REG], [{ ...REG, publisher: 'p' }], [{ ...REG, name: ' Marketplace ' }], [{ ...REG, name: '' }], [{ ...REG, url: 'http://r' }], [{ ...REG, url: 'x' }], [{ ...REG, publisher: '' }], [{ ...REG, extra: 1 }], [REG, REG], [REG, { ...REG, name: 'R' }], [{ url: 5 }],
  ],
  'plugins.marketplace': [
    { enabled: false }, { url: 'https://m.example/index.json' }, { url: 'http://m' }, { url: 'https://m/#f' }, { url: 'https://u@m/' }, { url: 'x' }, { x: 1 }, { enabled: 'no' },
    { rootKeys: { root: pem(ED) } }, { rootKeys: { root: pem(ED), rootBackup: pem(ED) } }, { rootKeys: { root: pem(ED), rootBackup: ` ${pem(ED)}\n` } }, { rootKeys: { root: pem(X25519) } }, { rootKeys: { root: 'nope' } },
    { rootKeys: { root: pem(ED, '\r\n') } }, { rootKeys: { root: `-----BEGIN PUBLIC KEY-----${ED}-----END PUBLIC KEY-----` } }, { rootKeys: { root: pem(`${ED.slice(0, 20)}\n${ED.slice(20)}`) } }, { rootKeys: { root: pem(`${ED}=`) } },
    { rootKeys: { root: pem('AAAA') } }, { rootKeys: {} }, { rootKeys: { root: pem(ED), x: 1 } }, { rootKeys: { root: '' } }, { enabled: true, url: 'https://m/i', rootKeys: { root: pem(ED), rootBackup: pem(X25519) } },
  ],
};

const probes: Array<{ key: string; value: unknown; error: string | null }> = [];
for (const def of registry) {
  const values = [...COMMON, def.defaultValue];
  for (const c of (def.check as { checks?: Array<{ value?: number }> }).checks ?? []) {
    if (typeof c.value === 'number') values.push(c.value - 1, c.value - 0.5, c.value, c.value + 0.5, c.value + 1);
  }
  for (const v of (def.check as { values?: string[] }).values ?? []) values.push(v, `${v}x`);
  for (const value of [...values, ...(KEY_PROBES[def.key] ?? [])]) probes.push({ key: def.key, value, error: setError(def.key, value) });
}

writeText('settings-registry.json', `${JSON.stringify({ categories: getCategories(), registry }, null, 2)}\n`);
// One probe per line: 5000+ entries stay reviewable in a diff.
writeText('fixtures/settings-validation.json', `[\n${probes.map((p) => JSON.stringify(p)).join(',\n')}\n]\n`);

// contract/fixtures/host-settings-validation.json: owner input of the host-bound
// settings routes run through the real Zod schemas (output, or the issues in
// Zod's order and key order), replayed by rust/crates/octipus-api/src/host_schema.rs.
const { executionEnvironmentSchema, executionEnvironmentsSchema } = await import('../../src/shared/execution-environment');
const { companionMaintenanceSchema } = await import('../../src/shared/companion-maintenance');
const U = '11111111-1111-4111-8111-111111111111';
const env = { id: 'e1', name: 'n', userId: U, backend: 'host', roots: ['/a'] };
const ENV_PROBES: unknown[] = [
  { id: 'conf-env' }, null, [], 5, 'x', {}, env,
  { id: 'x', name: '  ', userId: 'nope', backend: 'ssh', roots: ['rel', 'C:\\a'], extra: 1, credentials: [{ variable: 'PATH', secret: '', z: 1 }, { variable: 'A', secret: 'b' }, { variable: 'A', secret: 'b' }], authority: 'account', pipelineAutonomy: true, revision: 1.5, ssh: { host: '-', user: 'u', port: 0 } },
  { ...env, authority: 'account' }, { ...env, roots: [''] }, { ...env, roots: ['/a\n'] }, { ...env, roots: ['/a\tb'] }, { ...env, roots: ['c:\\x', 'C:x', 'C:/y'] },
  { ...env, credentials: [{ variable: 'path', secret: 's' }] }, { ...env, credentials: [{ variable: 'LD_X', secret: 's' }] }, { ...env, credentials: [{ variable: '', secret: 's' }] },
  { ...env, credentials: [{ variable: 'A' }] }, { ...env, credentials: [{ variable: 'A', secret: 's'.repeat(201) }] }, { ...env, credentials: 'x' }, { ...env, credentials: [5, null] },
  { ...env, credentials: [{ variable: 'A', secret: 's' }, { variable: 'A', secret: 't' }] }, { ...env, credentials: Array(51).fill({ variable: 'A', secret: 's' }) }, { ...env, credentials: Array(51).fill(5) },
  { ...env, roots: Array(51).fill('x') }, { ...env, roots: [] }, { ...env, roots: 'x' }, { ...env, name: ` ${'a'.repeat(121)} ` }, { ...env, name: '\u00a0 x \ufeff' }, { ...env, name: '\u0085x' }, { ...env, name: '' , authority: 'account' },
  { ...env, workspaceId: 5 }, { ...env, workspaceId: 'x' }, { ...env, workspaceId: null }, { ...env, workspaceId: 'AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA' }, { ...env, userId: '00000000-0000-0000-0000-000000000000' }, { ...env, userId: '11111111-1111-9111-8111-111111111111' },
  { ...env, ssh: null }, { ...env, ssh: {} }, { ...env, backend: 'ssh', ssh: { host: 'h', user: 'u', port: '22' } }, { ...env, backend: 'ssh', ssh: { host: 'h', user: 'u', port: 70000 } },
  { ...env, backend: 'ssh', ssh: { host: 'h', user: 'u', port: 2.5 } }, { ...env, backend: 'ssh', ssh: { host: 'h', user: 'u', x: 1 } }, { ...env, backend: 'ssh' }, { ...env, backend: 'ssh', ssh: { host: 'h.example', user: 'u_1' }, roots: ['/r'], authority: 'account', background: 'automatic', pipelineAutonomy: true },
  { ...env, backend: 'ssh', ssh: { host: 'h', user: 'u' }, authority: 'account', hostServices: true, hostIdentity: true, pipelineAutonomy: true, roots: ['C:/x'] },
  { ...env, backend: 'sandbox', authority: 'account' }, { ...env, hostIdentity: true, authority: 'account', pipelineAutonomy: true, background: 'automatic' },
  { ...env, revision: -1 }, { ...env, revision: 2 ** 60 }, { ...env, revision: -(2 ** 60) }, { ...env, revision: -1.5 }, { ...env, revision: '1' }, { ...env, revision: 7 },
  { ...env, enabled: 'yes' }, { ...env, id: 5 }, { ...env, id: '-x' }, { ...env, id: 'a'.repeat(81) }, { ...env, b: 1, a: 2 },
  { ...env, pathDirectories: ['rel', 5] }, { ...env, pathDirectories: Array(51).fill('/p') }, { ...env, installedPrograms: 'x', approval: 'x', background: 'x', authority: 'x' },
  { ...env, credentials: [{ variable: 'LD_X', secret: 's' }], authority: 'account' }, { ...env, roots: ['rel'], authority: 'account' }, { ...env, roots: [''], authority: 'account' },
  { ...env, enabled: false, isDefault: true, installedPrograms: 'all', network: true, allowDataTransfer: true, approval: 'automatic', background: 'deny', pathDirectories: ['/opt/bin'], credentials: [{ variable: 'GH_TOKEN', secret: 'gh' }] },
];
const LIST_PROBES: unknown[] = [
  {}, null, [], [env], [5, env, env], [env, env], Array(201).fill(5), [{ ...env, isDefault: true }, { ...env, id: 'e2', isDefault: true }],
  [{ ...env, isDefault: true, workspaceId: U }, { ...env, id: 'e2', isDefault: true }], [{ ...env, roots: ['rel'] }, { ...env, roots: ['rel'] }], [{ ...env, authority: 'account' }, env],
];
const COMPANION_PROBES: unknown[] = [
  {}, null, 'x', [], { enabled: false }, { enabled: true }, { enabled: true, roots: ['/x'] }, { enabled: true, userId: U, roots: [] }, { enabled: true, userId: U, roots: ['/a'], hostServices: true },
  { enabled: true, userId: 'x', roots: ['a'], q: 1 }, { roots: ['a'.repeat(2001)] }, { roots: ['/a'.repeat(1001)], interruptionPolicy: 'x', enabled: 1 }, { enabled: true, userId: U, roots: [], sshAgent: 1 },
  { enabled: false, userId: null }, { roots: Array(31).fill('/r') }, { userId: U, allowActivation: true, interruptionPolicy: 'interrupt', sshAgent: true },
];
const zodProbe = (schema: string, parse: { safeParse(v: unknown): { success: boolean; data?: unknown; error?: { issues: unknown[] } } }, value: unknown) => {
  const r = parse.safeParse(value);
  return r.success ? { schema, value, output: r.data } : { schema, value, issues: r.error?.issues };
};
const hostProbes = [
  ...ENV_PROBES.map((v) => zodProbe('environment', executionEnvironmentSchema, v)),
  ...LIST_PROBES.map((v) => zodProbe('environments', executionEnvironmentsSchema, v)),
  ...COMPANION_PROBES.map((v) => zodProbe('companion', companionMaintenanceSchema, v)),
];
writeText('fixtures/host-settings-validation.json', `[\n${hostProbes.map((p) => JSON.stringify(p)).join(',\n')}\n]\n`);
report('settings', { definitions: registry.length, probes: probes.length, handedToNode: registry.filter((d) => (d.check as { kind: string }).kind === 'node').length });
