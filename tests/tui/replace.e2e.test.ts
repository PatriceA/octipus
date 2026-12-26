/** Editing an earlier message in a real terminal: pick it, change it in the composer, send it in its place. */
import { afterEach, describe, expect, test } from 'vitest';
import { KEY, TuiHarness } from './harness';

let tui: TuiHarness | undefined;
afterEach(async () => { await tui?.stop(); tui = undefined; });

const SESSION = 'cccccccc-0000-4000-8000-000000000000';
const at = '2026-12-26T10:00:00.000Z';
const CHAT = [
  { id: 'aaaaaaaa-0000-4000-8000-000000000001', role: 'user', content: 'Which cats purr?' },
  { id: 'aaaaaaaa-0000-4000-8000-000000000002', role: 'assistant', content: 'Most small cats do.' },
  { id: 'aaaaaaaa-0000-4000-8000-000000000003', role: 'user', content: 'And lions?' },
  { id: 'aaaaaaaa-0000-4000-8000-000000000004', role: 'assistant', content: 'Lions roar instead.' },
];

describe.skipIf(process.platform === 'win32')('/edit in a real terminal', () => {
  test('the changed message takes the place of the old one and what followed', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 28, ['--session', SESSION], {
      commandResults: { history: { result: '…', data: CHAT.map(message => ({ ...message, at })) } },
      http: () => ({ body: { messages: CHAT.map(message => ({ ...message, createdAt: at })), hasMore: false } }),
    });
    await tui.waitFor('Lions roar instead.');
    tui.send('/edit\r');
    await tui.waitFor('Edit a message 2/2');
    await tui.saveScreen('edit-picker');
    tui.send('purr');
    await tui.waitFor('Edit a message 1/2');
    tui.send(KEY.Enter);
    await tui.waitFor('Editing an earlier message');
    await tui.saveScreen('edit-composer');
    tui.send(' Name three.\r');
    await tui.waitFor('Editing an earlier message', true);
    expect(tui.commands).toContainEqual(expect.objectContaining({ type: 'chat.send', sessionId: SESSION, content: 'Which cats purr? Name three.', replaces: CHAT[0]?.id }));
    tui.event('chat.rewound', { messageId: CHAT[0]?.id, turnId: tui.latestTurnId() }, SESSION);
    await tui.waitFor('Lions roar instead.', true);
    tui.event('chat.response', { response: { response: 'Cheetahs, ocelots and house cats.' } }, SESSION);
    await tui.waitFor('Cheetahs, ocelots and house cats.');
    expect(await tui.text()).toContain('Which cats purr? Name three.');
    expect(await tui.text()).not.toContain('Most small cats do.');
    await tui.saveScreen('edit-answered');
  });
});
