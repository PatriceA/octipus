import { test, expect } from './fixtures/auth';
import { json } from './fixtures/api-stubs';
import { stubGateway } from './fixtures/gateway';

const sessionId = 'recorded-session';
const firstFile = { path: '/work/repo-one/shared.ts', evidenceId: '23', displayPath: 'shared.ts', group: 'repo-one', status: 'modified' };
const secondFile = { ...firstFile, path: '/work/repo-two/shared.ts', evidenceId: '22', group: 'repo-two' };

test('phone session tools search and page recorded files, then review and refresh a repository diff', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await stubGateway(page);
  await page.route('**/api/sessions', route => json(route, 200, { sessions: [
    { id: sessionId, title: 'Recorded session', status: 'active', updatedAt: new Date().toISOString(), messageCount: 1 },
  ] }));
  await page.route(`**/api/sessions/${sessionId}/messages**`, route => json(route, 200, { messages: [] }));
  const fileQueries: Array<{ q: string | null; after: string | null }> = [];
  await page.route(`**/api/sessions/${sessionId}/files?**`, route => {
    const query = new URL(route.request().url()).searchParams;
    if (query.get('path') === secondFile.path) {
      return json(route, 200, { type: 'text', path: secondFile.path, version: 'v1', size: 23, content: 'Second repo source text' });
    }
    expect(query.get('view')).toBe('touched');
    fileQueries.push({ q: query.get('q'), after: query.get('after') });
    if (query.get('q') === 'repo-two' && !query.get('after')) {
      return json(route, 200, { items: [], nextCursor: '24', limited: false });
    }
    const second = query.get('after') === firstFile.evidenceId || query.get('q') === 'repo-two';
    return json(route, 200, { items: [second ? secondFile : firstFile], nextCursor: second ? null : firstFile.evidenceId, limited: false });
  });
  let cleaned = false;
  let outdated = false;
  await page.route(`**/api/sessions/${sessionId}/changes?**`, route => {
    expect(new URL(route.request().url()).searchParams.get('view')).toBe('session');
    if (outdated) return json(route, 200, { isGitRepo: true, changes: [] });
    const items = cleaned ? [firstFile] : [firstFile, secondFile];
    return json(route, 200, { items, nextCursor: null, limited: false });
  });
  await page.route(`**/api/sessions/${sessionId}/changes/diff?**`, route => {
    const query = new URL(route.request().url()).searchParams;
    expect(query.get('view')).toBe('session');
    expect(query.get('path')).toBe(secondFile.path);
    expect(query.get('evidence')).toBe(secondFile.evidenceId);
    return json(route, 200, { path: secondFile.path, status: 'modified', original: 'Previous value', modified: 'Changed second repo', truncated: false });
  });

  await page.goto(`/chat?session=${sessionId}`);
  await page.getByRole('button', { name: 'Session tools', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: 'Session tools' });
  await dialog.getByRole('button', { name: 'Files', exact: true }).click();
  await expect(dialog.getByRole('region', { name: 'repo-one' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Show more', exact: true }).click();
  await expect(dialog.getByRole('region', { name: 'repo-two' })).toBeVisible();
  expect(fileQueries).toContainEqual({ q: '', after: firstFile.evidenceId });
  await dialog.getByRole('searchbox', { name: 'Search session files' }).fill('repo-two');
  await expect(dialog.getByRole('region', { name: 'repo-one' })).toHaveCount(0);
  await expect(dialog.getByRole('region', { name: 'repo-two' })).toBeVisible();
  expect(fileQueries).toContainEqual({ q: 'repo-two', after: '' });
  expect(fileQueries).toContainEqual({ q: 'repo-two', after: '24' });
  await dialog.getByRole('region', { name: 'repo-two' }).getByRole('button', { name: /shared\.ts/ }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.getByText('Second repo source text')).toBeVisible();
  await page.keyboard.press('Escape');

  await page.getByRole('button', { name: 'Session tools', exact: true }).click();
  await dialog.getByRole('button', { name: 'Changes', exact: true }).click();
  await expect(dialog.getByRole('region', { name: 'repo-one' })).toBeVisible();
  await dialog.getByRole('region', { name: 'repo-two' }).getByRole('button', { name: /shared\.ts/ }).click();
  await expect(dialog.getByText('Changed second repo', { exact: false })).toBeVisible();

  // Comments on lines go into the message box as one block.
  await dialog.getByRole('button', { name: 'Comment on removed line 1' }).click();
  await dialog.getByRole('textbox', { name: 'Comment on removed line 1' }).fill('keep this');
  await dialog.getByRole('textbox', { name: 'Comment on removed line 1' }).press('Enter');
  await dialog.getByRole('button', { name: 'Comment on line 1' }).click();
  await dialog.getByRole('textbox', { name: 'Comment on line 1' }).press('Escape');
  await expect(dialog.getByRole('textbox', { name: 'Comment on line 1' })).toHaveCount(0);
  await dialog.getByRole('button', { name: 'Comment on line 1' }).click();
  await dialog.getByRole('textbox', { name: 'Comment on line 1' }).fill('name the repo');
  await dialog.getByRole('button', { name: 'Save comment' }).click();
  await expect(dialog.getByRole('status').filter({ hasText: '2 line comments' })).toBeVisible();
  await dialog.getByRole('button', { name: 'Add to message' }).click();
  await expect(dialog).toHaveCount(0);
  await expect(page.locator('textarea')).toHaveValue([
    'Comments on specific lines:',
    `- ${secondFile.path}, removed line 1: \`Previous value\``,
    '  keep this',
    `- ${secondFile.path}, line 1: \`Changed second repo\``,
    '  name the repo',
  ].join('\n'));

  // A file takes them the same way.
  await page.locator('textarea').fill('');
  await page.getByRole('button', { name: 'Session tools', exact: true }).click();
  await dialog.getByRole('button', { name: 'Files', exact: true }).click();
  await dialog.getByRole('searchbox', { name: 'Search session files' }).fill('repo-two');
  await dialog.getByRole('region', { name: 'repo-two' }).getByRole('button', { name: /shared\.ts/ }).click();
  await page.getByRole('button', { name: 'Comment', exact: true }).click();
  await page.getByRole('button', { name: 'Comment on line 1' }).click();
  await page.getByRole('textbox', { name: 'Comment on line 1' }).fill('shorter');
  await page.getByRole('textbox', { name: 'Comment on line 1' }).press('Enter');
  await page.getByRole('button', { name: 'Add to message' }).click();
  await expect(page.locator('textarea')).toHaveValue(
    `Comments on specific lines:\n- ${secondFile.path}, line 1: \`Second repo source text\`\n  shorter`);
  await page.getByRole('button', { name: 'Session tools', exact: true }).click();
  await dialog.getByRole('button', { name: 'Changes', exact: true }).click();
  await dialog.getByRole('region', { name: 'repo-two' }).getByRole('button', { name: /shared\.ts/ }).click();
  cleaned = true;
  await dialog.getByRole('button', { name: 'Refresh changes' }).click();
  await expect(dialog.getByRole('region', { name: 'repo-two' })).toHaveCount(0);
  await expect(dialog.getByRole('region', { name: 'repo-one' })).toBeVisible();
  outdated = true;
  await dialog.getByRole('button', { name: 'Refresh changes' }).click();
  await expect(dialog.getByRole('alert')).toContainText('Update or restart the Octipus backend');
});
