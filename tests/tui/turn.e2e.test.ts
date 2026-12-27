/** Esc stops the running turn; messages typed during it wait in the server's queue, above the composer, and run when it ends. */
import { afterEach, describe, expect, test } from 'vitest';
import { KEY, TuiHarness } from './harness';

/** These queue messages typed during a turn: Enter queues (the default steers, see the steering test). */
const QUEUE = { files: { '.octipus/tui.json': '{ "followUp": "queue" }' } };
let tui: TuiHarness | undefined;
afterEach(async () => { await tui?.stop(); tui = undefined; });

const chats = (h: TuiHarness) => h.commands.filter(command => command.type === 'chat.send');

describe.skipIf(process.platform === 'win32')('turn control in a real terminal', () => {
  test('typing during a turn queues it on the server, visibly; the turn ending starts it as its own turn', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 24, [], QUEUE);
    await tui.waitFor('connected');
    tui.send('first question'); tui.send(KEY.Enter);
    await tui.waitFor('A streaming reply');
    tui.send('second question'); tui.send(KEY.Enter);
    await tui.waitFor('⧗ queued 1 · second question');
    const rows = (await tui.text()).split('\n');
    // Above the composer, below the transcript.
    const queued = rows.findIndex(row => row.includes('⧗ queued 1'));
    expect(rows.findIndex(row => row.includes('sent when the turn ends'))).toBe(queued + 1);
    // Sent at once to wait in the server's queue, not held here.
    expect(chats(tui).at(-1)).toMatchObject({ content: 'second question', mode: 'queue' });
    expect(tui.started).toEqual(['first question']);
    tui.event('chat.response', { response: 'First answer.' });
    await tui.waitFor('⧗ queued', true);
    await tui.waitFor('│ second question');
    expect(tui.started).toEqual(['first question', 'second question']);
    expect(chats(tui)).toHaveLength(2);
  });

  test('Esc stops the turn by its root agent, returns the queued message, and a second Esc clears the draft', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 24, [], QUEUE);
    await tui.waitFor('connected');
    tui.send('long task'); tui.send(KEY.Enter);
    await tui.waitFor('A streaming reply');
    tui.event('agent.spawned', { agentId: 'root-1', role: 'general', root: true, model: 'fixture-model' });
    tui.send('follow-up'); tui.send(KEY.Enter);
    await tui.waitFor('⧗ queued 1 · follow-up');
    tui.send(KEY.Esc);
    await tui.waitFor('Stopping the turn (Esc)');
    expect(tui.commands).toContainEqual({ type: 'agent.stop', agentId: 'root-1' });
    await tui.waitFor('back in the composer');
    await tui.waitFor('⧗ queued', true);
    tui.event('agent.stopped', { agentId: 'root-1' });
    await new Promise(resolve => setTimeout(resolve, 100));
    // The stop dropped it on the server: it never ran.
    expect(tui.started).toEqual(['long task']);
    expect((await tui.text()).split('\n').some(row => row.includes('follow-up') && !row.includes('│'))).toBe(true);
    tui.send(KEY.Esc);
    await tui.waitFor('follow-up', true);
  });

  test('by default Enter steers the running turn; the read receipt clears the note', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 24);
    await tui.waitFor('connected');
    tui.send('first question'); tui.send(KEY.Enter);
    await tui.waitFor('A streaming reply');
    const sessionId = chats(tui)[0]?.sessionId;
    tui.send('use the other file'); tui.send(KEY.Enter);
    await tui.waitFor('Steer · waiting to be read');
    expect(chats(tui).at(-1)).toMatchObject({ content: 'use the other file', mode: 'steer' });
    tui.frame({ type: 'chat.delivery', sessionId, turnId: chats(tui).at(-1)?.turnId, outcome: 'steered' });
    tui.event('chat.steering', { stage: 'read', count: 1 }, sessionId as string);
    await tui.waitFor('Sent mid-turn: the agent read it');
    await tui.waitFor('waiting to be read', true);
    // Alt+Enter does the other one: it waits for the turn.
    tui.send('then summarise'); tui.send('\x1b\r');
    await tui.waitFor('⧗ queued 1 · then summarise');
    expect(chats(tui).at(-1)).toMatchObject({ content: 'then summarise', mode: 'queue' });
    expect(tui.started).toEqual(['first question']);
  });

  test('a queued message clicked goes back into the composer and is not sent', async () => {
    tui = await TuiHarness.start('src/tui-pi/index.ts', 100, 24, [], QUEUE);
    await tui.waitFor('connected');
    tui.send('first'); tui.send(KEY.Enter);
    await tui.waitFor('A streaming reply');
    tui.send('second with a tpyo'); tui.send(KEY.Enter);
    await tui.waitFor('⧗ queued 1');
    const row = (await tui.text()).split('\n').findIndex(line => line.includes('⧗ queued 1')) + 1;
    tui.send(`\x1b[<0;5;${row}M\x1b[<0;5;${row}m`);
    await tui.waitFor('⧗ queued', true);
    // The server dropped its row.
    expect(tui.commands.filter(c => c.type === 'chat.queue.cancel')).toHaveLength(1);
    tui.event('chat.response', { response: 'Done.' });
    await tui.waitFor('Done.');
    await new Promise(resolve => setTimeout(resolve, 100));
    expect(tui.started).toEqual(['first']);
    expect(await tui.text()).toContain('second with a tpyo');
  });
});
