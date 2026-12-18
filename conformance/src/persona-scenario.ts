/**
 * Persona scenario: the whole `persona` route group (plan item 2-g2). The
 * e2e suite never calls it. Covers all 10 operations: anonymous refusals
 * (the API guard, before any route schema), the route schemas (UTF-16 name length, the
 * closed appearance object, fact length, the arm preset), each command the
 * routes run (`use`, `name`, `tone`, `narration`, `say`, `reset`, `arm`) with
 * its refusal texts, fact removal by index with JavaScript `Number` parsing,
 * the arm routes' 400 when the stored binding differs from the request
 * (case, extra words, `off`), a role outside the built-ins (Node's runtime
 * registry), and per-user isolation through the seeded non-admin
 * `conformance_bob` (no profile yet, then his own).
 *
 * Runs after settings-native; last, so its writes change no earlier
 * recording.
 */
import type { APIClient } from '../node-reference/scripts/e2e/client.ts';
import type { TestRunner } from '../node-reference/scripts/e2e/runner.ts';
import { BOB_TOKEN } from './notifications-scenario.ts';

type Body = Record<string, unknown>;

function check(condition: boolean, message: string): void {
  if (!condition) throw new Error(message);
}

const OPS: Array<[string, string, unknown?]> = [
  ['GET', '/persona'],
  ['GET', '/persona/presets'],
  ['PATCH', '/persona', { name: 'Anon' }],
  ['PUT', '/persona/appearance', { form: 'ink', color: 'coral' }],
  ['POST', '/persona/facts', { fact: 'anonymous fact' }],
  ['DELETE', '/persona/facts/0'],
  ['POST', '/persona/reset'],
  ['GET', '/persona/arms'],
  ['PUT', '/persona/arms/review', { presetId: 'mentor' }],
  ['DELETE', '/persona/arms/review'],
];

export async function testPersonaNative(runner: TestRunner, client: APIClient): Promise<void> {
  const step = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean, token?: string) =>
    runner.test(name, async () => {
      const { status, data } = await client.request<Body>(method, path, body, token);
      if (ok) check(ok(status, data), `${method} ${path}: ${status} ${JSON.stringify(data)}`);
    });
  const bob = (name: string, method: string, path: string, body?: unknown, ok?: (status: number, data: Body) => boolean) =>
    step(`bob: ${name}`, method, path, body, ok, BOB_TOKEN);

  // ── anonymous ──
  for (const [method, path, body] of OPS) {
    await step(`anonymous: ${method} ${path}`, method, path, body, (s) => s === 401, '');
  }
  // The API guard refuses before the route schema runs.
  await step('anonymous: PATCH /persona with an invalid body', 'PATCH', '/persona', { name: '' }, (s) => s === 401, '');

  // ── reads ──
  await step('GET /persona/presets', 'GET', '/persona/presets', undefined, (s, d) => s === 200 && Array.isArray(d.presets));
  await bob('GET /persona without a profile', 'GET', '/persona', undefined, (s, d) => s === 200 && d.id === 'octipus');
  await bob('GET /persona/arms without a profile', 'GET', '/persona/arms', undefined, (s) => s === 200);
  await bob('DELETE /persona/facts/0 without a profile', 'DELETE', '/persona/facts/0', undefined, (s) => s === 404);
  await step('GET /persona', 'GET', '/persona', undefined, (s) => s === 200);

  // ── PATCH /persona ──
  const patches: Array<[string, unknown, number?]> = [
    ['no fields', {}, 400],
    ['empty strings only', { name: '', tone: '', narration: '', presetId: '' }, 422],
    ['empty tone only', { tone: '', narration: '', presetId: '' }, 400],
    ['name too long', { name: 'n'.repeat(41) }, 422],
    ['name of 40 UTF-16 units with an emoji', { name: `${'n'.repeat(38)}😀` }, 200],
    ['name of 41 UTF-16 units with an emoji', { name: `${'n'.repeat(39)}😀` }, 422],
    ['tone not a string', { tone: 5 }, 422],
    ['presetId null', { presetId: null }, 422],
    ['array body', [], 422],
    ['unknown preset', { presetId: 'no-such-preset' }, 200],
    ['blank preset', { presetId: '   ' }, 200],
    ['preset', { presetId: 'mentor' }, 200],
    ['blank name', { name: '   ' }, 200],
    ['quoted name', { name: '"Adam"' }, 200],
    ['tone in capitals', { tone: ' Playful ' }, 200],
    ['unknown tone', { tone: 'loud' }, 200],
    ['narration shorthand chat', { narration: 'chat' }, 200],
    ['narration shorthand min', { narration: 'MIN' }, 200],
    ['unknown narration', { narration: 'sometimes' }, 200],
    ['all fields and an extra property', { presetId: 'nautilus', name: 'Nemo', tone: 'dry', narration: 'off', extra: 1 }, 200],
  ];
  for (const [what, body, want] of patches) {
    await step(`PATCH /persona: ${what}`, 'PATCH', '/persona', body, (s) => s === want);
  }
  // A decoded NUL (`%00`, `\u0000`) is rejected by PostgreSQL; Node answers these (item 38).
  await step('PATCH /persona: NUL name', 'PATCH', '/persona', { name: 'a\u0000b' });
  await step('POST /persona/facts: NUL fact', 'POST', '/persona/facts', { fact: 'a\u0000b' });
  await step('GET /persona after the patches', 'GET', '/persona');

  // ── PUT /persona/appearance ──
  const appearances: Array<[string, unknown, number]> = [
    ['valid', { form: 'ink', color: 'coral' }, 200],
    ['unknown form', { form: 'cube', color: 'coral' }, 422],
    ['unknown color', { form: 'ink', color: 'red' }, 422],
    ['missing color', { form: 'ribbon' }, 422],
    ['extra property', { form: 'ink', color: 'coral', size: 2 }, 422],
    ['second value', { form: 'ribbon', color: 'blue' }, 200],
  ];
  for (const [what, body, want] of appearances) {
    await step(`PUT /persona/appearance: ${what}`, 'PUT', '/persona/appearance', body, (s) => s === want);
  }
  await step('GET /persona after the appearance', 'GET', '/persona', undefined, (s, d) => s === 200 && (d.appearance as Body)?.color === 'blue');

  // ── POST /persona/facts ──
  const facts: Array<[string, unknown, number]> = [
    ['too short', { fact: 'abc' }, 422],
    ['too long', { fact: 'f'.repeat(281) }, 422],
    ['not a string', { fact: 1234 }, 422],
    ['short once trimmed', { fact: '  ab  ' }, 400],
    ['first', { fact: '  always answer in bullets  ' }, 200],
    ['second', { fact: 'prefer metric units' }, 200],
    ['third', { fact: 'never use emoji' }, 200],
    ['fourth', { fact: 'cite sources' }, 200],
  ];
  for (const [what, body, want] of facts) {
    await step(`POST /persona/facts: ${what}`, 'POST', '/persona/facts', body, (s) => s === want);
  }

  // ── DELETE /persona/facts/:idx ──
  const deletes: Array<[string, number]> = [
    ['1', 200],
    ['abc', 400],
    ['-1', 400],
    ['Infinity', 400],
    ['1.5', 404],
    ['99', 404],
    ['0x0', 200],
    ['-0', 200],
  ];
  for (const [idx, want] of deletes) {
    await step(`DELETE /persona/facts/${idx}`, 'DELETE', `/persona/facts/${idx}`, undefined, (s) => s === want);
  }
  await step('POST /persona/facts after removals', 'POST', '/persona/facts', { fact: 'appended after removals' }, (s) => s === 200);

  // ── arms ──
  await step('GET /persona/arms before any binding', 'GET', '/persona/arms');
  const arms: Array<[string, string, unknown, number]> = [
    ['bind', 'PUT', { presetId: 'terse-engineer' }, 200],
    ['unknown preset', 'PUT', { presetId: 'no-such-preset' }, 400],
    ['empty preset', 'PUT', { presetId: '' }, 422],
    ['missing preset', 'PUT', {}, 422],
    ['preset in capitals', 'PUT', { presetId: 'MENTOR' }, 400],
    ['preset with an extra word', 'PUT', { presetId: 'concierge extra' }, 400],
    ['preset off', 'PUT', { presetId: 'off' }, 400],
  ];
  for (const [what, method, body, want] of arms) {
    await step(`${method} /persona/arms/review: ${what}`, method, '/persona/arms/review', body, (s) => s === want);
  }
  await step('PUT /persona/arms/Review: role in capitals', 'PUT', '/persona/arms/Review', { presetId: 'mentor' }, (s) => s === 400);
  await step('PUT /persona/arms/coding', 'PUT', '/persona/arms/coding', { presetId: 'mentor' }, (s) => s === 200);
  await step('PUT /persona/arms/general', 'PUT', '/persona/arms/general', { presetId: 'octipus' }, (s) => s === 200);
  // Not a built-in role: Node's runtime role registry answers.
  await step('PUT /persona/arms/no-such-role', 'PUT', '/persona/arms/no-such-role', { presetId: 'mentor' }, (s) => s === 400);
  await step('PUT /persona/arms/constructor', 'PUT', '/persona/arms/constructor', { presetId: 'mentor' });
  await step('GET /persona/arms after binding', 'GET', '/persona/arms');
  await step('DELETE /persona/arms/coding', 'DELETE', '/persona/arms/coding', undefined, (s) => s === 200);
  await step('DELETE /persona/arms/coding again', 'DELETE', '/persona/arms/coding', undefined, (s) => s === 200);
  await step('DELETE /persona/arms/no-such-role', 'DELETE', '/persona/arms/no-such-role', undefined, (s) => s === 200);
  await step('GET /persona/arms after unbinding', 'GET', '/persona/arms');
  await step('GET /persona with arms bound', 'GET', '/persona');

  // ── isolation: bob's own profile ──
  await bob('PATCH /persona creates his profile', 'PATCH', '/persona', { tone: 'terse' }, (s) => s === 200);
  await bob('POST /persona/facts', 'POST', '/persona/facts', { fact: 'bob only fact' }, (s) => s === 200);
  await bob('PUT /persona/arms/qa', 'PUT', '/persona/arms/qa', { presetId: 'verbose-academic' }, (s) => s === 200);
  await bob('GET /persona', 'GET', '/persona', undefined, (s, d) => s === 200 && d.tone === 'terse');
  await bob('GET /persona/arms', 'GET', '/persona/arms');
  await bob('DELETE /persona/facts/0', 'DELETE', '/persona/facts/0', undefined, (s) => s === 200);
  await step('GET /persona/arms unaffected by bob', 'GET', '/persona/arms');
  await step('GET /persona unaffected by bob', 'GET', '/persona', undefined, (s, d) => s === 200 && d.tone !== 'terse');

  // ── reset ──
  await step('POST /persona/reset', 'POST', '/persona/reset', undefined, (s) => s === 200);
  await step('GET /persona after reset', 'GET', '/persona', undefined, (s, d) => s === 200 && d.name === 'Octipus');
  await step('GET /persona/arms after reset', 'GET', '/persona/arms');
  await bob('POST /persona/reset', 'POST', '/persona/reset', undefined, (s) => s === 200);
  await bob('GET /persona after reset', 'GET', '/persona');
}
