import AxeBuilder from '@axe-core/playwright';
import { test, expect, stubTab } from './fixtures/auth';

for (const theme of ['light', 'dark']) {
  test(`${theme} theme persists across navigation and sign-in with readable settings`, async ({ authenticatedPage: page }) => {
    await page.emulateMedia({ reducedMotion: 'reduce' });
    await page.goto('/settings?tab=appearance');
    await page.getByLabel('Display mode').selectOption(theme);
    await expect(page.locator('html')).toHaveClass(theme === 'dark' ? /dark/ : /^(?!.*dark)/);
    await page.reload();
    await expect(page.getByLabel('Display mode')).toHaveValue(theme);
    for (const path of ['/settings', '/settings?tab=integrations', '/login']) {
      await page.goto(path);
      await expect(page.locator('html')).toHaveClass(theme === 'dark' ? /dark/ : /^(?!.*dark)/);
      await expect(page.locator('body')).toHaveCSS('color', theme === 'dark' ? 'rgb(224, 233, 237)' : 'rgb(32, 50, 61)');
      if (path === '/login') await expect(page.getByPlaceholder('alice')).toBeVisible();
      else await expect(page.getByRole('heading', { name: path === '/settings' ? 'Settings' : 'Integrations', exact: true })).toBeVisible();
      const result = await new AxeBuilder({ page }).include(path === '/login' ? 'body' : 'main').withRules(['color-contrast']).analyze();
      expect(result.violations, JSON.stringify(result.violations.map(v => ({ help: v.help, nodes: v.nodes.map(n => n.target) })))).toEqual([]);
    }
  });
}

test('device theme tracks system changes and top-bar switch overrides it', async ({ authenticatedPage: page }) => {
  await page.emulateMedia({ colorScheme: 'dark' });
  await page.goto('/settings?tab=appearance');
  await expect(page.locator('html')).toHaveClass(/dark/);
  await page.emulateMedia({ colorScheme: 'light' });
  await expect(page.locator('html')).not.toHaveClass(/dark/);
  await page.getByRole('button', { name: 'Switch to dark mode' }).click();
  await expect(page.getByLabel('Display mode')).toHaveValue('dark');
  await page.emulateMedia({ colorScheme: 'light' });
  await expect(page.locator('html')).toHaveClass(/dark/);
});

for (const [name, id] of [['Full Pink', 'pink'], ['Pixel City', 'pixel'], ['Fire', 'fire'], ['Jade Forest', 'jade'], ['Basic', 'basic']]) {
  test(`${name} themes the desktop and sign-in independently of brightness`, async ({ authenticatedPage: page }) => {
    await page.goto('/settings?tab=appearance');
    await expect(page.getByRole('radio', { name: 'Ocean' })).toBeChecked();
    await page.getByText(name, { exact: true }).click();
    await expect(page.getByRole('radio', { name })).toBeChecked();
    const wallpaper = id === 'basic' ? 'none' : new RegExp(`/themes/${id}\\.webp`);
    await expect(page.locator('.workspace-shell')).toHaveCSS('background-image', wallpaper);
    for (const mode of ['dark', 'light']) {
      await page.getByLabel('Display mode').selectOption(mode);
      await expect(page.locator('html')).toHaveAttribute('data-design', id);
      if (id === 'basic') {
        await expect(page.locator('.basic-preview')).toHaveCSS('background-color',
          mode === 'dark' ? 'rgb(16, 16, 16)' : 'rgb(250, 250, 250)');
        await expect(page.locator('.workspace-shell')).toHaveCSS('background-color',
          mode === 'dark' ? 'rgb(16, 16, 16)' : 'rgb(255, 255, 255)');
      }
      const result = await new AxeBuilder({ page }).include('main').withRules(['color-contrast']).analyze();
      expect(result.violations.map(v => v.nodes.map(n => [n.target, n.failureSummary]))).toEqual([]);
    }
    await page.goto('/');
    if (id === 'basic') {
      await expect(page.locator('.workspace-home h1')).toBeVisible();
      const home = await new AxeBuilder({ page }).include('.workspace-home').withRules(['color-contrast']).analyze();
      expect(home.violations.map(v => v.nodes.map(n => [n.target, n.failureSummary]))).toEqual([]);
    }
    await page.getByRole('button', { name: id === 'basic' ? 'Hide workspace' : 'Show wallpaper' }).click();
    await expect(page.locator('.workspace-shell')).toHaveCSS('background-image', wallpaper);
    await page.goto('/login');
    await expect(page.getByPlaceholder('alice')).toBeVisible();
    await expect(page.locator('main')).toHaveCSS('background-image', wallpaper);
  });
}

test('phone picker supports keyboard selection, other tabs and invalid preferences', async ({ authenticatedPage: page }) => {
  await page.setViewportSize({ width: 360, height: 800 });
  await page.goto('/settings?tab=appearance');
  const ocean = page.getByRole('radio', { name: 'Ocean' });
  await ocean.press('ArrowRight');
  await expect(page.getByRole('radio', { name: 'Full Pink' })).toBeChecked();
  await page.getByRole('radio', { name: 'Full Pink' }).press('ArrowRight');
  await expect(page.locator('.workspace-dock').first()).toHaveCSS('border-radius', '0px');
  await expect.poll(() => page.getByLabel('Search workspace content').evaluate(el => getComputedStyle(el, '::placeholder').color)).toBe('rgba(0, 0, 0, 0)');
  const gallery = page.locator('.design-gallery');
  await expect(gallery.getByRole('radio')).toHaveCount(6);
  await expect(gallery.locator('img')).toHaveCount(5);
  await expect.poll(() => gallery.locator('img').evaluateAll(images =>
    images.every(img => img.naturalWidth > 0 && img.getBoundingClientRect().right <= innerWidth))).toBe(true);
  const tab = await page.context().newPage();
  await stubTab(tab);
  await tab.goto('/settings?tab=appearance');
  await expect(tab.getByRole('radio', { name: 'Pixel City' })).toBeChecked();
  await tab.getByText('Fire', { exact: true }).click();
  await expect(page.getByRole('radio', { name: 'Fire' })).toBeChecked();
  await tab.evaluate(() => localStorage.setItem('octipus-design', 'constructor'));
  await expect(ocean).toBeChecked();
  await expect(page.locator('.workspace-shell')).toHaveCSS('background-image', /desktop-ocean\.webp/);
});
