import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

for (const status of ['failed', 'tool_error']) {
  test(`a worker's ${status} completion is available in session activity`, async ({ authenticatedPage: page }) => {
    const gateway = await stubGateway(page);
    await page.goto('/chat?session=sess-1');
    await expect.poll(() => gateway.sent.some(message => message.type === 'subscribe' && message.resources?.includes('chat:inbox'))).toBe(true);

    const worker = { nodeId: 'qa-worker', kind: 'agent', role: 'qa', model: 'qa-model' };
    gateway.event('swarm.node_spawned', worker, 'sess-1');
    const strip = page.getByRole('region', { name: 'Chat activity' });
    await expect(strip.getByRole('status')).toContainText('Working · qa');
    await strip.getByRole('button', { name: 'View activity' }).click();
    const inspector = page.getByRole('dialog', { name: 'Session tools' }).getByRole('region', { name: 'Agent activity' });
    await expect(inspector.getByText('qa-model')).toBeVisible();

    gateway.event('swarm.node_completed', { ...worker, status, error: 'QA exited' }, 'sess-1');
    await expect(inspector.getByText('Failed', { exact: true })).toBeVisible();
    await inspector.getByText('qa-model').click();
    await expect(inspector.getByText('QA exited')).toBeVisible();
    await expect(page.getByText('Swarm Tree', { exact: false })).toHaveCount(0);
  });
}
