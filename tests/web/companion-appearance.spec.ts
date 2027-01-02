import type { CompanionAppearance } from '../../src/shared/companion';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const persona = {
  id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
  narration: 'minimal', signaturePhrases: [], userFacts: [],
};

test('preview, save and reload appearance; replies opened from the desktop companion use the saved look', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  let saved: CompanionAppearance = { form: 'pebble', color: 'sea-glass' };
  const writes: CompanionAppearance[] = [];
  await page.route('**/api/persona', route => json(route, 200, { ...persona, appearance: saved }));
  await page.route('**/api/persona/appearance', route => {
    saved = route.request().postDataJSON() as CompanionAppearance;
    writes.push(saved);
    return json(route, 200, { appearance: saved });
  });
  await page.route('**/api/companion/settings', route => json(route, 200, {
    supervisorSessionId: 'sess-1', modelName: 'Supervisor', enabled: true,
  }));
  const reply = 'I saved the project notes.';
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, {
    messages: [{ id: 'companion-reply', role: 'assistant', content: reply, createdAt: new Date().toISOString() }],
  }));
  await page.setViewportSize({ width: 1280, height: 1100 });
  await page.goto('/persona');
  const preview = page.getByTestId('appearance-preview').locator('.octi-companion');
  await page.getByRole('radio', { name: 'Reef', exact: true }).check();
  await page.getByRole('radio', { name: 'Coral', exact: true }).check();
  await expect(preview).toHaveAttribute('data-form', 'ribbon');
  await expect(preview).toHaveAttribute('data-color', 'coral');
  expect(writes).toHaveLength(0);
  await page.getByRole('button', { name: 'Working', exact: true }).click();
  await expect(preview).toHaveAttribute('data-state', 'working');
  await page.getByRole('button', { name: 'Pause preview motion' }).click();
  await expect(preview).toHaveAttribute('data-motion', 'off');
  await page.getByRole('button', { name: 'Save appearance', exact: true }).click();
  await expect(page.getByRole('button', { name: 'Save appearance', exact: true })).toBeDisabled();
  expect(writes).toEqual([{ form: 'ribbon', color: 'coral' }]);
  await expect(preview).toHaveAttribute('data-motion', 'off');
  await page.reload();
  await expect(preview).toHaveAttribute('data-form', 'ribbon');
  await expect(preview).toHaveAttribute('data-color', 'coral');
  await page.locator('[aria-labelledby="companion-appearance-title"]').screenshot({ path: '/tmp/octipus-companion-appearance.png' });
  const bubble = page.getByRole('button', { name: 'Open Octipus companion' });
  await expect(bubble.locator('img')).toHaveAttribute('data-character', 'pebble');
  await bubble.click();
  const companion = page.getByRole('dialog', { name: 'Octipus companion' });
  await companion.getByRole('link', { name: 'Open full chat' }).click();
  await expect(page.locator('[data-chat-session="sess-1"]')).toBeVisible();
  const avatar = page.getByTestId('chat-timeline').locator('[data-role="assistant"]').filter({ hasText: reply }).locator('.octi-companion');
  await expect(avatar).toHaveAttribute('data-form', 'ribbon');
  await expect(avatar).toHaveAttribute('data-color', 'coral');
});

test('failed saves keep the draft, discard restores saved choices, reduced motion and mobile fit', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.route('**/api/persona', route => json(route, 200, { ...persona, appearance: { form: 'pebble', color: 'sea-glass' } }));
  await page.route('**/api/persona/appearance', route => json(route, 409, { error: 'Please retry' }));
  await page.goto('/persona');
  await page.getByRole('group', { name: 'Shape' }).getByRole('radio', { name: 'Inky', exact: true }).check();
  await page.getByRole('radio', { name: 'Lavender', exact: true }).check();
  await page.getByRole('button', { name: 'Save appearance', exact: true }).click();
  await expect(page.getByRole('alert')).toContainText('Could not save appearance');
  const preview = page.getByTestId('appearance-preview').locator('.octi-companion');
  await expect(preview).toHaveAttribute('data-form', 'ink');
  expect(await preview.evaluate(el => el.getAnimations({ subtree: true }).filter(a => a.playState === 'running').length)).toBe(0);
  await page.getByRole('button', { name: 'Discard changes' }).click();
  await expect(preview).toHaveAttribute('data-form', 'pebble');
  await expect(preview).toHaveAttribute('data-color', 'sea-glass');
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
});


test('the device character stays consistent from the picker to the bubble and personal chat', async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await page.addInitScript(() => localStorage.getItem('octipus-desktop-companion') || localStorage.setItem('octipus-desktop-companion', JSON.stringify({ version: 0, state: { character: 'account', motion: false } })));
  await page.route('**/api/persona', route => json(route, 200, { ...persona, appearance: { form: 'ribbon', color: 'coral' } }));
  await page.route('**/api/sessions/sess-1/messages**', route => json(route, 200, {
    messages: [{ id: 'existing-reply', role: 'assistant', content: 'Release notes are ready.', createdAt: new Date().toISOString() }],
  }));
  await page.goto('/settings?tab=appearance');
  const character = page.getByRole('group', { name: 'Character on this device' });
  const bubble = page.getByRole('button', { name: 'Open Octipus companion' }).locator('img');
  await expect(character.getByRole('radio')).toHaveCount(3);
  await expect(character.getByRole('radio', { name: 'Saved appearance' })).toHaveCount(0);
  await expect(character.getByRole('radio', { name: 'Pebble' })).toBeChecked();
  await expect(bubble).toHaveAttribute('src', '/desktop-companion/pebble/still.png');
  await character.getByRole('radio', { name: 'Pip', exact: true }).check();
  await expect(bubble).toHaveAttribute('src', '/desktop-companion/pip/still.png');

  await page.goto('/chat?session=sess-1');
  const reply = page.getByTestId('chat-timeline').locator('[data-role="assistant"]').filter({ hasText: 'Release notes are ready.' });
  await expect(reply.locator('img.octi-companion')).toHaveAttribute('src', '/desktop-companion/pip/still.png');
  await expect(bubble).toHaveAttribute('src', '/desktop-companion/pip/still.png');

  await page.goto('/settings?tab=appearance');
  await character.getByRole('radio', { name: 'Inky' }).check();
  await expect(bubble).toHaveAttribute('data-character', 'inky');
});
