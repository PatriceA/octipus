import { readFileSync } from 'node:fs';
import { createContext, runInContext } from 'node:vm';
import { expect, it } from 'vitest';

type Sent = { ports: number[]; origins: { host: string; port: number }[] };
type Install = { sent: Sent; own: string[]; other: string[] };
type Frame = { frameId: number; documentId?: string; result?: string[] };
type Extension = {
  isOwn(text: string): boolean;
  executeCommandNow(command: string, params: object, own?: Sent): Promise<unknown>;
};

const read = (path: string) => readFileSync(new URL(path, import.meta.url), 'utf8');
// The server passes the same examples (own_address.rs).
const installs: Install[] = JSON.parse(read('../rust/crates/octipus-tools/tests/fixtures/own-addresses.json'));

/** The background script in a browser with one tab, and what it ran there. */
function extension(tab: { id: number; url: string }, frames: Frame[] = []) {
  const ran: { target: object }[] = [];
  const nothing = (): unknown =>
    new Proxy(() => undefined, { get: (_, key) => (key === 'then' ? undefined : nothing()), apply: () => undefined });
  // A server at another address, so that only what it sends names it.
  const stored = { backendUrl: 'wss://backend.example.net/ws' };
  const chrome = new Proxy(
    {
      storage: { local: { get: async () => stored, set: async () => {} }, onChanged: nothing() },
      tabs: { get: async () => tab, query: async () => [tab], onUpdated: nothing(), onRemoved: nothing() },
      scripting: {
        executeScript: async (call: { target: { allFrames?: boolean } }) => {
          if (call.target.allFrames) return frames;
          ran.push(call);
          return [{ result: { success: true } }];
        },
      },
    } as Record<string, unknown>,
    { get: (own, key) => own[String(key)] ?? nothing() },
  );
  const context = createContext({ chrome, URL, console, setTimeout: () => 0, setInterval: () => 0, clearTimeout: () => {}, clearInterval: () => {} });
  runInContext(read('../browser-extension/background.js'), context);
  return { extension: context as unknown as Extension, context, ran };
}

it('knows the same own addresses as the server', async () => {
  const { extension: ext, context } = extension({ id: 1, url: 'https://example.com' });
  await runInContext('loadSettings()', context);
  for (const { sent, own, other } of installs) {
    runInContext(`ownAddresses = ${JSON.stringify(sent)}`, context);
    for (const url of own) expect(ext.isOwn(url), url).toBe(true);
    for (const url of other) expect(ext.isOwn(url), url).toBe(false);
  }
  // The address it connects to is one as well, whatever the server knows.
  expect(ext.isOwn('https://backend.example.net/chat')).toBe(true);
});

it('keeps off a tab that shows Octipus, also in a frame', async () => {
  const [{ sent }] = installs;
  const page = { id: 1, url: 'https://example.com/' };
  const top = { frameId: 0, documentId: 'checked', result: [page.url, 'https://example.com'] };
  const click = (tab: typeof page, frames: Frame[]) => {
    const { extension: ext, ran } = extension(tab, frames);
    return { done: ext.executeCommandNow('click', { selector: 'a' }, sent), ran };
  };

  for (const { done, ran } of [
    click({ id: 1, url: 'http://192.168.1.20:3005/chat' }, [top]),
    click(page, [top, { frameId: 7, result: ['http://localhost:3005/', 'http://localhost:3005'] }]),
    click(page, [top, { frameId: 7, result: ['about:blank', 'http://localhost:3005'] }]),
  ]) {
    await expect(done).rejects.toThrow('This is Octipus itself');
    expect(ran).toEqual([]);
  }

  // Any other page: the command runs in the document that was checked. The
  // origin of a sandboxed frame is no address.
  const { done, ran } = click(page, [top, { frameId: 7, result: ['about:srcdoc', 'null'] }]);
  await done;
  expect(ran[0].target).toEqual({ tabId: 1, documentIds: ['checked'] });
  const { extension: ext } = extension(page, [{ frameId: 7, result: ['about:srcdoc', 'null'] }, top]);
  await ext.executeCommandNow('click', { selector: 'a' }, installs[1].sent);
});
