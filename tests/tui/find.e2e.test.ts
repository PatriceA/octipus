/** `/find` in a real terminal: a message in another chat, opened there. */
import { afterEach, describe, expect, test } from 'vitest';
import { KEY, TuiHarness } from './harness';

let tui: TuiHarness | undefined;
afterEach(async () => { await tui?.stop(); tui = undefined; });

const OTHER = 'cccccccc-0000-4000-8000-000000000000';
const at = '2026-12-26T10:00:00.000Z';
const CHAT = Array.from({ length: 150 }, (_, n) => ({ id: `m${n}`, role: n % 2 ? 'assistant' : 'user', content: `Line ${n} of the trip` }));

describe.skipIf(process.platform === 'win32')('/find in a real terminal', () => {
  test('the message found is at the top of its chat, older turns loaded', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 28, [], {
      commandResults: { history: { result: '…', data: CHAT.slice(-50).map(message => ({ ...message, at })) } },
      http: path => path.startsWith('/sessions/search')
        ? { body: { hasMore: false, results: [{ session: { id: OTHER, title: 'Lisbon', updatedAt: at }, count: 1, messages: [{ id: 'm42', role: 'user', createdAt: at, snippet: [{ text: 'Line 42 of the ', match: false }, { text: 'trip', match: true }] }] }] } }
        : { body: { messages: CHAT.slice(0, 100).map(message => ({ ...message, createdAt: at })), hasMore: false } },
    });
    await tui.waitFor('Welcome to Octipus');
    tui.send('/find trip\r');
    await tui.waitFor('Line 42 of the trip');
    await tui.saveScreen('find-picker');
    tui.send(KEY.Enter);
    await tui.waitFor('The message found is at the top');
    await tui.waitFor('Line 43 of the trip');
    const screen = await tui.text();
    expect(screen).toContain('Line 42 of the trip');
    expect(screen).not.toContain('Line 41 of the trip');
    expect(screen).not.toContain('Line 149 of the trip');
    await tui.saveScreen('find-opened');
  });
});
