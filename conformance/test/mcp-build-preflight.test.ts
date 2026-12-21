import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync, existsSync } from 'node:fs';
import { stripTypeScriptTypes } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { describe, it } from 'node:test';
import { createContext, runInContext } from 'node:vm';

// Execute the production function, with startup stopped at its first side effect.
// Each fixture owns its build tree; never rename the worktree's real MCP output.
const source = readFileSync(new URL('../src/run.ts', import.meta.url), 'utf8');
const fn = source.match(/export async function startStack\([\s\S]*?\n}\n/)?.[0];
assert.ok(fn, 'production startStack function not found');
const js = stripTypeScriptTypes(fn.replace(/^export /, ''));
const message = 'mcp-server/dist/index.js is missing: run `npm ci --ignore-scripts && npm run build` in mcp-server/ before recording';

function fixture(target = 'node') {
  const root = mkdtempSync(join(tmpdir(), 'mcp-preflight-'));
  const entry = join(root, 'mcp-server', 'dist', 'index.js');
  const events: string[] = [];
  const reachedStartup = new Error('test stopped startup before mutation');
  const context = createContext({
    REPO: join(root, 'product tree without node'), NODE_REF: root, target, NODE_START: 'node-reference',
    join, existsSync: (path: string) => {
      assert.equal(path, entry, 'probe must check the exact MCP entry point');
      events.push('probe');
      return existsSync(path);
    },
    startCommand: () => { events.push('command'); return `${target}-command`; },
    tmpdir: () => { events.push('work'); throw reachedStartup; },
  });
  runInContext(js, context);
  return {
    root, entry, events, reachedStartup,
    run: (peer = false) => runInContext(`startStack('qa', {}, ${peer})`, context) as Promise<unknown>,
    build: () => { mkdirSync(join(root, 'mcp-server', 'dist'), { recursive: true }); writeFileSync(entry, '// built fixture\n'); },
    close: () => rmSync(root, { recursive: true, force: true }),
  };
}

describe('MCP build preflight', () => {
  it('rejects missing entry before command selection, work deletion, provider or database startup', async () => {
    const h = fixture();
    try {
      await assert.rejects(h.run(), (error: Error) => error.message === message);
      assert.deepEqual(h.events, ['probe']);
    } finally { h.close(); }
  });

  it('rejects an empty dist or a similarly named entry', async () => {
    const h = fixture();
    try {
      mkdirSync(join(h.root, 'mcp-server', 'dist'), { recursive: true });
      await assert.rejects(h.run(), (error: Error) => error.message === message);
      writeFileSync(`${h.entry}.map`, '{}');
      await assert.rejects(h.run(), (error: Error) => error.message === message);
      assert.deepEqual(h.events, ['probe', 'probe']);
    } finally { h.close(); }
  });

  it('applies the same prerequisite to Node, Rust, custom targets and peer stacks', async () => {
    for (const target of ['node', 'rust', 'custom']) {
      for (const peer of [false, true]) {
        const h = fixture(target);
        try {
          await assert.rejects(h.run(peer), (error: Error) => error.message === message);
          assert.deepEqual(h.events, ['probe'], `${target}, peer=${peer}`);
        } finally { h.close(); }
      }
    }
  });

  it('allows built stacks through and preserves peer command selection', async () => {
    for (const target of ['node', 'rust', 'custom']) {
      for (const peer of [false, true]) {
        const h = fixture(target);
        try {
          h.build();
          await assert.rejects(h.run(peer), (error) => error === h.reachedStartup);
          assert.deepEqual(h.events, peer ? ['probe', 'work'] : ['probe', 'command', 'work']);
        } finally { h.close(); }
      }
    }
  });

  it('rechecks after build or removal instead of caching an earlier result', async () => {
    const h = fixture();
    try {
      await assert.rejects(h.run(), (error: Error) => error.message === message);
      h.build();
      await assert.rejects(h.run(), (error) => error === h.reachedStartup);
      rmSync(h.entry);
      await assert.rejects(h.run(), (error: Error) => error.message === message);
      assert.deepEqual(h.events, ['probe', 'probe', 'command', 'work', 'probe']);
    } finally { h.close(); }
  });

  it('keeps build availability isolated between independent stacks', async () => {
    const built = fixture();
    const missing = fixture();
    try {
      built.build();
      await assert.rejects(built.run(), (error) => error === built.reachedStartup);
      await assert.rejects(missing.run(), (error: Error) => error.message === message);
    } finally { built.close(); missing.close(); }
  });

  it('benchmarks 100 preflight failures without a flaky elapsed-time threshold', async (t) => {
    const h = fixture();
    try {
      const start = performance.now();
      for (let i = 0; i < 100; i++) await assert.rejects(h.run(), (error: Error) => error.message === message);
      assert.equal(h.events.length, 100);
      t.diagnostic(`100 preflight failures: ${(performance.now() - start).toFixed(2)} ms (observational)`);
    } finally { h.close(); }
  });
});
