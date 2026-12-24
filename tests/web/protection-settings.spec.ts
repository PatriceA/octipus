import type { Page } from '@playwright/test';
import { MODULES } from '../../src/modules';
import { json } from './fixtures/api-stubs';
import { expect, test } from './fixtures/auth';

/** Settings → Modules → Protection levels: what it needs, and which local model it uses. */

const READY = { localModel: 'qwen-local', localModels: ['qwen-local', 'gemma-local'], preferred: null as string | null, externalConfidential: false, missing: null as string | null };
const MISSING = 'Protection needs a local model, and no local model is set up.';

async function openModules(page: Page, on: boolean, status: typeof READY | (Omit<typeof READY, 'localModel'> & { localModel: null })): Promise<void> {
  const modules = MODULES.map(module => ({ ...module, requiredBy: [], on: module.id === 'protection' && on, ...(module.id === 'protection' && status.missing && { blocked: status.missing }) }));
  await page.route('**/api/modules', route => json(route, 200, { modules, enabled: on ? ['protection'] : [], capabilities: [], protection: status }));
  await page.goto('/settings?tab=modules');
}

test('protection cannot be switched on without a local model, and says where to set one up', async ({ authenticatedPage: page }) => {
  await openModules(page, false, { ...READY, localModel: null, localModels: [], missing: MISSING });
  await expect(page.getByRole('checkbox', { name: /Protection/ })).toBeDisabled();
  await expect(page.getByText(MISSING)).toBeVisible();
  await expect(page.getByRole('link', { name: 'Open Models' })).toHaveAttribute('href', '/models');
});

test('an install that lost its local model can still switch protection off', async ({ authenticatedPage: page }) => {
  await openModules(page, true, { ...READY, localModel: null, localModels: [], missing: MISSING });
  await expect(page.getByText(/Confidential content is refused until this is fixed/)).toBeVisible();
  await expect(page.getByRole('checkbox', { name: /Protection/ })).toBeEnabled();
});

test('the owner picks the local model and whether it anonymizes for the external one', async ({ authenticatedPage: page }) => {
  const status = { ...READY };
  const saved: Array<[string, unknown]> = [];
  await openModules(page, true, status);
  await page.route('**/api/settings/protection.*', route => {
    const key = decodeURIComponent(new URL(route.request().url()).pathname.split('/').pop() ?? '');
    const { value } = route.request().postDataJSON() as { value: unknown };
    saved.push([key, value]);
    if (key === 'protection.localModel') { status.preferred = value as string; status.localModel = value as string; }
    if (key === 'protection.remoteAtLevel3') status.externalConfidential = value as boolean;
    return json(route, 200, { key, value });
  });
  const model = page.getByLabel('Local model for protected content');
  await expect(model.locator('option').first()).toHaveText('Automatic (now qwen-local)');
  await model.selectOption('gemma-local');
  await expect(page.getByText('Strictly confidential content always stays on gemma-local.')).toBeVisible();
  await page.getByRole('radio', { name: /Anonymize, then use the external model/ }).click();
  await expect(page.getByRole('radio', { name: /Anonymize, then use the external model/ })).toBeChecked();
  expect(saved).toEqual([['protection.localModel', 'gemma-local'], ['protection.remoteAtLevel3', true]]);
});
