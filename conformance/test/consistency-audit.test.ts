import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { test } from 'node:test';
import { httpOpsByTag } from '../src/coverage.ts';
import { NODE_REF } from '../src/node-reference.ts';

const root = resolve(import.meta.dirname, '../..');
const audit = readFileSync(resolve(root, 'docs/plans/rust-port-consistency.md'), 'utf8');
const table = audit.split('## 3. Per-tag table')[1].split('## 4.')[0];
const rows = table.split('\n').filter((line) => line.startsWith('| `')).map((line) => line.split('|').slice(1, -1).map((cell) => cell.trim()));
const contract = JSON.parse(readFileSync(resolve(root, 'contract/openapi.json'), 'utf8'));

test('consistency audit covers each contract tag exactly once with matching operation counts', () => {
  const tags = httpOpsByTag(contract);
  assert.equal(rows.length, 75);
  assert.equal(new Set(rows.map(([tag]) => tag)).size, rows.length);
  assert.deepEqual(rows.map(([tag]) => tag.slice(1, -1)).sort(), [...tags.keys()].sort());
  for (const [tag, count] of rows) assert.equal(Number(count), tags.get(tag.slice(1, -1))?.length, tag);
});

test('every audit row names side effects, verdict and resolvable file:line evidence', () => {
  for (const row of rows) {
    assert.equal(row.length, 8, row[0]);
    for (const cell of row) assert.ok(cell.length, row[0]);
    assert.match(row[6], /NATIVE-SAFE|MOVE-WITH-|NEEDS-NODE-SWITCH/, row[0]);
    const refs = [...row[7].matchAll(/([\w./-]+\.ts):(\d+)/g)];
    assert.ok(refs.length, `${row[0]} lacks file:line evidence`);
    for (const [, file, line] of refs) {
      const path = file.includes('/') || file === 'index.ts' ? `src/${file}` : `src/api/routes/${file}`;
      const lines = readFileSync(resolve(root, path), 'utf8').split('\n');
      assert.ok(Number(line) > 0 && Number(line) <= lines.length, `${path}:${line}`);
      assert.ok(lines[Number(line) - 1].trim(), `${path}:${line} points to a blank line`);
    }
  }
});

test('Phase 2 split verdicts and scheduler decision remain explicit', () => {
  const phase2 = audit.split('## 4.')[1].split('## 5.')[0];
  for (const group of ['settings', 'persona', 'notes', 'tasks + recurring-tasks', 'skills', 'knowledge read', 'audit', 'vault']) {
    assert.ok(phase2.includes(`| ${group} (`), group);
  }
  assert.match(phase2, /MOVE-WITH-4e\+3j/);
  assert.match(phase2, /Task writes: MOVE-WITH-3j/);
  assert.match(phase2, /reload-mounted/);
  assert.match(phase2, /telephony secret writes/);
  assert.match(audit, /\*\*Yes\.\*\* `OCTIPUS_BACKGROUND_WORKERS=off` disables the background consumers/);
  assert.match(audit, /merged locally as `68bab266` for item 45/);
  const plan = readFileSync(resolve(root, 'docs/plans/rust-port-plan.md'), 'utf8');
  assert.match(plan.split('## 8. Decisions')[1].split('## 9.')[0], /\*\*D8 Node background-workers switch: goes upstream\*\*/);
});

test('OAuth account changes that warm-invalidate the Node calendar cache keep their ops proxied until 4f-2', () => {
  const source = (path: string) => readFileSync(resolve(root, 'src', path), 'utf8').split('\n');
  const linesOf = (lines: string[], pattern: RegExp) => lines.flatMap((line, i) => (pattern.test(line) ? [i + 1] : []));
  const auth = rows.find(([tag]) => tag === '`auth`');
  assert.ok(auth);
  const evidence = auth[7];
  // The calendar keeps a per-process list and drops it only on this in-process event.
  const calendar = source('core/calendar/calendars.ts');
  const subscribers = linesOf(calendar, /onAccountsChanged\(/).filter((n) => !calendar[n - 1].includes('import'));
  assert.deepEqual(subscribers.map((n) => `core/calendar/calendars.ts:${n}`).filter((ref) => !evidence.includes(ref)), []);
  // Every publisher is cited, so a new one cannot slip in unaudited (the refused refresh is cited in §2.2).
  const oauth = source('security/oauth.ts');
  const publishers = linesOf(oauth, /^\s+(?:if \(.*\) )?accountsChanged\(/);
  assert.ok(publishers.length >= 4);
  for (const n of publishers) assert.ok(audit.includes(`:${n}`), `security/oauth.ts:${n} publishes accountsChanged but is not cited`);
  // Manager methods reaching a publisher, directly or through private helpers (a refused
  // refresh deletes the account), so a read that refreshes tokens is caught too.
  const starts = linesOf(oauth, /^ {2}(?:private )?async \w+\(/);
  const bodies = new Map(starts.map((n, i) => [/async (\w+)\(/.exec(oauth[n - 1])?.[1] ?? '', oauth.slice(n - 1, (starts[i + 1] ?? oauth.length) - 1).join('\n')]));
  const publishing = new Set([...bodies].filter(([, body]) => /\baccountsChanged\(/.test(body)).map(([name]) => name));
  for (let grown = true; grown; ) {
    grown = false;
    for (const [name, body] of bodies) {
      if (!publishing.has(name) && [...publishing].some((p) => body.includes(`this.${p}(`))) {
        publishing.add(name);
        grown = true;
      }
    }
  }
  for (const name of ['exchangeCode', 'setDefaultAccount', 'revokeToken', 'listAccounts', 'getValidToken']) assert.ok(publishing.has(name), name);
  assert.ok(!publishing.has('getConnectionStatus') && !publishing.has('generateAuthorizationUrl'));
  // Every route reaching a publisher is cited, and the verdict holds those ops back with the calendar.
  const routes = source('api/routes/oauth.ts');
  const publishingRoutes = linesOf(routes, new RegExp(`\\.(${[...publishing].join('|')})\\(`));
  assert.equal(publishingRoutes.length, 4);
  for (const n of publishingRoutes) assert.match(evidence, new RegExp(`oauth\\.ts:(\\d+, :)*${n}\\b`), `oauth.ts:${n}`);
  assert.match(auth[6], /OAuth callback, accounts read, set-default and disconnect: MOVE-WITH-4f-2/);
  assert.doesNotMatch(auth[6], /accounts reads?: NATIVE-SAFE|accounts reads? stay|status\/accounts/);
  assert.doesNotMatch(auth[6], /^NATIVE-SAFE/);
});

test('OAuth split names exact contract operations, including the side-effecting GET accounts read', () => {
  const routes = readFileSync(resolve(NODE_REF, 'src/api/routes/oauth.ts'), 'utf8');
  const auth = rows.find(([tag]) => tag === '`auth`');
  assert.ok(auth);
  const deferred = [
    ['get', '/:provider/callback', 'exchangeCode'],
    ['get', '/:provider/accounts', 'listAccounts'],
    ['post', '/:provider/accounts/default', 'setDefaultAccount'],
    ['post', '/:provider/disconnect', 'revokeToken'],
  ];
  const safe = [
    ['get', '/:provider/authorize', 'generateAuthorizationUrl'],
    ['get', '/:provider/status', 'getConnectionStatus'],
  ];
  // Check route-to-manager-to-contract wiring independently of line references.
  const handlers = [...routes.matchAll(/\.(get|post)\(\s*'([^']+)',([\s\S]*?)(?=\n  \)\s*(?:\n|;))/g)];
  assert.equal(handlers.length, deferred.length + safe.length);
  for (const [method, path, manager] of [...deferred, ...safe]) {
    const handler = handlers.find(([, verb, route]) => verb === method && route === path);
    assert.ok(handler, `${method} ${path}`);
    assert.ok(handler[3].includes(`.${manager}(`), manager);
    const operation = contract.paths[`/api/auth/oauth${path.replace(':provider', '{provider}')}`]?.[method];
    assert.ok(operation, `${method} ${path} missing in contract`);
    assert.deepEqual(operation.tags, ['auth']);
  }
  for (const [method, path] of deferred) {
    assert.ok(auth[3].includes(`${method.toUpperCase()} /auth/oauth${path}`), `${method} ${path} omitted from side effects`);
  }
  assert.match(auth[6], /OAuth authorize and status: NATIVE-SAFE/);
  assert.match(auth[6], /OAuth callback, accounts read, set-default and disconnect: MOVE-WITH-4f-2/);
});
