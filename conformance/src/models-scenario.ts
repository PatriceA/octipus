/**
 * Models, capabilities, local-engine, modules and onboarding: record-only
 * contract (item 4f-1, step 1). Every operation of the five groups is called
 * against Node; the native flips stay parked (see docs/handoffs/1d8b8145.md):
 * local-engine owns a child process, capability probes and installers run
 * host tool checks, and the model routes depend on Node's in-process
 * circuit breakers, CLI quotas and install jobs.
 *
 * Calls whose real work would change the host or leave the machine are
 * recorded only as refusals (anonymous 401, the seeded non-admin 403):
 * `POST /capabilities/install-all-missing` (runs every installer),
 * `DELETE /local-engine` (removes `<install root>/models/...`),
 * `POST /models/recommend` (scans the host's hardware, fetches live registry
 * sizes). Everything else gets arguments the backend answers without leaving
 * the machine: unknown ids, a closed loopback port, unconfigured keys.
 *
 * Runs after voice-recording on its fresh stack (voice admin's token, seeded
 * `conformance_bob`); last, so no earlier recording changes.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import { fixtures } from '../node-reference/scripts/e2e/fixtures.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;
type Ok = (status: number, data: Body) => boolean;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

/** A closed loopback port: connection refused at once, no outbound traffic. */
const CLOSED = 'http://127.0.0.1:9/v1';
const NO_SESSION = '00000000-0000-4000-8000-000000000000';

/** Admin-only operations: anonymous 401 (API guard), non-admin 403. */
const ADMIN_ONLY: Array<[string, string, unknown?]> = [
  ['GET', '/capabilities'],
  ['POST', '/capabilities/probe'],
  ['POST', '/capabilities/install-all-missing'],
  ['POST', '/capabilities/browser/install'],
  ['GET', '/local-engine'],
  ['POST', '/local-engine/install', {}],
  ['DELETE', '/local-engine'],
  ['POST', '/models/discover', { endpoint: CLOSED }],
  ['POST', '/models/test', { provider: 'custom-openai', modelId: 'fake-model' }],
  ['POST', '/models', { name: 'anon-model', provider: 'custom-openai', modelId: 'fake-model' }],
  ['PATCH', '/models/anon-model', { priority: 1 }],
  ['DELETE', '/models/anon-model'],
  ['POST', '/models/anon-model/default'],
  ['POST', '/models/anon-model/check-capabilities'],
  ['GET', '/models/cli/quota'],
  ['GET', '/models/cli/quota/claude/history'],
  ['POST', '/models/cli/quota/claude/clear'],
  ['POST', '/models/recommend'],
  ['POST', '/models/install', { id: 'qwen3:8b' }],
  ['GET', '/models/providers/openrouter/search'],
  ['GET', '/models/providers/deepseek/models'],
  ['POST', '/models/custom/discover-models', { endpoint: CLOSED }],
  ['GET', '/models/providers/openai/known'],
  ['GET', '/models/providers/openai/available'],
  ['PUT', '/models/providers/openai/catalog', { models: [] }],
  ['GET', '/models/usage/global'],
  ['GET', '/models/billing/report?provider=openai&start=2026-01-01&end=2026-01-02'],
];

/** Operations every signed-in user may call: anonymous 401 only. */
const SIGNED_IN: Array<[string, string, unknown?]> = [
  ['GET', '/models/presets'],
  ['GET', '/models/no-such-model'],
  ['GET', '/models/install/no-such-job'],
  ['GET', '/models/usage/daily'],
  ['GET', `/models/usage/session/${NO_SESSION}`],
  ['GET', '/me/models'],
  ['POST', '/me/models', { slug: 'anon', provider: 'openai', modelId: 'gpt', key: 'k' }],
  ['PATCH', '/me/models/anon', { label: 'x' }],
  ['DELETE', '/me/models/anon'],
  ['GET', '/onboarding'],
  ['GET', '/onboarding/progress'],
  ['PUT', '/onboarding/progress', { dismissed: true }],
  ['PUT', '/onboarding/standing-instructions', { body: 'anonymous' }],
];

export async function testModelsRecording(runner: TestRunner, client: APIClient): Promise<void> {
  const step = (name: string, method: string, path: string, body?: unknown, ok?: Ok, token?: string) =>
    runner.test(name, async () => {
      const { status, data } = await client.request<Body>(method, path, body, token);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: Ok) =>
    step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);
  const is = (code: number): Ok => (s) => s === code;
  const below500: Ok = (s) => s < 500;

  // ── refusals ──
  for (const [method, path, body] of [...ADMIN_ONLY, ...SIGNED_IN]) {
    await step(`anonymous: ${method} ${path}`, method, path, body, is(401), '');
  }
  for (const [method, path, body] of ADMIN_ONLY) {
    await bob(`${method} ${path}`, method, path, body, is(403));
  }

  // ── /v1/models (OpenAI-compatible, at the origin root) ──
  const origin = new URL(process.env.API_URL ?? '').origin;
  for (const [name, token] of [['anonymous', ''], ['bob', BOB_TOKEN], ['admin', null]] as const) {
    await runner.test(`${name}: GET /v1/models`, async () => {
      const auth = token ?? fixtures.authToken ?? '';
      const res = await fetch(`${origin}/v1/models`, { headers: auth ? { Authorization: `Bearer ${auth}` } : {} });
      check(res.status === (name === 'anonymous' ? 401 : 200), `GET /v1/models: ${res.status}`);
      await res.arrayBuffer();
    });
  }

  // ── capabilities (no installer runs: an unknown id has none) ──
  await step('GET /capabilities', 'GET', '/capabilities', undefined, is(200));
  await step('POST /capabilities/probe', 'POST', '/capabilities/probe', undefined, is(200));
  await step('POST /capabilities/no-such-tool/install', 'POST', '/capabilities/no-such-tool/install', undefined, below500);

  // ── local-engine (no download: an unknown model is refused before the job starts) ──
  await step('GET /local-engine', 'GET', '/local-engine', undefined, is(200));
  await step('POST /local-engine/install unknown model', 'POST', '/local-engine/install', { model: 'no-such-model' }, is(400));
  await step('POST /local-engine/install bad gpu', 'POST', '/local-engine/install', { gpu: 'cuda' }, is(422));
  await step('POST /local-engine/install model too long', 'POST', '/local-engine/install', { model: 'm'.repeat(65) }, is(422));

  // ── modules ──
  await bob('GET /modules', 'GET', '/modules', undefined, is(200));
  await bob('POST /modules/enable', 'POST', '/modules/enable', { ids: ['artifacts'] }, is(403));
  await bob('PUT /modules/artifacts', 'PUT', '/modules/artifacts', { on: true }, is(403));
  await step('POST /modules/enable unknown', 'POST', '/modules/enable', { ids: ['no-such-module'] }, is(404));
  await step('PUT /modules/no-such-module', 'PUT', '/modules/no-such-module', { on: true }, is(404));
  await step('PUT /modules/artifacts bad body', 'PUT', '/modules/artifacts', { on: 'yes' }, is(422));

  // ── onboarding ──
  await step('GET /onboarding', 'GET', '/onboarding', undefined, is(200));
  await bob('GET /onboarding', 'GET', '/onboarding', undefined, is(200));
  await bob('GET /onboarding/progress before any write', 'GET', '/onboarding/progress', undefined, is(200));
  const progress: Array<[string, unknown, number]> = [
    ['empty', {}, 200],
    ['dismissed', { dismissed: true }, 200],
    ['use cases with an unknown id', { useCases: ['coding', 'no-such-case'] }, 200],
    ['answers with a secret', { answers: { name: 'Ada', apiKey: 'sk-secret' } }, 200],
    ['completed', { completed: false }, 200],
    ['too many use cases', { useCases: Array.from({ length: 11 }, (_, i) => `u${i}`) }, 422],
    ['use case too long', { useCases: ['u'.repeat(41)] }, 422],
    ['dismissed not a boolean', { dismissed: 'yes' }, 422],
    ['answers too large', { answers: { big: 'x'.repeat(50_001) } }, 413],
  ];
  for (const [name, body, code] of progress) {
    await step(`PUT /onboarding/progress ${name}`, 'PUT', '/onboarding/progress', body, is(code));
  }
  await step('GET /onboarding/progress', 'GET', '/onboarding/progress', undefined, is(200));
  await bob('GET /onboarding/progress isolated', 'GET', '/onboarding/progress', undefined, is(200));
  await step('PUT /onboarding/standing-instructions empty', 'PUT', '/onboarding/standing-instructions', { body: '' }, is(422));
  await step('PUT /onboarding/standing-instructions new note', 'PUT', '/onboarding/standing-instructions', { body: '# HEARTBEAT\nCheck the inbox.' }, is(200));
  await step('PUT /onboarding/standing-instructions same text', 'PUT', '/onboarding/standing-instructions', { body: '# HEARTBEAT\nCheck the inbox.' }, is(200));
  await bob('PUT /onboarding/standing-instructions', 'PUT', '/onboarding/standing-instructions', { body: 'Bob only.' }, is(200));

  // ── admin model routes ──
  const model = { name: 'conf-recorded', provider: 'custom-openai', modelId: 'fake-model', endpoint: CLOSED };
  await step('GET /models/presets', 'GET', '/models/presets', undefined, is(200));
  await step('POST /models/discover closed port', 'POST', '/models/discover', { endpoint: CLOSED }, below500);
  await step('POST /models/discover without endpoint', 'POST', '/models/discover', {}, is(422));
  await step('POST /models/test unknown provider', 'POST', '/models/test', { provider: 'no-such-provider', modelId: 'x' }, below500);
  await step('POST /models/test without modelId', 'POST', '/models/test', { provider: 'openai' }, is(422));
  await step('POST /models without provider', 'POST', '/models', { name: 'x', modelId: 'y' }, is(422));
  await step('POST /models defaultMaxTokens 0', 'POST', '/models', { ...model, defaultMaxTokens: 0 }, is(422));
  await step('POST /models', 'POST', '/models', model, is(200));
  await step('POST /models duplicate', 'POST', '/models', model, below500);
  await step('GET /models/conf-recorded', 'GET', '/models/conf-recorded', undefined, is(200));
  await bob('GET /models/conf-recorded', 'GET', '/models/conf-recorded', undefined, below500);
  await step('GET /models/no-such-model', 'GET', '/models/no-such-model', undefined, below500);
  await step('PATCH /models/conf-recorded', 'PATCH', '/models/conf-recorded', { priority: 7, contextWindow: 8192 }, is(200));
  await step('PATCH /models/no-such-model', 'PATCH', '/models/no-such-model', { priority: 1 }, below500);
  await step('PATCH /models/conf-recorded bad body', 'PATCH', '/models/conf-recorded', { isEnabled: 'no' }, is(422));
  await step('POST /models/no-such-model/check-capabilities', 'POST', '/models/no-such-model/check-capabilities', undefined, below500);
  await step('POST /models/no-such-model/default', 'POST', '/models/no-such-model/default', undefined, below500);
  await step('POST /models/conf-recorded/default', 'POST', '/models/conf-recorded/default', undefined, below500);
  await step('GET /models/cli/quota', 'GET', '/models/cli/quota', undefined, is(200));
  await step('GET /models/cli/quota/claude/history', 'GET', '/models/cli/quota/claude/history?days=3', undefined, is(200));
  await step('POST /models/cli/quota/claude/clear', 'POST', '/models/cli/quota/claude/clear', undefined, is(200));
  await step('POST /models/install unknown id', 'POST', '/models/install', { id: 'no-such-model' }, below500);
  await step('POST /models/install without id', 'POST', '/models/install', {}, is(422));
  await step('GET /models/install/no-such-job', 'GET', '/models/install/no-such-job', undefined, is(404));
  await bob('GET /models/install/no-such-job', 'GET', '/models/install/no-such-job', undefined, is(404));
  // No DeepSeek key: the provider refuses before any outbound call.
  await step('GET /models/providers/deepseek/models without key', 'GET', '/models/providers/deepseek/models', undefined, is(200));
  await step('GET /models/providers/openrouter/search without key', 'GET', '/models/providers/openrouter/search?q=gpt&limit=500', undefined, is(200));
  await step('POST /models/custom/discover-models closed port', 'POST', '/models/custom/discover-models', { provider: 'custom-openai', endpoint: CLOSED }, below500);
  await step('POST /models/custom/discover-models bad auth type', 'POST', '/models/custom/discover-models', { authType: 'cookie' }, is(422));
  await step('GET /models/providers/no-such-provider/known', 'GET', '/models/providers/no-such-provider/known', undefined, below500);
  await step('GET /models/providers/no-such-provider/available', 'GET', '/models/providers/no-such-provider/available', undefined, below500);
  await step('PUT /models/providers/no-such-provider/catalog', 'PUT', '/models/providers/no-such-provider/catalog', { models: [{ id: 'm1' }] }, below500);
  await step('PUT /models/providers/openai/catalog without models', 'PUT', '/models/providers/openai/catalog', {}, is(422));
  await step('GET /models/usage/daily', 'GET', '/models/usage/daily?days=7', undefined, is(200));
  await step('GET /models/usage/global', 'GET', '/models/usage/global?since=2026-01-01', undefined, is(200));
  await step('GET /models/usage/session unknown', 'GET', `/models/usage/session/${NO_SESSION}`, undefined, is(404));
  await step('GET /models/usage/session malformed', 'GET', '/models/usage/session/not-a-uuid', undefined, is(422));
  await step('GET /models/billing/report without key', 'GET', '/models/billing/report?provider=openai&start=2026-01-01&end=2026-01-02', undefined, is(400));
  await step('GET /models/billing/report bad interval', 'GET', '/models/billing/report?provider=anthropic&start=2026-01-01&end=2026-03-01', undefined, is(400));
  await step('GET /models/billing/report bad provider', 'GET', '/models/billing/report?provider=gemini&start=2026-01-01&end=2026-01-02', undefined, is(422));
  await step('DELETE /models/conf-recorded', 'DELETE', '/models/conf-recorded', undefined, below500);
  await step('DELETE /models/no-such-model', 'DELETE', '/models/no-such-model', undefined, below500);

  // ── personal models (owner-only; another user's slug answers like a missing one) ──
  // No endpoint: creating the row makes no outbound call (a personal endpoint must be https://, refused below).
  const personal = { slug: 'mine', provider: 'openai', modelId: 'gpt-4o-mini', key: 'conformance-key' };
  await step('POST /me/models unknown field', 'POST', '/me/models', { ...personal, extra: 1 }, is(400));
  await step('POST /me/models bad slug', 'POST', '/me/models', { ...personal, slug: 'Not A Slug' }, is(400));
  await step('POST /me/models http endpoint', 'POST', '/me/models', { ...personal, provider: 'custom-openai', endpoint: CLOSED }, is(400));
  await step('POST /me/models', 'POST', '/me/models', personal, is(201));
  await step('POST /me/models duplicate', 'POST', '/me/models', personal, below500);
  await bob('POST /me/models same slug', 'POST', '/me/models', personal, below500);
  await step('GET /me/models', 'GET', '/me/models', undefined, is(200));
  await bob('GET /me/models', 'GET', '/me/models', undefined, is(200));
  await step('PATCH /me/models/mine', 'PATCH', '/me/models/mine', { label: 'Mine', isEnabled: false }, is(200));
  await step('PATCH /me/models/mine bad body', 'PATCH', '/me/models/mine', { slug: 'other' }, is(400));
  await step('PATCH /me/models/missing', 'PATCH', '/me/models/missing', { label: 'x' }, below500);
  await step('DELETE /me/models/mine', 'DELETE', '/me/models/mine', undefined, is(200));
  await step('DELETE /me/models/mine again', 'DELETE', '/me/models/mine', undefined, below500);
  await bob('DELETE /me/models/mine', 'DELETE', '/me/models/mine', undefined, below500);
}
