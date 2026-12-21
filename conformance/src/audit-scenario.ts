/**
 * Audit scenario: `GET /api/admin/audit` (plan item 2-g7), the one audit
 * operation of the `admin` tag (src/api/routes/admin.ts; coverage sub-group
 * `admin:/api/admin/audit`). The rest of the tag stays with Node. Covers the
 * anonymous and non-admin refusals, the three repository reads
 * (`findByUser` wins over `findByAction`, else `listRecent`), the limit
 * arithmetic (`parseInt`, `|| 100`, the 1000 cap), every column of a row
 * (inet with and without netmask, IPv6, jsonb details incl. a float, session
 * and workspace ids), and the requests Rust leaves to Node: a negative limit
 * (bound as is, which PostgreSQL takes as no limit), Node's database errors
 * (unknown action, decoded NUL) and its query parsing (repeated key, bad
 * escape).
 *
 * The seeded rows lie in 2099/2100, after every row the run writes itself, so
 * `listRecent` answers with seeded rows only and no recording depends on the
 * order of the background audit-shadow inserts. Runs after knowledge-native;
 * last, so its rows change no earlier recording.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { seedSql } from './db.ts';
import { BOB, BOB_TOKEN, SPACE } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

const SESSION = '9a9a9a9a-9a9a-4a9a-8a9a-9a9a9a9a9a9a';

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

export async function testAuditNative(runner: TestRunner, _client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  const send = async (path: string, token: string | null, headers: Record<string, string>) => {
    const res = await fetch(`${base}${path}`, {
      headers: { Connection: 'close', ...(token ? { Authorization: `Bearer ${token}` } : {}), ...headers },
    });
    const text = await res.text();
    let data: Body = {};
    try { data = JSON.parse(text) as Body; } catch { data = { text }; }
    return { status: res.status, data };
  };
  const step = (name: string, path: string, ok?: (status: number, data: Body) => boolean, token: string | null = fixtures.authToken, headers: Record<string, string> = {}) =>
    runner.test(name, async () => {
      const { status, data } = await send(path, token, headers);
      if (ok) check(ok(status, data), `GET ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const entries = (n: number) => (s: number, d: Body) => s === 200 && (d.entries as unknown[]).length === n;
  const is = (want: number) => (s: number) => s === want;

  // ── seed: rows of one text user id with every column, a member's row, an action only seeded, a bulk of 105 ──
  await runner.test('seed audit rows outside the API', async () => {
    seedSql(`
      INSERT INTO audit_log (user_id, action, resource_type, resource_id, details, ip_address, user_agent, channel_type, session_id, workspace_id, created_at) VALUES
        ('conf-audit', 'login', NULL, NULL, '{}', '10.0.0.1', 'conf-agent', 'web', NULL, NULL, '2099-01-01T00:00:01Z'),
        ('conf-audit', 'settings_changed', 'setting', 'conf.key', '{"key":"conf.key","newValue":{"a":[1,2.5,2.0]},"previousValue":null}', '10.1.0.0/16', NULL, NULL, '${SESSION}', NULL, '2099-01-01T00:00:02Z'),
        ('conf-audit', 'remote_space_left', 'space', '${SPACE}', NULL, '2001:db8::1', NULL, 'telegram', NULL, '${SPACE}', '2099-01-01T00:00:03.456789Z'),
        ('conf-audit', 'api_request', 'notes', NULL, '{"method":"POST","path":"/api/notes","status":201,"duration":4,"principalKind":"user"}', '::ffff:127.0.0.1', 'node', NULL, NULL, NULL, '2099-01-01T00:00:04Z'),
        ('${BOB}', 'logout', NULL, NULL, '{}', NULL, NULL, NULL, NULL, NULL, '2099-01-02T00:00:00Z'),
        (NULL, 'remote_space_left', 'space', 'elsewhere', '{"instance":"conf.example"}', NULL, NULL, NULL, NULL, NULL, '2099-01-03T00:00:00Z');
      INSERT INTO audit_log (user_id, action, resource_type, details, created_at)
        SELECT 'conf-audit-bulk', 'hook_triggered', 'hook', jsonb_build_object('n', i), timestamptz '2100-01-01T00:00:00Z' + i * interval '1 minute'
          FROM generate_series(1, 105) AS i;
    `);
  });

  // ── refusals: the API guard for an anonymous request, requireAdmin for a member ──
  await step('anonymous', '/admin/audit', is(401), null);
  await step('bob: refused', '/admin/audit', is(403), BOB_TOKEN);
  await step('bob: refused with filters', '/admin/audit?userId=conf-audit&limit=1', is(403), BOB_TOKEN);

  // ── listRecent and the limit arithmetic ──
  await step('recent', '/admin/audit', entries(100));
  await step('recent: limit', '/admin/audit?limit=3', entries(3));
  await step('recent: zero limit', '/admin/audit?limit=0', entries(100));
  await step('recent: minus zero', '/admin/audit?limit=-0', entries(100));
  await step('recent: empty limit', '/admin/audit?limit=', entries(100));
  await step('recent: not a number', '/admin/audit?limit=abc', entries(100));
  await step('recent: fraction', '/admin/audit?limit=2.9', entries(2));
  await step('recent: leading space', '/admin/audit?limit=%207', entries(7));
  await step('recent: exponent', '/admin/audit?limit=1e3', entries(1));
  await step('recent: unknown key', '/admin/audit?foo=bar&limit=1', entries(1));
  await step('recent: in a space', '/admin/audit?limit=1', entries(1), undefined, { 'X-Octipus-Workspace': SPACE });

  // ── findByUser (wins over action) ──
  await step('user', '/admin/audit?userId=conf-audit', entries(4));
  await step('user: wins over action', '/admin/audit?userId=conf-audit&action=login', entries(4));
  await step('user: limit', '/admin/audit?userId=conf-audit&limit=2', entries(2));
  // Newest only: the member's own requests left audit-shadow rows during the run.
  await step('user: a member uuid', `/admin/audit?userId=${BOB}&limit=1`, entries(1));
  await step('user: unknown', '/admin/audit?userId=nobody', entries(0));
  await step('user: bulk, default limit', '/admin/audit?userId=conf-audit-bulk', entries(100));
  await step('user: bulk, over the cap', '/admin/audit?userId=conf-audit-bulk&limit=5000', entries(105));
  await step('user: empty falls through', '/admin/audit?userId=&action=remote_space_left', entries(2));

  // ── findByAction ──
  await step('action', '/admin/audit?action=remote_space_left', entries(2));
  await step('action: limit', '/admin/audit?action=remote_space_left&limit=1', entries(1));
  await step('action: empty falls through', '/admin/audit?action=&limit=2', entries(2));

  // ── Node's own answers: database errors and query parsing ──
  // A negative limit reaches the database as is (every row of the user here).
  await step('negative limit', '/admin/audit?userId=conf-audit&limit=-1', entries(4));
  await step('unknown action', '/admin/audit?action=bogus');
  await step('NUL user', '/admin/audit?userId=%00');
  await step('NUL action', '/admin/audit?action=%00');
  await step('repeated key', '/admin/audit?limit=1&limit=2');
  await step('bad escape', '/admin/audit?limit=%zz');
  await step('bob: unknown action', '/admin/audit?action=bogus', is(403), BOB_TOKEN);
}
