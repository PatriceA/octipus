import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';
import { stubGateway } from './fixtures/gateway';

const persona = {
  id: 'octipus', presetId: 'octipus', name: 'Sparkle', pronouns: 'they/them', tone: 'playful',
  narration: 'minimal', signaturePhrases: [], userFacts: [], appearance: { form: 'pebble', color: 'sea-glass' },
};

test.beforeEach(async ({ authenticatedPage: page }) => {
  await stubGateway(page);
  await page.route('**/api/persona', route => json(route, 200, persona));
});

test('an idle studio character blinks now and then and rests in between', async ({ authenticatedPage: page }) => {
  await page.clock.install();
  await page.goto('/settings?tab=appearance');
  await page.getByRole('group', { name: 'Character on this device' }).getByRole('radio', { name: 'Pip', exact: true }).check();
  const bubble = page.getByRole('button', { name: 'Open Octipus companion' }).locator('img');
  await expect(bubble).toHaveAttribute('src', '/desktop-companion/pip/still.png');
  await expect.poll(async () => { await page.clock.runFor(1000); return bubble.getAttribute('src'); }, { intervals: [50] })
    .toBe('/desktop-companion/pip/idle.webp');
  await page.clock.runFor(2800);
  await expect(bubble).toHaveAttribute('src', '/desktop-companion/pip/still.png');
});

test('a new presence moment plays one beat, and the avatar leans toward the pointer', async ({ authenticatedPage: page }) => {
  await page.goto('/persona');
  const preview = page.getByTestId('appearance-preview').locator('.octi-companion');
  // Off screen it holds still.
  await preview.scrollIntoViewIfNeeded();
  await expect(preview).not.toHaveAttribute('data-beat');
  await expect(preview).toHaveAttribute('data-follow', '');
  let x = 1200;
  await expect.poll(async () => {
    await page.mouse.move(x--, 300);
    return preview.evaluate(el => (el as HTMLElement).style.getPropertyValue('--companion-lean'));
  }).toMatch(/^[1-9].*deg$/);
  await page.getByRole('button', { name: 'Waiting', exact: true }).click();
  await expect(preview).toHaveAttribute('data-beat', 'curious');
  await expect(preview).not.toHaveAttribute('data-beat');
});

test('reduced motion means no beat, no blink and no lean', async ({ authenticatedPage: page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' });
  await page.goto('/persona');
  const preview = page.getByTestId('appearance-preview').locator('.octi-companion');
  // Off screen it holds still.
  await preview.scrollIntoViewIfNeeded();
  await page.getByRole('button', { name: 'Waiting', exact: true }).click();
  await page.mouse.move(1200, 300);
  await expect(preview).toHaveAttribute('data-state', 'waiting');
  await expect(preview).not.toHaveAttribute('data-beat');
  await expect(preview).not.toHaveAttribute('data-follow');
  await expect(preview).toHaveAttribute('data-motion', 'off');
});
