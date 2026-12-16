/**
 * Node side of tests/manifest_parity.rs: runs `parseManifest`
 * (src/plugins/packages/manifest.ts) on every case below and prints one JSON
 * array `{ case, input, problems | data }` (`problems`: the ManifestError's
 * list, `data`: the parsed manifest).
 *
 *   manifest-peer.ts
 *
 * The cases are the fixtures of src/plugins/packages/fixtures, the cases of
 * src/plugins/packages/manifest*.test.ts and a sweep over every field with a
 * wrong type, a bad value and an unknown key. Inputs go through JSON first,
 * so they are what the Rust side reads.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { ManifestError, parseManifest } from '@/plugins/packages/manifest';

const ROOT = join(process.cwd(), 'src/plugins/packages/fixtures');
const read = (dir: string) => JSON.parse(readFileSync(join(ROOT, dir, 'octipus-plugin.json'), 'utf8')) as Record<string, unknown>;
const ECHO = read('echo-plugin');
const CONTRIB = read('contrib-plugin');
const DASH = read('dash-plugin');
const HOST = read('host-plugin');
const INPROC = read('inproc-plugin');
const ROLE = read('role-plugin');
const LEGACY = JSON.parse(readFileSync(join(process.cwd(), 'tests/fixtures/legacy-plugin/plugin.json'), 'utf8'));
const READER = JSON.parse(readFileSync(join(process.cwd(), 'plugins/reader/octipus-plugin.json'), 'utf8'));
const RESEARCH = JSON.parse(readFileSync(join(process.cwd(), 'plugins/research/octipus-plugin.json'), 'utf8'));

const cases: Array<[string, unknown]> = [];
const add = (name: string, value: unknown) => cases.push([name, value]);
const without = (o: Record<string, unknown>, ...keys: string[]) => Object.fromEntries(Object.entries(o).filter(([k]) => !keys.includes(k)));

for (const [n, m] of Object.entries({ ECHO, CONTRIB, DASH, HOST, INPROC, ROLE, LEGACY, READER, RESEARCH })) add(`fixture ${n}`, m);

// Not an object at all.
for (const v of [null, 1, 'x', [], true]) add(`top ${JSON.stringify(v)}`, v);
add('empty object', {});

// manifest.test.ts
const dash = (tool: string, extra: Record<string, unknown> = {}) => ({ ...ECHO, dashboards: [{ id: 'main', title: 'Main', widgets: [{ id: 'a', type: 'stat', title: 'A', tool }] }], ...extra });
add('dash echo', dash('echo'));
add('dash external', dash('send_letter'));
add('dash nope', dash('nope'));
add('dash twice', { ...ECHO, dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo' }, { id: 'a', type: 'text', title: 'B', tool: 'echo' }] }] });
add('dash html', dash('echo', { dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'html', title: 'A', tool: 'echo' }] }] }));
add('dash refresh', dash('echo', { dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo', refreshSeconds: 5 }] }] }));
for (const input of [{ q: 'open‮closed' }, { 'q​': 'x' }, { nested: ['a\u0007'] }]) {
  add(`dash input ${JSON.stringify(input)}`, dash('echo', { dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo', input }] }] }));
}
add('dash empty', { ...ECHO, dashboards: [] });
add('dash no widgets', { ...ECHO, dashboards: [{ id: 'm', title: 'M', widgets: [] }] });
add('dash twice ids', { ...ECHO, dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo' }] }, { id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo' }] }] });
add('dash width 4 icon', { ...ECHO, dashboards: [{ id: 'M', title: ' ', icon: 'Bad', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo', width: 4, extra: 1 }] }] });
add('dash in-process', { ...INPROC, dashboards: [{ id: 'm', title: 'M', widgets: [{ id: 'a', type: 'stat', title: 'A', tool: 'echo' }] }] });
const mail = (effect: string) => ({ ...ECHO, host: ['mail:read', 'mail:send'], tools: { send_it: { description: 'Sends', effect } } });
add('mail write', mail('write'));
add('mail external', mail('external'));
add('mail scopes', { ...ECHO, host: ['mail:read', 'mail:draft', 'calendar:read', 'calendar:write'] });
add('all at once', { ...ECHO, name: 'Bad Name', version: 'one', tools: { 'bad tool!': { effect: 'delete' } }, network: ['not a host'] });
add('extra key', { ...ECHO, extra: 1 });
add('two extra keys', { ...ECHO, extra: 1, more: 'x' });
add('reserved', { ...ECHO, name: 'octipus' });
add('empty tools', { ...ECHO, tools: {} });
add('secret twice', { ...ECHO, secrets: [{ key: 'A', label: 'a' }, { key: 'A', label: 'b' }] });
add('secret collides', { ...ECHO, secrets: [{ key: 'OCTIPUS_SETTING_REGION', label: 'x' }] });
for (const v of ['1.0.0', '1.3.0', '1.4.0', '1.9.0', '2.0.0', '0.1.0']) add(`apiVersion ${v}`, { ...ECHO, apiVersion: v });
add('sig in args', { ...ECHO, server: { command: 'node', args: ['octipus-plugin.sig'] } });
add('sig command', { ...ECHO, server: { command: './OCTIPUS-PLUGIN.SIG' } });
const IN_PROCESS = { name: 'auditlog', version: '1.0.0', apiVersion: '1.0.0', title: 'Audit log', description: 'Hooks every tool call', runtime: 'in-process', entry: 'index.mjs' };
add('in-process', IN_PROCESS);
add('runtime package', { ...ECHO, runtime: 'package' });
add('in-process dist', { ...IN_PROCESS, entry: 'dist/plugin.mjs' });
add('in-process as wasm', { ...IN_PROCESS, runtime: 'wasm' });
add('package bare', without(ECHO, 'server', 'tools'));
add('package with entry', { ...ECHO, entry: 'index.mjs' });
add('in-process everything', { ...without(IN_PROCESS, 'entry'), server: ECHO.server, tools: ECHO.tools, network: ['api.example.com'], maxProtection: 2, settings: ECHO.settings, secrets: ECHO.secrets });
for (const entry of ['/etc/passwd.js', 'index.ts', 'dist/plugin.cjs', '../x.ts', 'a/../../x.ts', './index.ts', 'index.json', 'octipus-plugin.sig', 'a\\b.ts', '', 'a/./b.js', 'x'.repeat(301) + '.js']) {
  add(`in-process entry ${JSON.stringify(entry)}`, { ...IN_PROCESS, entry });
}
add('in-process dashed name', { ...IN_PROCESS, name: 'audit-log' });
const WASM = { ...without(ECHO, 'server'), name: 'echo-wasm', runtime: 'wasm', entry: 'echo.wasm' };
add('wasm', { ...WASM, network: ['api.example.com'] });
add('wasm server', { ...WASM, server: ECHO.server });
add('wasm no entry', without(WASM, 'entry'));
add('wasm mjs', { ...WASM, entry: 'dist/plugin.mjs' });
add('wasm no tools', without(WASM, 'tools'));
add('in-process wasm entry', { ...IN_PROCESS, entry: 'plugin.wasm' });
add('runtime bogus', { ...ECHO, runtime: 'docker' });

// manifest-contributions.test.ts and around it.
add('contrib unknown tools', { ...CONTRIB, commands: [{ name: 'greet', tool: 'nope', description: 'x' }], schedules: [{ id: 's', cron: '* * * * *', tool: 'nope2' }], events: [{ on: 'chat.response', tool: 'nope3' }], context: { tool: 'nope4' } });
add('contrib write context', { ...CONTRIB, context: { tool: 'record' } });
add('contrib twice', { ...CONTRIB, commands: [{ name: 'a', tool: 'hello', description: 'x' }, { name: 'a', tool: 'hello', description: 'y' }], schedules: [{ id: 's', cron: '* * * * *', tool: 'hello' }, { id: 's', cron: '61 * * * *', tool: 'hello' }], events: [{ on: 'chat.response', tool: 'hello' }, { on: 'chat.response', tool: 'hello' }] });
add('contrib bad event', { ...CONTRIB, events: [{ on: 'permission.request', tool: 'hello' }] });
add('contrib bad command', { ...CONTRIB, commands: [{ name: 'Greet!', tool: 'hello', description: 'x' }] });
for (const file of ['../escape.md', '/etc/passwd.md', 'prompt.txt', 'a/./b.md', '.hidden.md', 'a\\b.md']) add(`contrib prompt ${file}`, { ...CONTRIB, prompt: { file } });
add('contrib prompt sig', { ...CONTRIB, prompt: { file: 'OCTIPUS-PLUGIN.SIG' } });
add('contrib prompt manifest', { ...CONTRIB, prompt: { file: 'octipus-plugin.json' } });
add('contrib prompt roles empty', { ...CONTRIB, prompt: { file: 'docs/agent.md', roles: [] } });
add('contrib prompt ok', { ...CONTRIB, prompt: { file: 'docs/agent.md' } });
add('contrib big input', { ...CONTRIB, schedules: [{ id: 'big', cron: '* * * * *', tool: 'hello', input: { text: 'x'.repeat(5000) } }] });
for (const cron of ['* * * *', '*/0 * * * *', '0 0 32 * *', '0 0 * 13 *', '0 0 * * 8', '5-1 * * * *', 'a * * * *', '0,61 * * * *', '* * * * * *', '1-5/2 0 * * 7']) {
  add(`cron ${cron}`, { ...CONTRIB, schedules: [{ id: 'c', cron, tool: 'hello' }] });
}
add('contrib in-process', { ...IN_PROCESS, commands: [{ name: 'a', tool: 'x', description: 'y' }] });
add('roles old api', { ...ROLE, apiVersion: '1.2.0' });
add('roles builtin', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], id: 'general' }] });
add('roles reserved', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], id: 'admin' }] });
add('roles lane name', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], id: 'everyday' }] });
add('roles twice', { ...ROLE, roles: [(ROLE.roles as object[])[0], (ROLE.roles as object[])[0]] });
add('roles core not held', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], coreTools: ['shell', 'notes'] }] });
add('roles sig prompt', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], prompt: 'octipus-plugin.sig' }] });
add('roles bad fields', { ...ROLE, roles: [{ ...(ROLE.roles as object[])[0], id: 'X', description: 'two\nlines', tools: [], lane: '', limits: { maxTokens: 5, maxWallClockMs: 1, other: 1 } }] });
add('roles empty', { ...ROLE, roles: [] });

// manifest-model.test.ts
const TRUSTED = { ...HOST, host: ['notes:write', 'model:complete'], model: { trustedInput: true, reason: 'Prompts are built from the user\'s own notes only' } };
add('model trusted', TRUSTED);
add('model false', { ...TRUSTED, model: { trustedInput: false } });
add('model no complete', { ...TRUSTED, host: ['notes:write'] });
add('model no host', without(TRUSTED, 'host'));
add('model web', { ...TRUSTED, host: ['web:read', 'model:complete'] });
add('model no reason', { ...TRUSTED, model: { trustedInput: true } });
add('model blank reason', { ...TRUSTED, model: { trustedInput: true, reason: '   ' } });
add('model long reason', { ...TRUSTED, model: { trustedInput: true, reason: 'x'.repeat(301) } });
add('model 300 reason', { ...TRUSTED, model: { trustedInput: true, reason: 'x'.repeat(300) } });
add('model in-process', { ...IN_PROCESS, model: { trustedInput: true, reason: 'x' } });
add('model extra', { ...TRUSTED, model: { ...TRUSTED.model, cliTools: true } });

// manifest-ui-host.test.ts
const page = (over: Record<string, unknown> = {}) => ({ path: 'dashboard', title: 'Dashboard', entry: 'index.html', ...over });
add('ui none', without(HOST, 'ui'));
for (const entry of ['../x.html', '/abs.html', 'a\\b.html', '.hidden.html', 'a//b.html', 'a/./b.html', 'app.js', 'INDEX.HTM']) add(`ui entry ${entry}`, { ...HOST, ui: { pages: [page({ entry })] } });
add('ui dir up', { ...HOST, ui: { dir: '../x', pages: [page()] } });
add('ui dir ok', { ...HOST, ui: { dir: 'web/dist', pages: [page()] } });
add('ui bad path', { ...HOST, ui: { pages: [page({ path: 'Bad Path' })] } });
add('ui up path', { ...HOST, ui: { pages: [page({ path: '../up' })] } });
add('ui bad icon', { ...HOST, ui: { pages: [page({ icon: 'Not An Icon' })] } });
add('ui twice', { ...HOST, ui: { pages: [page(), page()] } });
add('ui empty', { ...HOST, ui: { pages: [] } });
add('ui extra', { ...HOST, ui: { pages: [page({ extra: 1 })] } });
add('ui many', { ...HOST, ui: { pages: Array.from({ length: 21 }, (_, i) => page({ path: `p${i}` })) } });
add('ui in-process', { ...IN_PROCESS, ui: { pages: [page()] } });
add('host unknown', { ...HOST, host: ['notes:read', 'admin:all'] });
add('host twice', { ...HOST, host: ['notes:read', 'notes:read'] });
add('host empty', { ...HOST, host: [] });
add('host in-process', { ...IN_PROCESS, host: ['notes:read'] });

// store
add('store without scope', { ...ECHO, store: {} });
add('store scope without store', { ...ECHO, host: ['store:read', 'store:write'] });
add('store ok', { ...ECHO, host: ['store:write'], store: { quotaBytes: 4096 } });
for (const q of [1.5, 10, 30 * 1024 * 1024, '5']) add(`store quota ${q}`, { ...ECHO, host: ['store:read'], store: { quotaBytes: q } });
add('store extra', { ...ECHO, host: ['store:read'], store: { other: 1 } });

// setup
const SETUP = { ...ECHO, apiVersion: '1.2.0', tools: { ...(ECHO.tools as object), check: { effect: 'read' } }, settings: [...(ECHO.settings as object[]), { key: 'folder', label: 'Folder', type: 'text' }, { key: 'flag', label: 'Flag', type: 'boolean' }] };
add('setup ok', { ...SETUP, setup: { defaults: { region: 'eu', flag: true }, resources: [{ setting: 'folder', kind: 'folder' }], check: { tool: 'check', input: { a: 1 } } } });
add('setup old api', { ...SETUP, apiVersion: '1.1.0', setup: {} });
add('setup bad resource', { ...SETUP, setup: { resources: [{ setting: 'flag', kind: 'folder' }, { setting: 'nope', kind: 'environment' }, { setting: 'folder', kind: 'folder', presets: [{ label: 'x', paths: ['/a'] }] }, { setting: 'folder', kind: 'folder' }] } });
add('setup protection default', { ...SETUP, setup: { defaults: { region: 'eu' }, resources: [{ setting: 'region', kind: 'protection' }] } });
add('setup unknown default', { ...SETUP, setup: { defaults: { nope: 'x' } } });
add('setup bad default', { ...SETUP, setup: { defaults: { region: 'mars' } } });
add('setup write check', { ...SETUP, setup: { check: { tool: 'send_letter' } } });
add('setup shapes', { ...SETUP, setup: { defaults: { region: {} }, resources: [{ setting: 'Folder', kind: 'disk', extra: 1 }], check: { tool: 'bad tool', input: { x: 'y'.repeat(5000) } }, other: 1 } });
add('setup presets', { ...SETUP, setup: { resources: [{ setting: 'folder', kind: 'http-grants', presets: [{ label: '', paths: ['//x', 'rel'] }] }] } });

// companions
const COMP = { id: 'agent', title: 'Agent', description: 'Runs beside it', optional: true, runsOn: 'your laptop', platforms: ['linux'], requirements: ['Python 3'], dataAccess: ['your files'], privileges: 'none', installation: 'manual', bundle: 'companions/agent.tar.gz', guide: 'companions/agent.md' };
add('companions old api', { ...ECHO, companions: [COMP] });
add('companions ok', { ...ECHO, apiVersion: '1.1.0', companions: [COMP] });
add('companions bad', { ...ECHO, apiVersion: '1.1.0', companions: [{ ...COMP, id: 'X', title: 'a\nb', platforms: ['bsd'], requirements: [], installation: 'auto', bundle: '../x.zip', guide: 'g.txt' }] });
add('companions dup', { ...ECHO, apiVersion: '1.1.0', companions: [COMP, COMP] });
add('companions empty', { ...ECHO, apiVersion: '1.1.0', companions: [] });

// Every top-level field with a wrong type, then a bad value.
const TYPES: unknown[] = [null, 7, 'text', true, [], {}];
for (const key of ['name', 'version', 'apiVersion', 'title', 'description', 'publisher', 'homepage', 'runtime', 'entry', 'server', 'tools', 'network', 'maxProtection', 'settings', 'setup', 'secrets', 'commands', 'schedules', 'events', 'prompt', 'context', 'roles', 'ui', 'host', 'model', 'store', 'dashboards', 'companions']) {
  for (const v of TYPES) add(`type ${key} ${JSON.stringify(v)}`, { ...ECHO, [key]: v });
  add(`missing ${key}`, without(ECHO, key));
}
for (const [k, v] of [['title', '  '], ['title', 'x'.repeat(101)], ['title', '  padded  '], ['description', ''], ['description', 'x'.repeat(1001)], ['publisher', 'x'.repeat(201)], ['publisher', ' p '], ['homepage', 'not a url'], ['homepage', 'https://example.com/x'], ['homepage', ' https://example.com '], ['homepage', 'mailto:a@b.c'], ['name', 'a'], ['name', 'mcp'], ['name', 'x'.repeat(51)], ['version', '1.0'], ['version', '1.0.0-beta.1'], ['maxProtection', 5], ['maxProtection', 1.5], ['network', ['api.example.com:99999']], ['network', ['*.example.com', 'API.Example.COM:8443', 'localhost']], ['network', Array.from({ length: 51 }, (_, i) => `h${i}.example.com`)]] as Array<[string, unknown]>) {
  add(`value ${k} ${JSON.stringify(v).slice(0, 40)}`, { ...ECHO, [k]: v });
}
add('server shapes', { ...ECHO, server: { command: ' ', args: [1], requestTimeoutMs: 999, extra: true } });
add('server timeout float', { ...ECHO, server: { command: 'node', requestTimeoutMs: 1000.5 } });
add('server timeout big', { ...ECHO, server: { command: 'node', requestTimeoutMs: 600_001 } });
add('tools shapes', { ...ECHO, tools: { a: { effect: 'read', description: 'x'.repeat(501), extra: 1 }, b: 'read', c: { effect: 'delete' }, ['x'.repeat(65)]: { effect: 'read' } } });
add('tools 201', { ...ECHO, tools: Object.fromEntries(Array.from({ length: 201 }, (_, i) => [`t${i}`, { effect: 'read' }])) });
add('settings shapes', { ...ECHO, settings: [{ key: 'Bad', label: '', type: 'color' }, { key: 'a', label: 'A', type: 'select' }, { key: 'b', label: 'B', type: 'text', options: ['x'] }, { key: 'c', label: 'C', type: 'select', options: ['x', 'x'] }, { key: 'a', label: 'A2', type: 'text', extra: 1 }] });
add('settings not objects', { ...ECHO, settings: ['x', 1] });
add('secrets shapes', { ...ECHO, secrets: [{ key: 'lower', label: ' ', help: 'x'.repeat(501), required: 'yes' }, 'x'] });
add('commands shapes', { ...CONTRIB, commands: [{ name: 'g', tool: 'bad tool', description: '', input: [], extra: 1 }, 7] });
add('schedules shapes', { ...CONTRIB, schedules: [{ id: 'S', cron: 'short', tool: '', input: 'x' }] });
add('events shapes', { ...CONTRIB, events: [{ on: 7, tool: 'hello', extra: 1 }] });
add('prompt shapes', { ...CONTRIB, prompt: { file: 7, roles: ['Bad Role'], extra: 1 } });
add('context shapes', { ...CONTRIB, context: { roles: [] } });

const out = cases.map(([name, raw]) => {
  const input = JSON.parse(JSON.stringify(raw ?? null)) as unknown;
  try {
    return { case: name, input, data: JSON.parse(JSON.stringify(parseManifest(input))) };
  } catch (err) {
    if (err instanceof ManifestError) return { case: name, input, problems: err.problems };
    return { case: name, input, thrown: String(err) };
  }
});
process.stdout.write(`${JSON.stringify(out)}\n`, () => process.exit(0));
