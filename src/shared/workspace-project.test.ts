import { expect, test } from 'vitest';
import { unsavedParts, workspaceModelOptionsSchema, workspaceProjectDraftSchema, workspaceProjectSchema, workspaceProjectUpdate, type WorkspaceProject } from './workspace-project';

const app = { rootPath: '/srv/app', name: 'app', baseBranch: null, isDefault: true, available: true, reason: null };
const docs = { rootPath: '/srv/docs', name: 'docs', baseBranch: 'main', isDefault: false, available: false, reason: 'The folder does not exist' };
const build = { scope: 'topic' as const, name: 'build', slot: 'primary' as const, modelName: 'opus', available: true, reason: null };
const writer = { scope: 'role' as const, name: 'writing', slot: 'primary' as const, modelName: 'gone', available: false, reason: "The model 'gone' is turned off." };
const project: WorkspaceProject = { workspaceId: 'w1', instructions: 'Use tabs.', revision: 3, updatedAt: '2026-12-26T10:00:00.000Z', repos: [app, docs], models: [build, writer] };

test('a saved and a never saved project are read', () => {
  expect(workspaceProjectSchema.parse(project)).toEqual(project);
  const none = { workspaceId: 'w1', instructions: '', revision: 0, updatedAt: null, repos: [], models: [] };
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

test('models are sent without what the server found out about them, in any order', () => {
  expect(workspaceProjectUpdate({ revision: 3, models: [writer] })).toEqual({ expectedRevision: 3, models: [{ scope: 'role', name: 'writing', slot: 'primary', modelName: 'gone' }] });
  expect(unsavedParts({ revision: 3, models: [{ ...writer, available: true, reason: null }, build] }, project)).toBeNull();
  expect(unsavedParts({ revision: 3, models: [build] }, project)).toEqual({ revision: 3, models: [build] });
  // None is a change too: every general setting applies again.
  expect(unsavedParts({ revision: 3, models: [] }, project)).toEqual({ revision: 3, models: [] });
});

test('a general setting may be missing', () => {
  const options = { topics: [{ topic: 'build', label: 'Build', primary: 'opus', backup: null, executor: null, slots: ['primary', 'backup', 'executor'] }], roles: [{ role: 'coding', topic: 'build' }], models: [] };
  expect(workspaceModelOptionsSchema.parse(options)).toEqual(options);
  expect(workspaceModelOptionsSchema.safeParse({ ...options, models: undefined }).success).toBe(false);
});

test('a draft keeps its shape on this device', () => {
  const draft = { revision: 3, instructions: 'Use spaces.', repos: [docs], models: [writer] };
  expect(workspaceProjectDraftSchema.parse(JSON.parse(JSON.stringify(draft)))).toEqual(draft);
  expect(workspaceProjectDraftSchema.safeParse({ instructions: 'x' }).success).toBe(false);
});
