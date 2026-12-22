/** Item 29fc6113: Node's cron mail sweep and the mail-recording scenario's team account.
 * Run from conformance/: tsx --tsconfig tsconfig.json --import ./node-reference/scripts/md-loader.mjs --test test/mail-sweep.integration.ts
 * Kept outside *.test.ts so the unit-only harness lane stays container-free.
 *
 * A never-synced mail account is due for the sweep of Node's cron tick (every 60 s), so the tick changes its row in
 * whichever later recording it falls in (the `mail_accounts` drift of 5d1366fd). A restart runs a tick at once, which
 * makes the sweep reproducible: the first tick changes the unsynced account (the drift); once `awaitMailSweep` has
 * seen that claim, the next tick leaves the account as it is (the backoff the scenario now settles into).
 */
import assert from 'node:assert/strict';
import test from 'node:test';

process.env.CONFORMANCE_TARGET = 'node';
delete process.env.CONFORMANCE_START_CMD;
const { startStack } = await import('../src/run.ts');
const { adminPsql } = await import('../src/db.ts');
const { awaitMailSweep } = await import('../src/mail-scenario.ts');
const CLOSED = { host: '127.0.0.1', port: 9, security: 'none' };
const NO_PASSWORD = 'No password is stored for this mailbox';

test('the cron mail sweep claims a never-synced account once, then leaves it alone', { timeout: 300_000 }, async (t) => {
  const stack = await startStack('qa-mail-sweep');
  t.after(() => stack.cleanup());
  const api = async (method: string, path: string, body?: unknown, token = '') => {
    const res = await fetch(`${stack.backend.origin}/api${path}`, {
      method,
      headers: { Connection: 'close', ...(body === undefined ? {} : { 'Content-Type': 'application/json' }), ...(token ? { Authorization: `Bearer ${token}` } : {}) },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(15_000),
    });
    const cookie = res.headers.get('set-cookie')?.match(/session_token=([^;]+)/)?.[1];
    return { status: res.status, cookie, data: (await res.json().catch(() => ({}))) as Record<string, unknown> };
  };
  const sql = (statement: string) => adminPsql(stack.db.psql, ['-At', '-c', statement]).trim();
  const row = (address: string) =>
    sql(`SELECT json_build_object('failures', failures, 'synced', last_sync_at, 'error', last_error) FROM mail_accounts WHERE address = '${address}'`);
  const failures = (address: string) => () => sql(`SELECT failures FROM mail_accounts WHERE address = '${address}'`);

  // The first user is the admin, allowed the local-network mail host as in the scenario.
  const reg = await api('POST', '/auth/register', { username: 'qa_mail_sweep', password: 'MailSweepFixture123!' });
  const token = String(reg.data.token ?? reg.cookie ?? '');
  assert.ok(reg.status < 300 && token, JSON.stringify(reg));
  assert.equal((await api('PUT', '/modules/mail', { on: true }, token)).status, 200);
  const create = async (address: string) => {
    const { status, data } = await api('POST', '/mail/accounts', { address, incoming: CLOSED }, token);
    assert.equal(status, 201, JSON.stringify(data));
  };

  // The drift: a tick (the restart's boot tick) changes a freshly created account.
  await create('team@example.com');
  const created = row('team@example.com');
  assert.deepEqual(JSON.parse(created), { failures: 0, synced: null, error: null });
  await stack.restartBackend();
  await awaitMailSweep(failures('team@example.com'), { minMs: 0, timeoutMs: 60_000 });
  const swept = row('team@example.com');
  assert.notEqual(swept, created);
  const claimed = JSON.parse(swept) as { failures: number; synced: string | null; error: string | null };
  assert.deepEqual([claimed.failures, claimed.error, Boolean(claimed.synced)], [1, NO_PASSWORD, true]);

  // Settled: the next tick sweeps (it claims a second, new account) but leaves the first in its backoff.
  await create('probe@example.com');
  await stack.restartBackend();
  await awaitMailSweep(failures('probe@example.com'), { minMs: 0, timeoutMs: 60_000 });
  assert.equal(row('team@example.com'), swept);
});
