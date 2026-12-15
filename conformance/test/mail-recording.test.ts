import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { describe, it } from 'node:test';
import { computeCoverage, groupCoverage, httpOpsByTag, nativeGateFailures, type Observed } from '../src/coverage.ts';
import { diff } from '../src/compare.ts';

type Row = Record<string, unknown>;
interface Http { method: string; path: string; status: number; request?: unknown; response: Row | Row[] | string }
interface Recording {
  scenario: string;
  crash: unknown;
  unmatched: unknown[];
  tests: { name: string; passed: boolean; error: unknown }[];
  http: Http[];
  ws: unknown[];
  db: Record<string, { count: number; rows?: Row[] }>;
}
const GROUPS = { email: 41, mail: 17, calendar: 9, contacts: 5 } as const;
const read = (file: string): unknown => JSON.parse(readFileSync(new URL(file, import.meta.url), 'utf8'));
const recording = (): Recording => read('../baseline/49-mail-recording.json') as Recording;
const contract = () => read('../../contract/openapi.json') as Parameters<typeof computeCoverage>[0];
const observed = (http: Http[]): Observed => ({
  http: http.map((h) => ({ method: h.method, path: h.path.split('?')[0] })),
  wsOut: new Set(), wsIn: new Set(), covers: new Set(),
});
const coverage = (http: Http[]) => computeCoverage(contract(), {}, {}, observed(http));
const gate = (http: Http[]) => nativeGateFailures(contract(), {}, coverage(http), { groups: Object.keys(GROUPS), routes: [] });
const body = (h: Http | undefined): Row => {
  assert.ok(h);
  return h.response as Row;
};
/** Every exchange for one method and path (query kept), optionally narrowed by its request body. */
const all = (b: Recording, method: string, path: string, request: (r: Row) => boolean = () => true) =>
  b.http.filter((h) => h.method === method && h.path === path && request((h.request ?? {}) as Row));
const one = (b: Recording, method: string, path: string, request?: (r: Row) => boolean): Http => {
  const found = all(b, method, path, request);
  assert.equal(found.length, 1, `${method} ${path}: ${found.length} matches`);
  return found[0];
};
const statuses = (hs: Http[]) => hs.map((h) => h.status);

describe('mail record-only evidence', () => {
  it('covers all 72 operations of the four groups with no scenario failures, all but contacts still proxied', () => {
    const b = recording();
    assert.equal(b.scenario, 'mail-recording');
    assert.equal(b.crash, null);
    assert.deepEqual(b.unmatched, []);
    assert.deepEqual(b.ws, []);
    assert.equal(b.tests.length, 307);
    assert.deepEqual(b.tests.filter((t) => !t.passed || t.error !== null), []);
    const groups = groupCoverage(contract(), coverage(b.http));
    for (const [group, total] of Object.entries(GROUPS)) assert.deepEqual(groups[group], { total, covered: total }, group);
    assert.deepEqual(gate(b.http), []);
    const native = read('../../rust/crates/octipus-api/native-routes.json') as { groups: string[]; routes: { group: string | null }[] };
    // contacts went native in e90fc75b (personal scope); email, mail and calendar stay with Node.
    for (const group of Object.keys(GROUPS)) {
      const isNative = group === 'contacts';
      assert.equal(native.groups.includes(group), isNative, group);
      assert.equal(native.routes.some((r) => r.group === group), isNative, group);
    }
  });

  it('fails the prospective group gate for every individually missing operation', () => {
    const b = recording();
    const byTag = httpOpsByTag(contract());
    const matches = b.http.map((h) => new Set(coverage([h]).http.coveredItems));
    for (const [group, total] of Object.entries(GROUPS)) {
      const operations = byTag.get(group) ?? [];
      assert.equal(operations.length, total, group);
      for (const operation of operations) {
        const failures = gate(b.http.filter((_, i) => !matches[i].has(operation)));
        assert.deepEqual(failures.filter((f) => f.includes('uncovered ')).length, 1, operation);
        assert.ok(failures.some((f) => f.endsWith('uncovered ' + operation)), operation);
      }
    }
    assert.equal(gate(b.http.map((h) => ({ ...h, method: 'OPTIONS' }))).length, 72);
  });

  it('refuses every operation anonymously, and each refusal alone covers all 72', () => {
    const b = recording();
    const anonymous = b.tests.filter((t) => t.name.startsWith('anonymous: '));
    assert.equal(anonymous.length, 72);
    // Three module switches come first, then the anonymous sweep in ALL_OPS order.
    const sweep = b.http.slice(3, 75);
    assert.ok(sweep.every((h) => h.status === 401 && body(h).error === 'Authentication required'));
    const groups = groupCoverage(contract(), coverage(sweep));
    for (const [group, total] of Object.entries(GROUPS)) assert.deepEqual(groups[group], { total, covered: total }, group);
    assert.equal(b.http.filter((h) => h.status === 401).length, 72);
  });

  it('records the actual happy paths: contacts, calendar preferences, account, message, task, label', () => {
    const b = recording();
    const org = body(one(b, 'POST', '/api/contacts', (r) => r.kind === 'organization'));
    assert.deepEqual([org.name, org.tags], ['Acme GmbH', ['client']]);
    const person = body(one(b, 'POST', '/api/contacts', (r) => typeof r.name === 'string' && r.name.includes('Ada')));
    assert.deepEqual([person.name, person.email, person.phone, person.organizationId], ['Ada Lovelace', 'ada@example.com', null, org.id]);
    const patched = body(one(b, 'PATCH', `/api/contacts/${person.id}`, (r) => r.phone === '+49 69 1'));
    assert.deepEqual([patched.email, patched.address, patched.tags, patched.organizationId], [null, null, [], null]);
    assert.deepEqual(statuses(all(b, 'DELETE', `/api/contacts/${person.id}`)).filter((s) => s !== 401), [404, 200, 404]);
    assert.deepEqual(b.db.contacts.rows?.map((r) => r.name).sort(), ['Acme GmbH', 'Bob contact', 'Space contact']);

    const calendars = all(b, 'GET', '/api/calendar/calendars').filter((h) => h.status === 200).map((h) => body(h).preferences);
    assert.deepEqual(calendars.at(-1), { hideDeclined: true, visible: ['google:primary'] });

    const account = body(one(b, 'POST', '/api/mail/accounts', (r) => r.label === 'Conformance'));
    assert.equal(account.displayName, 'Conf  Mail');
    assert.deepEqual(account.passwordSet, { incoming: true, outgoing: false });
    assert.ok(b.http.every((h) => !JSON.stringify(h.response).includes('imap-secret')), 'a stored password leaked into a response');
    assert.deepEqual(body(all(b, 'POST', `/api/mail/accounts/${account.id}/test`).find((h) => h.status === 200)), { incoming: 'No password is stored', outgoing: 'No password is stored' });

    const message = body(all(b, 'GET', '/api/mail/messages/<uuid:14>').find((h) => h.status === 200));
    assert.deepEqual(message.attachments, [{ contentType: 'text/plain', filename: 'figures.txt', index: 0, size: 5 }]);
    assert.equal(all(b, 'GET', '/api/mail/messages/<uuid:14>/attachments/0').find((h) => h.status === 200)?.response, 'Q1 42');
    assert.equal(body(one(b, 'PATCH', '/api/mail/messages/<uuid:14>', (r) => r.unread === false)).unread, false);
    assert.equal(body(all(b, 'GET', '/api/mail/client/messages/<uuid:14>').find((h) => h.status === 200)).body, 'Please review the attached figures before Friday.');
    assert.deepEqual(body(one(b, 'POST', '/api/mail/client/messages/batch', (r) => r.action === 'unread')), { done: ['<uuid:14>'], failed: ['<uuid:1>'] });
    assert.equal((body(all(b, 'POST', '/api/email/imap/message/<uuid:14>/task').find((h) => h.status === 200)).task as Row).title, 'Quarterly figures');
    assert.deepEqual(body(one(b, 'PUT', '/api/email/imap/triage/label/<uuid:14>', (r) => r.category === 'work')), { ok: true });

    const draft = body(one(b, 'POST', '/api/mail/drafts', (r) => r.subject === 'Figures\r\nBcc: x'));
    assert.equal(draft.subject, 'Figures Bcc: x');
    assert.deepEqual(draft.to, [{ address: 'ada@example.com', name: 'Ada' }, { address: 'bob@example.com' }]);
    const reply = body(one(b, 'POST', '/api/mail/drafts', (r) => r.all === true));
    assert.deepEqual([reply.subject, reply.inReplyTo, reply.to], ['Re: Quarterly figures', '<conf-1@example.com>', [{ address: 'ada@example.com', name: 'Ada' }]]);
    assert.equal(b.db.mail_accounts.count, 1);
    assert.equal(b.db.mail_accounts.rows?.[0].address, 'team@example.com');
    // Claimed by Node's cron mail sweep inside this recording (awaitMailSweep), so no later recording sees it change (29fc6113).
    const team = b.db.mail_accounts.rows?.[0] ?? {};
    assert.deepEqual([team.failures, team.last_error, team.last_sync_at], [1, 'No password is stored for this mailbox', '<time>']);
    const sha = (file: string) => ((read(file) as Recording).db.mail_accounts as { sha?: string }).sha;
    for (const later of ['50-spaces-recording', '55-settings-leftovers', '56-artifact-engines']) {
      assert.equal(sha(`../baseline/${later}.json`), sha('../baseline/49-mail-recording.json'), later);
    }
  });

  it('hides another user\'s contacts, mailboxes, messages and drafts, and refuses a foreign space', () => {
    const b = recording();
    const bob = b.tests.filter((t) => t.name.startsWith('bob: '));
    assert.ok(bob.length >= 25);
    for (const [method, path] of [
      ['GET', '/api/contacts/<uuid:5>'], ['PATCH', '/api/contacts/<uuid:5>'],
      ['PATCH', '/api/mail/accounts/<uuid:12>'], ['DELETE', '/api/mail/accounts/<uuid:12>'],
      ['POST', '/api/mail/accounts/<uuid:12>/test'], ['POST', '/api/mail/accounts/<uuid:12>/sync'],
      ['GET', '/api/mail/messages/<uuid:14>'], ['PATCH', '/api/mail/messages/<uuid:14>'], ['GET', '/api/mail/messages/<uuid:14>/attachments/0'],
      ['GET', '/api/mail/client/messages/<uuid:14>'], ['POST', '/api/email/imap/message/<uuid:14>/task'],
      ['PATCH', '/api/mail/drafts/<uuid:16>'], ['POST', '/api/mail/drafts/<uuid:16>/send'], ['DELETE', '/api/mail/drafts/<uuid:16>'],
    ]) assert.ok(statuses(all(b, method, path)).includes(404), `${method} ${path}`);
    for (const op of ['summarize', 'reply-options', 'draft']) {
      assert.deepEqual(statuses(all(b, 'POST', `/api/email/imap/message/<uuid:14>/${op}`, (r) => r.instruction === undefined)), [404], op);
    }
    assert.deepEqual(body(one(b, 'POST', '/api/mail/client/messages/batch', (r) => r.action === 'read' && JSON.stringify(r.ids) === '["<uuid:14>"]')), { done: [], failed: ['<uuid:14>'] });
    assert.deepEqual(statuses(all(b, 'POST', '/api/mail/drafts', (r) => r.replyTo === '<uuid:14>' && r.all === undefined)), [404]);
    const local = one(b, 'POST', '/api/mail/accounts', (r) => r.address === 'bob@example.com');
    assert.deepEqual([local.status, body(local).error], [400, '127.0.0.1 is on the local network; only an admin can set up a mailbox there']);
    const denied = b.http.filter((h) => h.status === 404 && (h.response as Row)?.code === 'workspace_denied');
    assert.deepEqual(denied.map((h) => `${h.method} ${h.path}`).sort(), ['GET /api/contacts', 'GET /api/mail/accounts', 'POST /api/contacts']);
  });

  it('pins the validation boundaries', () => {
    const b = recording();
    const status = (method: string, path: string, request: (r: Row) => boolean) => one(b, method, path, request).status;
    assert.equal(status('POST', '/api/contacts', (r) => Array.isArray(r.tags) && r.tags.length === 21), 422);
    assert.equal(status('POST', '/api/contacts', (r) => r.kind === 'robot'), 422);
    assert.equal(status('POST', '/api/calendar/freebusy', (r) => Array.isArray(r.attendees) && r.attendees.length === 21), 422);
    // Timestamps are normalised to <ts>: the too-long range is the one empty-guest call past the anonymous sweep.
    assert.deepEqual(statuses(all(b, 'POST', '/api/calendar/freebusy', (r) => Array.isArray(r.attendees) && r.attendees.length === 0)), [401, 400]);
    assert.equal(status('POST', '/api/calendar/events', (r) => r.reminderMinutes === 40321), 422);
    assert.equal(status('POST', '/api/calendar/events', (r) => r.confirm === false), 409);
    assert.deepEqual(statuses(all(b, 'GET', '/api/calendar/events?from=<ts>&to=<ts>')).sort(), [200, 400, 400, 401]);
    assert.equal(one(b, 'GET', '/api/calendar/events?from=x&to=y').status, 400);
    assert.equal(one(b, 'GET', '/api/calendar/calendars?fresh=always').status, 422);
    assert.equal(one(b, 'GET', '/api/mail/messages/<uuid:14>/attachments/x').status, 422);
    assert.equal(one(b, 'GET', '/api/mail/messages/<uuid:14>/attachments/7').status, 404);
    assert.equal(status('POST', '/api/email/imap/message/<uuid:14>/draft', (r) => r.instruction === 'x'.repeat(501)), 422);
    assert.equal(one(b, 'PUT', `/api/email/imap/triage/label/${'x'.repeat(65)}`).status, 422);
    assert.equal(status('PUT', '/api/email/imap/triage/label/<uuid:14>', (r) => r.category === 'no-such'), 400);
    assert.equal(status('POST', '/api/email/triage/backlog', (r) => r.limit === 0), 422);
    assert.equal(status('POST', '/api/email/triage/run', (r) => r.newest === 0), 422);
    assert.equal(status('POST', '/api/email/send', (r) => r.confirm === 'true'), 422);
    assert.equal(status('POST', '/api/email/send', (r) => r.body === 'b' && r.confirm === undefined), 409);
    assert.equal(status('POST', '/api/mail/accounts', (r) => r.defaultProtectionLevel === 5), 422);
    assert.equal(status('POST', '/api/mail/accounts', (r) => r.address === 'not-an-address'), 400);
    assert.equal(status('POST', '/api/mail/drafts', (r) => r.to === 42), 422);
    const badAddress = one(b, 'POST', '/api/mail/drafts', (r) => r.to === 'not an address');
    assert.deepEqual([badAddress.status, body(badAddress).error], [400, 'Not an email address: not an address']);
  });

  it('refuses a stale draft revision and records the 502 send refusal, never a successful send', () => {
    const b = recording();
    const sends = all(b, 'POST', '/api/mail/drafts/<uuid:16>/send');
    const by = (match: (r: Row) => boolean) => sends.filter((h) => h.status !== 404 && match((h.request ?? {}) as Row));
    assert.deepEqual(by((r) => r.confirm === false).map((h) => [h.status, body(h).error]), [[400, 'Sending needs confirm: true']]);
    assert.deepEqual(by((r) => r.expectedRevision === '<hex>').map((h) => [h.status, body(h).error]),
      [[400, 'The draft changed after review. Reload it and review the new content before sending.']]);
    assert.deepEqual(by((r) => r.expectedRevision === 'abc').map((h) => h.status), [422]);
    const refused = one(b, 'POST', '/api/mail/drafts/<uuid:17>/send');
    assert.deepEqual([refused.status, body(refused)], [502, { error: 'No password is stored for the outgoing server' }]);
    assert.equal(b.http.filter((h) => h.status === 502).length, 1);
    assert.equal(b.http.some((h) => /\/(send|drafts\/[^/]+\/send)$/.test(h.path) && h.status < 300), false);
    const drafts = all(b, 'GET', '/api/mail/messages?status=draft');
    assert.deepEqual((drafts[0].response as Row[]).map((d) => [d.subject, d.snippet, d.status]), [['Figures v2', 'Updated.', 'draft']]);
  });

  // Consistency audit §2.2: the OAuth account-change routes publish Node's in-process accountsChanged, which
  // alone drops the calendar list cache. Pin the recorded order and the refusal paths so a native port cannot
  // reorder them, turn the idempotent disconnect into a 404, or change the calendar list across them.
  it('pins the OAuth account-change audit sequence around the warm calendar list', () => {
    const b = recording();
    const names = b.tests.map((t) => t.name).filter((n) => n.startsWith('audit: '));
    assert.deepEqual(names, [
      'audit: GET /calendar/calendars warm',
      'audit: POST /auth/oauth/google/accounts/default unknown',
      'audit: POST /auth/oauth/google/disconnect not connected',
      'audit: GET /calendar/calendars after account change',
    ]);
    const def = one(b, 'POST', '/api/auth/oauth/google/accounts/default');
    const disc = one(b, 'POST', '/api/auth/oauth/google/disconnect');
    const at = b.http.indexOf(def);
    assert.equal(b.http.indexOf(disc), at + 1);
    const [warm, after] = [b.http[at - 1], b.http[at + 2]];
    for (const h of [warm, after]) assert.deepEqual([h.method, h.path, h.status], ['GET', '/api/calendar/calendars', 200]);
    assert.deepEqual([def.status, body(def)], [404, { error: 'That account is not connected.' }]);
    assert.deepEqual([disc.status, body(disc)], [200, { provider: 'google', success: true }]);
    assert.deepEqual(after.response, warm.response);
    assert.deepEqual(body(after).providers, []);
    // The account-change routes sit outside the four groups: covering them must not count toward the gate.
    const tags = httpOpsByTag(contract());
    for (const op of ['POST /api/auth/oauth/{provider}/accounts/default', 'POST /api/auth/oauth/{provider}/disconnect']) {
      assert.ok(tags.get('auth')?.includes(op), `${op} not tagged auth`);
      for (const g of Object.keys(GROUPS)) assert.equal(tags.get(g)?.includes(op) ?? false, false, `${op} in ${g}`);
    }
  });

  it('does not count OAuth account-change traffic as mail group coverage', () => {
    const b = recording();
    const oauth = b.http.filter((h) => h.path.startsWith('/api/auth/oauth/'));
    assert.ok(oauth.length > 0);
    assert.equal(gate(oauth).length, 72);
    assert.deepEqual(gate([...b.http, ...structuredClone(oauth)]), []);
    const missingCalendar = b.http.filter((h) => h.path.split('?')[0] !== '/api/calendar/calendars');
    const failures = gate([...missingCalendar, ...structuredClone(oauth)]);
    assert.equal(failures.length, 1);
    assert.ok(failures[0].endsWith('uncovered GET /api/calendar/calendars'));
  });

  it('detects OAuth refusal, disconnect and post-change calendar payload drift', () => {
    const b = recording();
    const original = JSON.stringify(b);
    const mutations: ((c: Recording) => void)[] = [
      (c) => { one(c, 'POST', '/api/auth/oauth/google/accounts/default').status = 200; },
      (c) => { body(one(c, 'POST', '/api/auth/oauth/google/accounts/default')).error = 'Unknown account'; },
      (c) => { one(c, 'POST', '/api/auth/oauth/google/disconnect').status = 404; },
      (c) => { body(one(c, 'POST', '/api/auth/oauth/google/disconnect')).success = false; },
      (c) => {
        const disc = one(c, 'POST', '/api/auth/oauth/google/disconnect');
        body(c.http[c.http.indexOf(disc) + 1]).providers = [{ provider: 'google' }];
      },
    ];
    for (const mutate of mutations) {
      const changed = structuredClone(b);
      mutate(changed);
      assert.ok(diff(b, changed).some((d) => d.path.startsWith('$.http[')), 'HTTP drift must remain visible');
      assert.deepEqual(gate(changed.http), [], 'operation coverage alone cannot establish response parity');
    }
    assert.deepEqual(diff(b, structuredClone(b)), []);
    assert.equal(JSON.stringify(b), original);
  });

  it('detects semantic payload regressions and benchmarks isolated comparisons', (t) => {
    const b = recording();
    const regress = (mutate: (c: Recording) => void, key: string) => {
      const changed = structuredClone(b);
      mutate(changed);
      assert.ok(diff(b, changed).some((d) => d.path.includes(key)), key);
    };
    regress((c) => { body(one(c, 'POST', '/api/mail/drafts', (r) => r.all === true)).subject = 'Quarterly figures'; }, 'subject');
    regress((c) => { one(c, 'POST', '/api/mail/drafts/<uuid:17>/send').status = 200; }, 'status');
    regress((c) => { (body(one(c, 'POST', '/api/mail/accounts', (r) => r.label === 'Conformance')).passwordSet as Row).incoming = false; }, 'incoming');
    regress((c) => { body(one(c, 'POST', '/api/mail/client/messages/batch', (r) => r.action === 'unread')).failed = []; }, 'failed');
    regress((c) => { const rows = c.db.contacts.rows; assert.ok(rows); rows[0].workspace_id = '<uuid:0>'; }, 'workspace_id');
    assert.deepEqual(diff(b, structuredClone(b)), []);

    const original = JSON.stringify(b);
    const start = performance.now();
    for (let i = 0; i < 10; i++) {
      const clone = structuredClone(b);
      assert.deepEqual(diff(b, clone), []);
      assert.deepEqual(gate(clone.http), []);
    }
    t.diagnostic(`10 isolated mail recording diffs + group gates: ${(performance.now() - start).toFixed(2)} ms (observational; no timing threshold)`);
    assert.equal(JSON.stringify(b), original);
  });
});
