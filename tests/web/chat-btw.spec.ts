import { selectChatSession } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

/** `/btw`: a side question, answered in a card above the composer. */
test('/btw asks beside the conversation and shows the answer in a card', async ({ authenticatedPage: page }) => {
  const gateway = await stubGateway(page);
  await page.route('**/api/sessions/sess-1/messages**', route => route.fulfill({ json: { messages: [] } }));
  await page.goto('/chat');
  await selectChatSession(page, 'sess-1');
  await expect.poll(() => gateway.subscribed()).toBe(1);
  const input = page.getByPlaceholder(/send a message/i).first();

  await input.fill('/btw which port is Postgres on?');
  await input.press('Enter');
  const card = page.getByRole('region', { name: 'Side question' });
  await expect(card).toContainText('Answering…');
  await expect.poll(() => gateway.sent.find(m => m.type === 'chat.interject'))
    .toMatchObject({ sessionId: 'sess-1', content: 'which port is Postgres on?', aside: true });
  expect(gateway.sent.some(m => m.type === 'chat.send')).toBe(false);
  await expect(page.locator('.chat-user-bubble')).toHaveCount(0);

  gateway.send({ type: 'chat.aside', sessionId: 'sess-1', question: 'which port is Postgres on?', answer: 'Port `5432`.' });
  await expect(card).toContainText('Port 5432.');
  await page.getByRole('button', { name: 'Close side question' }).click();
  await expect(card).toHaveCount(0);
  // A closed card does not come back with a late answer.
  gateway.send({ type: 'chat.aside', sessionId: 'sess-1', question: 'which port is Postgres on?', answer: 'Port 5432.' });

  await input.fill('/btw');
  await input.press('Escape');
  await input.press('Enter');
  await expect(card).toContainText('Type your question after /btw.');
  await expect(input).toHaveValue('/btw');
});
