import { expect, test } from 'vitest';
import { deletionAnswerSchema, deletionsSchema, isDeleted, isWorkspaceName, workspaceDeletionSchema } from './workspace-deletion';

const deletion = {
  workspaceId: 'w1',
  name: 'Work',
  digest: 'ab12',
  counts: [{ kind: 'chats', count: 12 }, { kind: 'something newer', count: 1 }],
  files: { count: 40, bytes: 123456, complete: true },
  stays: [{ kind: 'repository', label: '/home/me/api' }, { kind: 'global_entries', count: 3 }, { kind: 'audit_history' }],
  running: { chats: 1, agents: 2, pipelines: 0, jobs: 0, scans: 0, companion: false },
};

test('what a deletion does is read, also a kind this page does not know', () => {
  expect(workspaceDeletionSchema.parse(deletion)).toEqual(deletion);
});

test.each([{}, { ...deletion, digest: undefined }, { ...deletion, counts: [{ kind: 'chats' }] }, { ...deletion, stays: undefined }])('an answer that does not say everything is refused', answer => {
  expect(workspaceDeletionSchema.safeParse(answer).success).toBe(false);
});

test('how far it is and what it would do are told apart', () => {
  const progress = { workspaceId: 'w1', name: 'Work', state: 'cleaning', left: ['/a'], failing: false };
  expect(deletionAnswerSchema.parse(progress)).toEqual(progress);
  expect(deletionAnswerSchema.parse(deletion)).toEqual(deletion);
  for (const answer of [{ success: true }, { ...progress, state: 'moon' }, { ...progress, left: undefined }]) expect(deletionAnswerSchema.safeParse(answer).success).toBe(false);
  expect(deletionsSchema.parse({ workspaces: [] })).toEqual({ deletions: [] });
});

test('it is only gone once its entries are', () => {
  expect((['stopping', 'deleting', 'cleaning', 'done'] as const).map(state => isDeleted({ state }))).toEqual([false, false, true, true]);
});

test('the name is compared exactly, without the spaces around it', () => {
  expect(isWorkspaceName(' Work ', 'Work')).toBe(true);
  for (const typed of ['work', 'Wor', '', ' ']) expect(isWorkspaceName(typed, 'Work')).toBe(false);
  expect(isWorkspaceName('', ' ')).toBe(false);
});
