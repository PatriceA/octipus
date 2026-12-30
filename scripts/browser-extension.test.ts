import { readFileSync } from 'node:fs';
import { createContext, runInContext } from 'node:vm';
import { expect, it } from 'vitest';

type Sent = { ports: number[]; origins: { host: string; port: number }[] };
type Install = { sent: Sent; own: string[]; other: string[] };
type Frame = { frameId: number; documentId?: string; result?: string[] };
type Extension = {
  isOwn(text: string): boolean;
  executeCommandNow(command: string, params: object, own?: Sent): Promise<unknown>;
  executeCommand(command: string, params: object, own?: Sent): Promise<unknown>;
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

const OCTIPUS = 'http://localhost:3005/chat';
const LEADS_THERE = 'https://example.com/go';
// Its server takes the connection and says nothing: no script ever returns.
const SILENT = 'https://example.com/silent';
// A click there opens a dialog: that script does not return.
const DIALOG = 'https://example.com/dialog';
// It is ready after 20 seconds.
const SLOW = 'https://example.com/slow';
// It never finishes loading: only a script that does not wait for that runs.
const UNFINISHED = 'https://example.com/unfinished';

type Tab = { id: number; url: string; active: boolean; windowId: number };

// Nobody listens there: the browser shows a page of its own.
const DOWN = 'https://example.com/down';

/** A browser with Octipus in front (1) and another page (2). A page never says
 *  that it has loaded, so every wait runs to its end, once nothing else goes on. `onCapture` is
 *  what happens while a picture is taken. */
async function browser(onCapture: (tabs: Tab[]) => void = () => {}, stored: Record<string, unknown> = {}) {
  const { extension: ext, context } = extension({ id: 1, url: OCTIPUS });
  // The start of the script is over.
  await new Promise((done) => setTimeout(done));
  let next = 3;
  const tabs: Tab[] = [
    { id: 1, url: OCTIPUS, active: true, windowId: 1 },
    { id: 2, url: 'https://example.com/', active: false, windowId: 1 },
  ];
  const find = (id: number) => {
    const tab = tabs.find((t) => t.id === id);
    if (!tab) throw new Error(`No tab with id: ${id}`);
    return tab;
  };
  const change = (tab: Tab, { url, active }: { url?: string; active?: boolean }) => {
    if (url) tab.url = url === LEADS_THERE ? OCTIPUS : url;
    if (active) for (const t of tabs) t.active = t === tab;
    return { ...tab };
  };
  const cookies = [
    { name: 'session_token', value: 'own' },
    { name: '__Host-session_token', value: 'own' },
    { name: 'theme', value: 'dark' },
  ];
  const set: object[] = [];
  const ran: string[] = [];
  const calls: unknown[][] = [];
  const waits: number[] = [];
  let clock = 0;
  const timers: ((tabs: Tab[]) => void)[] = [];
  const closed = new Set<(id: number) => void>();
  const close = (id: number) => {
    tabs.splice(tabs.indexOf(find(id)), 1);
    for (const tell of closed) tell(id);
  };
  Object.assign(context, {
    Date: { now: () => clock },
    setTimeout: (run: () => void, ms: number) => {
      waits.push(ms);
      return setTimeout(() => {
        timers.shift()?.(tabs);
        run();
      });
    },
    clearTimeout: (timer: NodeJS.Timeout) => clearTimeout(timer),
    chrome: {
      storage: { local: { get: async () => stored, set: async () => {} } },
      windows: { update: async () => {} },
      cookies: { getAll: async () => cookies, set: async (cookie: object) => set.push(cookie) },
      scripting: {
        executeScript: async (call: { target: { tabId: number }; injectImmediately?: boolean; func: { name: string }; args?: unknown[] }) => {
          const { url } = find(call.target.tabId);
          if (url === SILENT || (url === UNFINISHED && !call.injectImmediately)) await new Promise(() => {});
          if (url === DOWN) throw new Error('Frame with ID 0 is showing error page');
          ran.push(call.func.name);
          if (call.args) calls.push(call.args);
          else if (url === SLOW && !call.injectImmediately) clock += 20000;
          if (url === DIALOG && call.args) await new Promise(() => {});
          return [{ frameId: 0, documentId: 'd', result: [url, new URL(url).origin] }];
        },
      },
      tabs: {
        onUpdated: { addListener: () => {}, removeListener: () => {} },
        onRemoved: {
          addListener: (tell: (id: number) => void) => closed.add(tell),
          removeListener: (tell: (id: number) => void) => closed.delete(tell),
        },
        get: async (id: number) => ({ ...find(id) }),
        query: async () => tabs.filter((t) => t.active).map((t) => ({ ...t })),
        create: async (to: object) => {
          tabs.push({ id: next++, url: 'about:blank', active: false, windowId: 1 });
          return change(tabs[tabs.length - 1], to);
        },
        update: async (id: number, to: object) => change(find(id), to),
        remove: async (id: number) => close(id),
        captureVisibleTab: async () => {
          const shown = tabs.find((t) => t.active)?.url;
          onCapture(tabs);
          return shown;
        },
      },
    },
  });
  const run = (command: string, params: object) => ext.executeCommand(command, params, installs[0].sent);
  return { run, tabs, set, ran, calls, waits, timers, close };
}

const front = (tabs: Tab[]) => tabs.filter((t) => t.active).map((t) => t.id);

it('leaves Octipus when a page leads there', async () => {
  const { run, tabs } = await browser();
  await expect(run('navigate', { url: LEADS_THERE, tabId: 2 })).rejects.toThrow('This is Octipus itself');
  expect(tabs.map((t) => t.url)).toEqual([OCTIPUS, 'about:blank']);
  await expect(run('new_tab', { url: LEADS_THERE })).rejects.toThrow('This is Octipus itself');
  expect(tabs.map((t) => t.id)).toEqual([1, 2]);
  await expect(run('new_tab', { url: 'https://example.com/a' })).resolves.toMatchObject({ tabId: 4 });
});

it('neither reads nor sets the session cookie', async () => {
  const { run, set } = await browser();
  const read = (await run('get_cookies', { domain: 'localhost' })) as { cookies: { name: string }[] };
  expect(read.cookies.map((c) => c.name)).toEqual(['theme']);
  const cookie = { url: 'https://example.com', name: 'session_token', value: 'x' };
  await expect(run('set_cookies', cookie)).rejects.toThrow('This is Octipus itself');
  expect(set).toEqual([]);
});

it('does not bring Octipus to the front', async () => {
  const { run, tabs } = await browser();
  await run('select_tab', { tabId: 2 });
  expect(front(tabs)).toEqual([2]);
  await expect(run('select_tab', { tabId: 1 })).rejects.toThrow('This is Octipus itself');
  expect(front(tabs)).toEqual([2]);
});

it('hands on no picture when the tab changed while it was taken', async () => {
  const still = await browser();
  await expect(still.run('screenshot', { tabId: 2 })).resolves.toMatchObject({ image: 'https://example.com/' });
  const other = await browser((tabs) => tabs.forEach((t) => (t.active = t.id === 1)));
  await expect(other.run('screenshot', { tabId: 2 })).rejects.toThrow('Another tab came to the front');
  const moved = await browser((tabs) => (tabs[1].url = OCTIPUS));
  await expect(moved.run('screenshot', { tabId: 2 })).rejects.toThrow('This is Octipus itself');
});

it('refuses a page that never answers and goes on with the next command', async () => {
  const { run, tabs, ran } = await browser();
  const capture = run('capture_page', { url: SILENT });
  const next = run('get_tabs', {});
  await expect(capture).rejects.toThrow('The page does not answer');
  await expect(next).resolves.toMatchObject({ tabs: [{ id: 1 }] });
  expect(tabs.map((t) => t.id)).toEqual([1, 2]);
  expect(front(tabs)).toEqual([1]);

  for (const url of [SILENT, UNFINISHED]) {
    tabs[1].url = url;
    ran.length = 0;
    await expect(run('click', { selector: 'a', tabId: 2 })).rejects.toThrow('The page does not answer');
    // Nor does the click come later.
    expect(ran).not.toContain('clickElement');
  }
  // The tab can still go elsewhere or be closed, unless it shows Octipus.
  await expect(run('navigate', { url: 'https://example.com/', tabId: 2 })).resolves.toMatchObject({ tabId: 2 });
  await run('click', { selector: 'a', tabId: 2 });
  expect(ran).toContain('clickElement');
});

it('answers before the server gives up', async () => {
  const { run, tabs, calls, waits } = await browser();
  await run('new_tab', { url: SILENT });
  await run('navigate', { url: SILENT, tabId: 2 });
  expect(Math.max(...waits)).toBeLessThanOrEqual(25000);

  // The page has the click, so nobody may say that nothing happened.
  tabs[1].url = DIALOG;
  await expect(run('click', { selector: 'a', tabId: 2 })).rejects.toThrow('The action may have happened');

  // Loading took part of the time: the page still says what it did not find.
  tabs[1].url = SLOW;
  await run('wait_for', { text: 'Ready', timeout: 24000, tabId: 2 });
  expect(calls.at(-1)).toEqual([null, 'Ready', 4000]);
});

it('closes and leaves a tab that does not answer by its own address', async () => {
  const { run, tabs } = await browser();
  tabs[1].url = SILENT;
  await expect(run('close_tab', { tabId: 2 })).resolves.toMatchObject({ closed: true });
  const { tabId } = (await run('new_tab', { url: SILENT })) as { tabId: number };
  const opened = tabs.find((t) => t.id === tabId) as Tab & { pendingUrl?: string };
  for (const command of ['close_tab', 'navigate']) {
    const go = (id: number) => run(command, { url: 'https://example.com/', tabId: id });
    await expect(go(1)).rejects.toThrow('This is Octipus itself');
    // The address it is on its way to counts too.
    Object.assign(opened, { url: '', pendingUrl: OCTIPUS });
    await expect(go(tabId)).rejects.toThrow('This is Octipus itself');
    // No address: only a tab the extension opened.
    tabs.push({ id: 9, url: '', active: false, windowId: 1 });
    await expect(go(9)).rejects.toThrow('Nobody can tell what this tab shows');
    tabs.pop();
  }
  Object.assign(opened, { url: '', pendingUrl: undefined });
  await run('navigate', { url: SILENT, tabId });
  Object.assign(opened, { url: '', pendingUrl: undefined });
  await run('close_tab', { tabId });
  expect(tabs.map((t) => t.id)).toEqual([1]);
});

it('takes the picture of a page in a tab of its own and always closes it', async () => {
  const good = await browser();
  const page = 'https://example.com/page';
  // The chat that asked for it is in front, before and after.
  await expect(good.run('capture_page', { url: page, settle: 1200 })).resolves.toMatchObject({ image: page, url: page });
  for (const settle of [5001, 2 ** 40, -1, Number.NaN]) {
    await expect(good.run('capture_page', { url: page, settle })).rejects.toThrow('settle must be');
  }
  const failing = await browser(() => {
    throw new Error('no picture');
  });
  await expect(failing.run('capture_page', { url: page })).rejects.toThrow('no picture');
  const led = await browser();
  await expect(led.run('capture_page', { url: LEADS_THERE })).rejects.toThrow('This is Octipus itself');
  for (const { tabs } of [good, failing, led]) {
    expect(tabs.map((t) => t.url)).toEqual([OCTIPUS, 'https://example.com/']);
    expect(front(tabs)).toEqual([1]);
  }
  const down = await browser();
  await expect(down.run('capture_page', { url: DOWN })).rejects.toThrow('The page could not be reached');
  for (const url of ['file:///etc/hostname', 'chrome://version', 'data:text/html,x']) {
    await expect(down.run('capture_page', { url })).rejects.toThrow('Only http and https');
  }
  expect(down.tabs.map((t) => t.id)).toEqual([1, 2]);
  const protectedLogin = await browser(undefined, { octipusLoginProtected: true });
  await expect(protectedLogin.run('capture_page', { url: page })).rejects.toThrow('Saved Login');
});

it('leaves the person in the tab they went to during a capture', async () => {
  const page = 'https://example.com/page';
  const goTo = (tabs: Tab[]) => tabs.forEach((t) => (t.active = t.id === 2));
  // While the page loads: it comes to the front for the picture only.
  const loading = await browser();
  loading.timers.push(goTo);
  await expect(loading.run('capture_page', { url: page })).resolves.toMatchObject({ image: page });
  expect(front(loading.tabs)).toEqual([2]);
  // While the picture is taken: they stay where they are.
  const taking = await browser(goTo);
  await expect(taking.run('capture_page', { url: page })).rejects.toThrow('Another tab came to the front');
  expect(front(taking.tabs)).toEqual([2]);
});

it('ends a capture when the person closes its tab', async () => {
  const { run, tabs, timers, close } = await browser();
  let waits = 0;
  timers.push(() => close(3), () => waits++);
  await expect(run('capture_page', { url: 'https://example.com/page' })).rejects.toThrow('The tab was closed');
  expect(waits).toBe(0);
  expect(tabs.map((t) => t.id)).toEqual([1, 2]);
});
