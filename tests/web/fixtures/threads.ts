import type { Page } from '@playwright/test';
import type { CompanionThread, CompanionThreads } from '../../../src/shared/companion-threads';
import { json } from './api-stubs';

/** One line of the project home's thread list. */
export function thread(id: string, group: CompanionThread['group'], more: Partial<CompanionThread> = {}): CompanionThread {
  return {
    id, kind: 'chat', title: id, group, queued: false, activity: 'No active run is recorded.', sessionId: `session-${id}`,
    sessions: [{ id: `session-${id}`, title: id }], finishedAt: null, updatedAt: '2026-12-20T10:00:00.000Z', ...more,
  };
}

export function threadList(threads: CompanionThread[], more: Partial<CompanionThreads> = {}): CompanionThreads {
  return { observedAt: new Date().toISOString(), threads, total: threads.length, limit: 50, warnings: [], ...more };
}

/** The user's own workspaces: the default, and the selected project. */
export async function openProject(page: Page) {
  const own = (id: string, name: string, isDefault: boolean) => ({
    id, name, slug: name.toLowerCase(), isDefault, userId: 'e2e-user-id', createdAt: '2026-12-01T00:00:00Z', updatedAt: '2026-12-01T00:00:00Z',
  });
  await page.route('**/api/me/workspaces', route => json(route, 200, { workspaces: [own('ws-1', 'Default', true), own('ws-solar', 'Solar map', false), own('ws-garden', 'Garden', false)] }));
  await page.addInitScript(() => {
    if (!localStorage.getItem('octipus.activeWorkspace')) localStorage.setItem('octipus.activeWorkspace', 'ws-solar');
  });
}
