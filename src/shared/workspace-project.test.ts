import { expect, test } from 'vitest';
import { unsavedParts, workspaceProjectDraftSchema, workspaceProjectSchema, workspaceProjectUpdate, type WorkspaceProject } from './workspace-project';

const app = { rootPath: '/srv/app', name: 'app', baseBranch: null, isDefault: true, available: true, reason: null };
const docs = { rootPath: '/srv/docs', name: 'docs', baseBranch: 'main', isDefault: false, available: false, reason: 'The folder does not exist' };
const project: WorkspaceProject = { workspaceId: 'w1', instructions: 'Use tabs.', revision: 3, updatedAt: '2026-12-26T10:00:00.000Z', repos: [app, docs] };

test('a saved and a never saved project are read', () => {
  expect(workspaceProjectSchema.parse(project)).toEqual(project);
  const none = { workspaceId: 'w1', instructions: '', revision: 0, updatedAt: null, repos: [] };
  expect(workspaceProjectSchema.parse(none)).toEqual(none);
});

test.each([{}, { ...project, revision: null }, { ...project, repos: [{ ...app, available: undefined }] }])('an answer of another shape is refused', answer => {
  expect(workspaceProjectSchema.safeParse(answer).success).toBe(false);
});

test('a save sends only what was changed', () => {
  expect(workspaceProjectUpdate({ revision: 3, instructions: '' })).toEqual({ expectedRevision: 3, instructions: '' });
  expect(workspaceProjectUpdate({ revision: 3, repos: [{ ...app, baseBranch: ' dev ' }, { ...docs, baseBranch: '  ' }] })).toEqual({
    expectedRevision: 3,
    repos: [{ rootPath: '/srv/app', baseBranch: 'dev', isDefault: true }, { rootPath: '/srv/docs', baseBranch: null, isDefault: false }],
  });
});

test('a part that equals what is saved is no unsaved change', () => {
  expect(unsavedParts(null, project)).toBeNull();
  // Whether a folder is available is not the user's change.
  expect(unsavedParts({ revision: 2, instructions: 'Use tabs.', repos: [app, { ...docs, available: true, reason: null }] }, project)).toBeNull();
  expect(unsavedParts({ revision: 3, instructions: 'Use spaces.', repos: [app, docs] }, project)).toEqual({ revision: 3, instructions: 'Use spaces.' });
  expect(unsavedParts({ revision: 3, repos: [app] }, project)).toEqual({ revision: 3, repos: [app] });
});

test('a draft keeps its shape on this device', () => {
  const draft = { revision: 3, instructions: 'Use spaces.', repos: [docs] };
  expect(workspaceProjectDraftSchema.parse(JSON.parse(JSON.stringify(draft)))).toEqual(draft);
  expect(workspaceProjectDraftSchema.safeParse({ instructions: 'x' }).success).toBe(false);
});
