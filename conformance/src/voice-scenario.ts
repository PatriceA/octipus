/**
 * Voice record-only contract (4d). Engines and calls remain Node-owned.
 * Install boundaries are tested without downloads, carrier calls or host changes.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { BOB, BOB_TOKEN, BOB_WS } from './notifications-scenario.ts';
import { seedSql } from './db.ts';

type Body = Record<string, unknown>;
interface Reply { status: number; data: Body | string }

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/** Wait for close too, so late frames cannot race the next recording. */
async function refusedSocket(path: string, code: number, message?: string): Promise<void> {
  const origin = new URL(process.env.API_URL ?? '');
  const ws = new WebSocket('ws://' + origin.host + path);
  const frames: Body[] = [];
  try {
    await new Promise<void>((resolve, reject) => {
      const timer = setTimeout(() => { ws.close(); reject(new Error('voice socket timed out')); }, 10_000);
      ws.addEventListener('message', (event) => {
        try { frames.push(JSON.parse(String(event.data)) as Body); }
        catch (error) { clearTimeout(timer); ws.close(); reject(error); }
      });
      ws.addEventListener('error', () => { clearTimeout(timer); reject(new Error('voice socket transport failed')); }, { once: true });
      ws.addEventListener('close', (event) => {
        clearTimeout(timer);
        try {
          check(event.code === code, 'voice close: ' + event.code + ', expected ' + code);
          if (message) check(frames.some((f) => f.type === 'error' && String(f.message).includes(message)), JSON.stringify(frames));
          resolve();
        } catch (error) { reject(error); }
      }, { once: true });
    });
  } finally { if (ws.readyState < WebSocket.CLOSING) ws.close(); }
}

export async function testVoiceRecording(runner: TestRunner, client: APIClient): Promise<void> {
  const base = process.env.API_URL ?? '';
  await runner.test('register isolated voice admin and seed member session', async () => {
    fixtures.authToken = null;
    const response = await fetch(base + '/auth/register', {
      method: 'POST', headers: { 'Content-Type': 'application/json', Connection: 'close' },
      body: JSON.stringify({ username: 'conformance_voice_admin', password: fixtures.testPassword }),
    });
    const data = await response.json() as { token?: string; user?: { id: string } };
    fixtures.authToken = data.token || response.headers.get('set-cookie')?.match(/session_token=([^;]+)/)?.[1] || null;
    fixtures.testUserId = data.user?.id || null;
    check(response.ok && !!fixtures.authToken && !!fixtures.testUserId, 'voice admin registration failed: ' + JSON.stringify(data));
    seedSql(`
      INSERT INTO users (id, username, is_admin) VALUES ('${BOB}', 'conformance_bob', false);
      INSERT INTO workspaces (id, user_id, slug, name, files_dir, is_default, kind)
        VALUES ('${BOB_WS}', '${BOB}', 'default', 'Default', 'default', true, 'personal');
      INSERT INTO kv_store (key, value, expires_at)
        SELECT 'session:' || encode(sha256('${BOB_TOKEN}'::bytea), 'hex'),
          json_build_object('userId', '${BOB}', 'username', 'conformance_bob', 'isAdmin', false,
            'createdAt', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
            'expiresAt', to_char((now() + interval '1 hour') AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
            'lastActivityAt', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text,
          now() + interval '1 hour';
    `);
  });
  const send = async (method: string, path: string, token: string | null, body?: unknown): Promise<Reply> => {
    const response = await fetch(base + '/voice' + path, {
      method,
      headers: { Connection: 'close', ...(token ? { Authorization: 'Bearer ' + token } : {}), ...(body === undefined ? {} : { 'Content-Type': 'application/json' }) },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    const text = await response.text();
    let data: Body | string;
    try { data = JSON.parse(text) as Body; } catch { data = text; }
    return { status: response.status, data };
  };
  const step = (name: string, method: string, path: string, status: number, body?: unknown, token = fixtures.authToken) =>
    runner.test(name, async () => {
      const reply = await send(method, path, token, body);
      check(reply.status === status, method + ' ' + path + ': ' + reply.status + ' ' + JSON.stringify(reply.data));
    });
  const modules = await client.request<{ enabled: string[] }>('GET', '/modules');
  check(modules.status === 200, 'cannot read enabled modules');
  const before = modules.data.enabled;
  await runner.test('enable voice module', async () => {
    const reply = await client.request('POST', '/modules/enable', { ids: ['voice'] });
    check(reply.status === 200, 'enable voice: ' + reply.status);
  });
  const profile = 'Conformance Narrator';
  const engine = 'conformance speech';
  const adminOps: Array<[string, string, unknown?]> = [
    ['PUT', '/profiles/' + profile, {}], ['DELETE', '/profiles/' + profile],
    ['POST', '/profiles/active', { name: '' }], ['GET', '/profiles/' + profile + '/clip'],
    ['GET', '/engines'], ['POST', '/engines/use', { engine: 'kokoro', direction: 'tts' }],
    ['POST', '/engines/server', { direction: 'tts', endpoint: 'http://127.0.0.1:9/v1', modelId: 'fixture' }],
    ['PATCH', '/engines/' + engine, {}], ['DELETE', '/engines/' + engine],
    ['POST', '/engines/install', { engine: 'whisper' }], ['GET', '/calls'], ['GET', '/telephony/health'],
  ];
  try {
    for (const [method, path, body] of adminOps) {
      await step(method + ' ' + path + ' anonymous denied', method, path, 401, body, null);
      await step(method + ' ' + path + ' member denied', method, path, 403, body, BOB_TOKEN);
    }
    for (const [method, path, body] of [
      ['POST', '/transcribe', { audio: '' }], ['POST', '/speak', { text: 'hello' }],
      ['GET', '/voices'], ['GET', '/status'],
    ] as Array<[string, string, unknown?]>) await step(path + ' anonymous denied', method, path, 401, body, null);
    await step('voice status admin', 'GET', '/status', 200);
    await step('voice status member', 'GET', '/status', 200, undefined, BOB_TOKEN);
    await step('voices admin', 'GET', '/voices', 200);
    await step('voices member', 'GET', '/voices', 200, undefined, BOB_TOKEN);
    await step('speech engines overview', 'GET', '/engines', 200);
    await step('calls initially empty', 'GET', '/calls', 200);
    await step('telephony not configured', 'GET', '/telephony/health', 200);
    await step('transcribe missing audio', 'POST', '/transcribe', 422, {});
    await step('speak empty text', 'POST', '/speak', 422, { text: '' });
    await step('speak text limit', 'POST', '/speak', 422, { text: 'x'.repeat(5001) });
    await step('speak format schema', 'POST', '/speak', 422, { text: 'hello', format: 'jpeg' });
    await step('speak markup only', 'POST', '/speak', 400, { text: '```ts\nconst x = 1;\n```' });
    await step('member cannot pick transcription engine', 'POST', '/transcribe', 403, { audio: '', model: 'whisper' }, BOB_TOKEN);
    await step('member cannot pick speech engine', 'POST', '/speak', 403, { text: 'hello', model: 'openai' }, BOB_TOKEN);
    for (const path of ['/speak', '/transcribe']) {
      const body = path === '/speak' ? { text: 'hello' } : { audio: '' };
      await step(path + ' unknown session hidden', 'POST', path, 404, { ...body, sessionId: '99999999-9999-4999-8999-999999999999' }, BOB_TOKEN);
    }
    await step('profile invalid name', 'PUT', '/profiles/invalid!', 400, {});
    await step('profile speed schema', 'PUT', '/profiles/' + profile, 422, { speed: 3 });
    await step('save profile', 'PUT', '/profiles/' + profile, 200, {
      description: 'Public note', voice: 'alloy', instructions: 'Private instructions', refText: 'Private reference', speed: 1.1, active: true,
    });
    await runner.test('member profile list redacts install configuration', async () => {
      const reply = await send('GET', '/voices', BOB_TOKEN);
      check(reply.status === 200 && typeof reply.data === 'object', JSON.stringify(reply));
      const rows = (reply.data as Body).profiles as Body[];
      const row = rows.find((r) => r.name === profile);
      check(!!row && row.description === 'Public note' && row.instructions === undefined && row.refText === undefined && row.speed === undefined, JSON.stringify(row));
    });
    await step('profile without reference clip', 'GET', '/profiles/' + profile + '/clip', 404);
    await step('replace profile', 'PUT', '/profiles/' + profile, 200, { description: 'Updated note', voice: 'alloy', clip: null });
    await step('active unknown profile', 'POST', '/profiles/active', 404, { name: 'missing-profile' });
    await step('active default voice', 'POST', '/profiles/active', 200, { name: '' });
    await step('delete profile', 'DELETE', '/profiles/' + profile, 200);
    await step('delete absent profile', 'DELETE', '/profiles/' + profile, 404);
    await step('engine direction schema', 'POST', '/engines/use', 422, { direction: 'video', engine: 'kokoro' });
    await step('engine incompatible direction', 'POST', '/engines/use', 400, { direction: 'stt', engine: 'kokoro' });
    await step('server endpoint protocol', 'POST', '/engines/server', 400, { direction: 'tts', endpoint: 'file:///etc/passwd', modelId: 'fixture' });
    await step('register local speech server', 'POST', '/engines/server', 200, { direction: 'tts', endpoint: 'http://127.0.0.1:9/v1', modelId: 'fixture', name: engine });
    await step('patch engine settings', 'PATCH', '/engines/' + engine, 200, { speech: { voice: 'alloy', formats: ['wav'], streams: false } });
    await step('patch engine schema', 'PATCH', '/engines/' + engine, 422, { speech: { sampleRate: 1 } });
    await step('patch unknown engine', 'PATCH', '/engines/missing-engine', 404, {});
    await step('delete engine', 'DELETE', '/engines/' + engine, 200);
    await step('delete absent engine', 'DELETE', '/engines/' + engine, 404);
    // Valid installs download/build in background; keep this run within its test data.
    await step('installer rejects unsupported engine', 'POST', '/engines/install', 422, { engine: 'piper' });
    await step('installer requires engine', 'POST', '/engines/install', 422, {});
    await step('unknown audio clip public', 'GET', '/webhook/audio/00000000000000000000000000000000', 404, undefined, null);
    await step('malformed audio clip public', 'GET', '/webhook/audio/not-a-clip', 404, undefined, null);
    for (const provider of ['twilio', 'telnyx', 'plivo', 'unknown']) {
      await step(provider + ' webhook without provider config', 'POST', '/webhook/' + provider, 200, {}, null);
      await step(provider + ' status without provider config', 'POST', '/webhook/' + provider + '/status', 200, {}, null);
    }
    await runner.test('voice WS missing auth', () => refusedSocket('/voice', 4001));
    await runner.test('voice WS invalid auth', () => refusedSocket('/voice?token=invalid-session', 4001));
    await runner.test('voice conversation requires session', () => refusedSocket('/voice?token=' + fixtures.authToken + '&mode=conversation', 4002, 'conversation needs'));
    await runner.test('voice dictation rejects missing engine', () => refusedSocket('/voice?token=' + fixtures.authToken + '&engine=missing-engine', 4002));
    await runner.test('carrier media rejects missing stream token', () => refusedSocket('/voice/media/twilio', 4001));
  } finally {
    const now = await client.request<{ enabled: string[] }>('GET', '/modules');
    for (const id of now.data.enabled.filter((id) => !before.includes(id)).sort()) {
      const reply = await client.request('PUT', '/modules/' + id, { on: false });
      check(reply.status === 200, 'restore module ' + id + ': ' + reply.status);
    }
  }
}
