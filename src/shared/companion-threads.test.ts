/** The thread list takes the three kinds the server sends, and says no to one it does not know. */
import { expect, test } from 'vitest';
import { companionThreadsSchema, needsYouSchema, startedThreadSchema } from './companion-threads';

const row = (kind: string) => ({
  id: 't1', kind, title: 'Fix the login', group: 'working', queued: true, activity: 'Waiting for another thread to finish.',
  sessionId: 's1', sessions: [{ id: 's1', title: 'Fix the login' }], finishedAt: null, updatedAt: '2026-12-26T10:00:00.000Z',
});
const list = (kind: string) => ({ observedAt: '2026-12-26T10:00:00.000Z', threads: [row(kind)], total: 1, limit: 50, warnings: [] });

test.each(['goal', 'thread', 'chat'])('a %s is a thread in the list and in Needs you', kind => {
  expect(companionThreadsSchema.parse(list(kind)).threads[0]?.kind).toBe(kind);
  expect(needsYouSchema.parse({ items: [{ ...row(kind), workspaceId: 'w1' }], warnings: [] }).items[0]?.kind).toBe(kind);
});

test('an unknown kind is refused', () => {
  expect(companionThreadsSchema.safeParse(list('pipeline')).success).toBe(false);
});

test('a started thread has a session to open', () => {
  const answer = { id: 't1', sessionId: 's1', actionId: 'a1', title: 'Fix the login', state: 'queued', revision: 0 };
  expect(startedThreadSchema.parse(answer)).toEqual({ id: 't1', sessionId: 's1', title: 'Fix the login' });
  expect(startedThreadSchema.safeParse({ ...answer, sessionId: null }).success).toBe(false);
});
