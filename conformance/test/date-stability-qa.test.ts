import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { startFakeProvider } from '../src/fake-provider.ts';
import { normalize } from '../src/normalize.ts';
import { dueIn, midnightWait } from '../src/tasks-scenario.ts';

describe('QA: date stability boundaries', () => {
  it('keeps the exact five-minute boundary and waits one millisecond inside it', () => {
    const boundary = Date.parse('2026-12-31T23:55:00.000Z');
    assert.equal(midnightWait(boundary), 0);
    assert.equal(midnightWait(boundary + 1), 300_999);
    assert.equal(new Date(boundary + 1 + midnightWait(boundary + 1)).toISOString(), '2027-01-01T00:00:01.000Z');
  });

  it('uses UTC calendar days across leap day and DST transitions', () => {
    for (const [now, days, expected] of [
      ['2028-02-28T23:59:59.999Z', 1, '2028-02-29T10:00:00.000Z'],
      ['2028-02-29T23:59:59.999Z', 1, '2028-03-01T10:00:00.000Z'],
      ['2026-03-28T23:30:00.000Z', 1, '2026-03-29T10:00:00.000Z'],
      ['2026-10-24T23:30:00.000Z', 1, '2026-10-25T10:00:00.000Z'],
    ] as const) assert.equal(dueIn(days, 10, Date.parse(now)), expected);
  });

  it('does not mutate prompt composition or conceal nonnumeric invalid counts', () => {
    const input = { sections: [{ label: 'Brief', chars: 'invalid', tokens: null }], totals: { tokens: 'invalid', turnTokens: null, prefixTokens: 12 } };
    const before = structuredClone(input);
    assert.deepEqual(normalize(input, { replace: [] }), before);
    assert.deepEqual(input, before);
    const valid = { sections: [{ label: 'Brief', chars: 10, tokens: 3 }], totals: { tokens: 3, turnTokens: 3, prefixTokens: 12 } };
    const saved = structuredClone(valid);
    normalize(valid, { replace: [] });
    assert.deepEqual(valid, saved);
  });

  it('keeps changed prefix counts and misspelled Brief labels visible', () => {
    const input = { sections: [{ label: 'Brief', chars: 10, tokens: 3 }], totals: { tokens: 3, turnTokens: 3, prefixTokens: 12 } };
    assert.notDeepEqual(normalize(input, { replace: [] }), normalize({ ...input, totals: { ...input.totals, prefixTokens: 13 } }, { replace: [] }));
    for (const label of ['brief', 'Brief ', 'Your new message']) {
      const composition = { sections: [{ label, chars: 10, tokens: 3 }], totals: input.totals };
      assert.deepEqual(normalize(composition, { replace: [] }), composition);
    }
  });
});

describe('QA: provider clock masking over HTTP', () => {
  for (const api of ['openai', 'anthropic', 'ollama', 'ollama-generate'] as const) {
    it(`${api} masks clock before the real 160-character log cut; changed suffix remains visible`, async (t) => {
      const provider = await startFakeProvider({ rules: [{ reply: { text: 'ok' } }] });
      const started = performance.now();
      try {
        const suffix = 'Task: audit folder. '.repeat(20);
        const prompts = [
          `CURRENT DATE/TIME: Wednesday, November 25, 2026 23:22 (UTC). ${suffix}`,
          `CURRENT DATE/TIME: Thursday, November 26, 2026 0:22 (UTC). ${suffix}`,
          `CURRENT DATE/TIME: Thursday, November 26, 2026 0:22 (UTC). ${suffix.replace('audit', 'check')}`,
        ];
        for (const prompt of prompts) {
          const path = api === 'openai' ? '/v1/chat/completions' : api === 'anthropic' ? '/v1/messages' : api === 'ollama' ? '/api/chat' : '/api/generate';
          const response = await fetch(`${provider.url}${path}`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ model: 'fake', stream: false, max_tokens: 16, ...(api === 'ollama-generate' ? { prompt } : { messages: [{ role: 'user', content: prompt }] }) }),
          });
          assert.equal(response.status, 200);
          await response.text();
        }
        assert.equal(provider.unmatched.length, 0);
        assert.equal(provider.log.length, 3);
        assert.equal(provider.log[0].lastUser?.length, 160);
        assert.equal(provider.log[0].lastUser, provider.log[1].lastUser);
        assert.notEqual(provider.log[1].lastUser, provider.log[2].lastUser);
        t.diagnostic(`3 local HTTP requests: ${(performance.now() - started).toFixed(2)} ms (observational; no timing threshold)`);
      } finally {
        await provider.close();
      }
    });
  }
});
