import assert from 'node:assert/strict';
import { createServer, type IncomingMessage, type ServerResponse } from 'node:http';
import { performance } from 'node:perf_hooks';
import { test } from 'node:test';
import type { Page } from '@playwright/test';
import { FULLSTACK_USER, registerUser } from '../src/fullstack.ts';
import { checkStubs, renderReport, shapeDrift, shapeOf } from '../src/stub-drift.ts';

async function withServer(
  handler: (req: IncomingMessage, res: ServerResponse) => void,
  run: (origin: string) => Promise<void>,
): Promise<void> {
  const server = createServer(handler);
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const address = server.address();
  assert.ok(address && typeof address !== 'string');
  try {
    await run(`http://127.0.0.1:${address.port}`);
  } finally {
    await new Promise<void>((resolve, reject) => server.close((err) => err ? reject(err) : resolve()));
  }
}

// Deliberately synthetic authentication data, used only by this local HTTP fixture.
const token = 'local-test-session';

test('full-stack fixture blocks HTTP and WS backend stubs while preserving asset interception', async () => {
  // Keep web fixture types outside this package's typecheck, as the runner does.
  const { disableBackendStubs } = await import(new URL('../../tests/web/fixtures/auth.ts', import.meta.url).href) as {
    disableBackendStubs: (target: Page) => void;
  };
  const calls: unknown[] = [];
  const target = {
    route: async (...args: unknown[]) => { calls.push(args); },
    routeWebSocket: async (...args: unknown[]) => { calls.push(args); },
  };
  disableBackendStubs(target as unknown as Page);
  for (const pattern of ['**/api/**', /\/api\/notes/, '**/gateway**', '**/a/**', '**/__artifacts__/**', () => true]) {
    await target.route(pattern, () => {});
    await target.routeWebSocket(pattern, () => {});
  }
  assert.deepEqual(calls, []);
  const handler = () => {};
  await target.route('**/*.png', handler);
  await target.routeWebSocket('**/test-socket', handler);
  assert.deepEqual(calls, [['**/*.png', handler], ['**/test-socket', handler]]);
});

for (const cookieOnly of [false, true]) {
  test(`registerUser authenticates /me using ${cookieOnly ? 'cookie' : 'JSON'} registration token`, async () => {
    const calls: string[] = [];
    await withServer((req, res) => {
      calls.push(`${req.method} ${req.url}`);
      res.setHeader('Content-Type', 'application/json');
      if (req.url === '/api/auth/register') {
        let body = '';
        req.on('data', (part) => { body += part; });
        req.on('end', () => {
          assert.deepEqual(JSON.parse(body), FULLSTACK_USER);
          res.statusCode = 201;
          if (cookieOnly) res.setHeader('Set-Cookie', `session_token=${token}; HttpOnly; Path=/`);
          res.end(JSON.stringify(cookieOnly ? {} : { token }));
        });
      } else {
        assert.equal(req.headers.authorization, `Bearer ${token}`);
        res.end(JSON.stringify({ id: 'fixture-user', username: FULLSTACK_USER.username }));
      }
    }, async (origin) => {
      assert.deepEqual(await registerUser(origin), {
        token, user: { id: 'fixture-user', username: FULLSTACK_USER.username },
      });
    });
    assert.deepEqual(calls, ['POST /api/auth/register', 'GET /api/auth/me']);
  });
}

for (const response of [
  { status: 409, body: '{"error":"already registered"}', message: /registration failed: 409 already registered/ },
  { status: 200, body: '{}', message: /registration failed: 200/ },
  { status: 502, body: 'not JSON', message: /registration failed: 502/ },
]) {
  test(`registerUser rejects registration ${response.status} / ${response.body}`, async () => {
    await withServer((req, res) => {
      assert.equal(req.url, '/api/auth/register');
      res.writeHead(response.status).end(response.body);
    }, async (origin) => { await assert.rejects(registerUser(origin), response.message); });
  });
}

test('registerUser rejects a token that cannot authenticate /me', async () => {
  await withServer((req, res) => {
    if (req.url === '/api/auth/register') res.end(JSON.stringify({ token }));
    else res.writeHead(401).end('{}');
  }, async (origin) => { await assert.rejects(registerUser(origin), /\/api\/auth\/me after registration: 401/); });
});

type FixturePage = { route: (pattern: string, handler: (route: FixtureRoute) => Promise<void>) => Promise<void> };
type FixtureRoute = { fulfill: (answer: { json: unknown; status?: number }) => Promise<void>; fallback: () => Promise<void> };
const fixtureStub = (pattern: string, json: unknown, status = 200) => async (page: FixturePage) => {
  await page.route(pattern, async (route) => route.fulfill({ json, status }));
};

test('checkStubs compares real HTTP status and nested shape, skips unsupported routes, and deduplicates defaults', async () => {
  const calls: string[] = [];
  const stubs = {
    stubMatch: fixtureStub('**/api/match', { rows: [{ id: 'fixture' }] }),
    stubShape: fixtureStub('**/api/shape', { rows: [{ id: 1 }] }),
    stubStatus: fixtureStub('**/api/status', {}),
    stubMissing: fixtureStub('**/api/missing', {}),
    stubWrite: fixtureStub('**/api/write', {}),
    stubId: fixtureStub('**/api/items/fixture-id', {}),
    stubWildcard: fixtureStub('**/api/items/*', {}),
    stubFallthrough: async (page: FixturePage) => page.route('**/api/fallthrough', async (route) => route.fallback()),
    stubAllDefaults: async (page: FixturePage) => {
      await fixtureStub('**/api/match', {})(page);
      await fixtureStub('**/api/default', { enabled: true })(page);
    },
  };
  await withServer((req, res) => {
    calls.push(req.url ?? '');
    assert.equal(req.headers.authorization, `Bearer ${token}`);
    if (req.url === '/api/status') res.writeHead(422).end('{}');
    else res.end(JSON.stringify(req.url === '/api/default' ? { enabled: true } : { rows: [{ id: 'real', extra: 1 }] }));
  }, async (origin) => {
    const result = await checkStubs(origin, token, stubs, {
      '/api/match': { get: {} }, '/api/shape': { get: {} }, '/api/status': { get: {} },
      '/api/write': { post: {} }, '/api/items/{id}': { get: {} },
      '/api/default': { get: {} }, '/api/fallthrough': { get: {} },
    });
    assert.deepEqual(result.map((r) => r.verdict), [
      'match', 'drift', 'drift', 'drift', 'not checkable', 'not checkable', 'not checkable', 'not checkable', 'match',
    ]);
    assert.equal(result[1]?.detail, '$.rows[0].id: stub number, API string');
    assert.equal(result[2]?.detail, 'status: stub 200, API 422');
    assert.equal(result[3]?.detail, 'route not in contract/openapi.json');
    assert.equal(result[7]?.detail, 'stub did not fulfil a GET');
    assert.match(renderReport(result, 'Fixture'), /9 stub routes, 2 match, 3 drift, 4 not checkable/);
  });
  assert.deepEqual(calls, ['/api/match', '/api/shape', '/api/status', '/api/default']);
});

test('checkStubs reports malformed backend JSON as drift instead of a wildcard-null match', async () => {
  await withServer((_req, res) => { res.end('broken JSON'); }, async (origin) => {
    const result = await checkStubs(origin, token, {
      stubData: fixtureStub('**/api/data', { rows: [] }),
      stubAllDefaults: async () => {},
    }, { '/api/data': { get: {} } });
    assert.equal(result[0]?.verdict, 'drift');
    assert.match(result[0]?.detail ?? '', /JSON/);
  });
});

test('checkStubs propagates transport failures instead of reporting match or not checkable', async () => {
  await withServer((_req, res) => { res.destroy(); }, async (origin) => {
    await assert.rejects(checkStubs(origin, token, {
      stubData: fixtureStub('**/api/data', {}),
      stubAllDefaults: async () => {},
    }, { '/api/data': { get: {} } }), /fetch failed/);
  });
});

test('stub shape benchmark covers 1000 nested rows without timing-dependent assertions', (t) => {
  const rows = Array.from({ length: 1000 }, (_, id) => ({ id, nested: { enabled: true, tags: ['tag'] } }));
  const started = performance.now();
  for (const row of rows) assert.deepEqual(shapeDrift(shapeOf(row), shapeOf({ ...row, extra: 1 })), []);
  t.diagnostic(`1000 nested stub comparisons: ${(performance.now() - started).toFixed(2)} ms (observational)`);
});

test('exitCode turns a Playwright spawn failure into exit 1 instead of an uncaught error', async () => {
  const { spawn } = await import('node:child_process');
  const { exitCode } = await import('../src/fullstack.ts');
  assert.equal(await exitCode(spawn('/nonexistent/playwright', ['test'])), 1);
  assert.equal(await exitCode(spawn(process.execPath, ['-e', 'process.exit(3)'])), 3);
});

test('full-stack browser wrapper suppresses HTTP stubs in every context and page a spec creates', async () => {
  const { chromium } = await import('@playwright/test');
  const { disableBrowserStubs } = await import(new URL('../../tests/web/fixtures/auth.ts', import.meta.url).href) as {
    disableBrowserStubs: (browser: import('@playwright/test').Browser) => void;
  };
  await withServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(req.url === '/' ? '<html></html>' : '{"real":true}');
  }, async (origin) => {
    const browser = await chromium.launch();
    try {
      disableBrowserStubs(browser);
      const ctx = await browser.newContext();
      const pages = [await ctx.newPage(), await browser.newPage()];
      pages.push(await pages[0].context().newPage());
      for (const target of [ctx, ...pages]) {
        await target.route('**/api/**', (route) => route.fulfill({ status: 418, body: '{"stub":true}' }));
      }
      for (const page of pages) {
        await page.goto(origin);
        assert.equal(await page.evaluate(() => fetch('/api/auth/me').then((r) => r.text())), '{"real":true}');
      }
    } finally {
      await browser.close();
    }
  });
});
