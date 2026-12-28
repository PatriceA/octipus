import { readFileSync } from 'node:fs';
import { expect, it } from 'vitest';

/** The keys of `server.proxy` in web/vite.config.ts, matched as Vite matches them. */
function proxied(url: string): boolean {
  const config = readFileSync(new URL('../web/vite.config.ts', import.meta.url), 'utf8');
  const block = config.slice(config.indexOf('proxy:'), config.indexOf('build:'));
  const keys = [...block.matchAll(/'([^']+)': \{ target/g)].map((m) => m[1].replaceAll('\\\\', '\\'));
  expect(keys).toContain('/api');
  return keys.some((key) => (key.startsWith('^') && new RegExp(key).test(url)) || url.startsWith(key));
}

it('the dev server proxies the backend and keeps the app modules', () => {
  for (const url of ['/api/health', '/a', '/a/some-artifact', '/a?token=1', '/__artifacts__/x']) {
    expect(proxied(url), url).toBe(true);
  }
  // Sources under web/app are served by Vite itself; proxied, the page is blank.
  for (const url of ['/app/providers.tsx', '/app/globals.css', '/assets/logo.svg']) {
    expect(proxied(url), url).toBe(false);
  }
});
