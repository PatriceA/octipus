import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const change = (id: string, kind: string, summary: string) => ({ id, kind, summary, createdAt: new Date().toISOString(), undone: false });

test('a conversation shows what changed, undoes it, and says why when it cannot', async ({ authenticatedPage: page }) => {
  const changes = [change('c1', 'memory_added', 'Remembered: prefers tabs'), change('c2', 'skill', 'Updated the skill: Indentation')];
  const undone: string[] = [];
  await stubGateway(page);
  await page.route('**/api/sessions/s1/self-changes', route => json(route, 200, { changes }));
  await page.route('**/api/sessions/s1/self-changes/*/undo', route => {
    const id = new URL(route.request().url()).pathname.split('/').at(-2) ?? '';
    undone.push(id);
    if (id === 'c2') return json(route, 409, { error: 'It has changed since, so it was left as it is' });
    changes[0].undone = true;
    return json(route, 200, { undone: true });
  });
  await page.goto('/chat?session=s1');

  const lines = page.getByTestId('self-change');
  await expect(lines).toHaveCount(2);
  const memory = lines.filter({ hasText: 'prefers tabs' });
  await expect(memory.getByRole('link', { name: 'View' })).toHaveAttribute('href', '/memory');
  await memory.getByRole('button', { name: 'Undo' }).click();
  await expect(memory).toContainText('Undone');
  await expect(memory.getByRole('button', { name: 'Undo' })).toHaveCount(0);

  const skill = lines.filter({ hasText: 'Indentation' });
  await skill.getByRole('button', { name: 'Undo' }).click();
  await expect(skill.getByRole('alert')).toContainText('It has changed since');
  expect(undone).toEqual(['c1', 'c2']);
});
