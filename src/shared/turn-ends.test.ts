/** Which end of a turn means what: a command's answer, a program's turn, and the same answer twice. */
import { expect, test } from 'vitest';
import { reconcileChatMessages } from './chat-reconciliation';
import { emptyPresence, reducePresence, workingSessions } from './companion-presence';
import type { GatewayEvent } from './gateway-protocol';

const event = (type: string, payload: unknown): GatewayEvent => ({ id: 'e1', type, source: 'test', userId: 'u1', sessionId: 's1', timestamp: 5, payload }) as GatewayEvent;
const working = reducePresence(emptyPresence(0), event('rootAgent.status', {}), 1).state;

test("a command's answer ends no turn and tells nobody", () => {
  const answer = event('chat.response', { control: true, turnId: 't2', response: { response: 'Status: working' } });
  expect(reducePresence(working, answer, 2)).toEqual({ state: working, moment: null });
});

test.each(['chat.response', 'chat.error'])("a program's turn that ends with %s is over, without a notification", type => {
  const { state, moment } = reducePresence(working, event(type, { oneShot: true, response: { response: 'Case 1 passed' }, error: 'no' }), 2);
  expect(moment).toBeNull();
  expect(workingSessions(state, 2)).toEqual([]);
  expect(state.last).toBeNull();
  // The same end without the mark is told.
  expect(reducePresence(working, event(type, { response: { response: 'Case 1 passed' }, error: 'no' }), 2).moment).not.toBeNull();
});

test('a live answer is replaced by its own stored row, not by an equal one', () => {
  const at = (seconds: number) => new Date(Date.UTC(2026, 11, 20, 10, 0, seconds));
  const first = { id: 'row-1', role: 'assistant', content: 'Done.', timestamp: at(1) };
  const second = { id: 'row-2', role: 'assistant', content: 'Done.', timestamp: at(20) };
  const live = { id: 'gw-e2', messageId: 'row-2', role: 'assistant', content: 'Done.', timestamp: at(21) };
  const ids = (rows: { id: string }[]) => rows.map(row => row.id);
  // The history was read before the second one was stored, then after.
  expect(ids(reconcileChatMessages([first], [live]))).toEqual(['row-1', 'gw-e2']);
  expect(ids(reconcileChatMessages([first, second], [live]))).toEqual(['row-1', 'row-2']);
  // An unnamed answer never takes the row a named one stands for.
  const unnamed = { id: 'gw-e1', role: 'assistant', content: 'Done.', timestamp: at(2) };
  expect(ids(reconcileChatMessages([second], [unnamed, live]))).toEqual(['gw-e1', 'row-2']);
});
