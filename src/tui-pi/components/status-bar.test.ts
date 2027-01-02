import { describe, expect, test } from 'vitest';
import { visibleWidth } from '@/tui-kit';
import { StatusBar } from './status-bar';

function strip(line: string): string { return line.replace(/\x1b\[[0-9;]*m/g, ''); }

describe('StatusBar', () => {
  test('shows app name + status by default', () => {
    const bar = new StatusBar();
    const [text] = bar.render(80);
    expect(strip(text)).toContain('Octipus');
    expect(strip(text)).toContain('disconnected');
  });

  test('renders project label when set', () => {
    const bar = new StatusBar();
    bar.setProject('octipus');
    expect(strip(bar.render(80)[0])).toContain('octipus');
  });

  test('renders expert when set', () => {
    const bar = new StatusBar();
    bar.setExpert('security');
    expect(strip(bar.render(80)[0])).toContain('⟨security⟩');
  });

  test('keeps the model visible after the turn that named it, and drops it on null', () => {
    const bar = new StatusBar();
    expect(strip(bar.render(120)[0])).not.toContain('deepseek');
    bar.setModel('deepseek/deepseek-v4.1-flash');
    expect(strip(bar.render(120)[0])).toContain('deepseek/deepseek-v4.1-flash');
    bar.setModel(null);
    expect(strip(bar.render(120)[0])).not.toContain('deepseek');
  });

  test('the model slug sits after the context fill, so truncation eats it first', () => {
    const bar = new StatusBar();
    bar.setProject('harness-arena');
    bar.setStats({ tokens: 68_500, cost: 0.0151, turns: 1 });
    bar.setContext({ used: 118_000, window: 128_000 });
    bar.setModel('deepseek/deepseek-v4.1-flash');
    const line = strip(bar.render(160)[0]);
    expect(line.indexOf('ctx 92%')).toBeGreaterThan(0);
    expect(line.indexOf('deepseek/deepseek-v4.1-flash')).toBeGreaterThan(line.indexOf('ctx 92%'));
  });

  test('renders run-mode segment when set, hidden otherwise', () => {
    const bar = new StatusBar();
    expect(strip(bar.render(80)[0])).not.toContain('[Full]');
    bar.setMode('Full');
    expect(strip(bar.render(80)[0])).toContain('[Full]');
    bar.setMode(null);
    expect(strip(bar.render(80)[0])).not.toContain('[Full]');
  });

  test('the hint is at the end of the row, and goes first when the row is full', () => {
    const bar = new StatusBar();
    bar.setModel('some-model'); bar.setHint('/ commands');
    expect(strip(bar.render(80)[0])).toMatch(/some-model {2}\/ commands$/);
    const full = visibleWidth(bar.render(80)[0]);
    expect(strip(bar.render(full - 1)[0])).toMatch(/some-model$/);
  });

  test('renders cumulative stats when non-zero', () => {
    const bar = new StatusBar();
    bar.setStats({ tokens: 1234, cost: 0.05, turns: 3 });
    const text = strip(bar.render(120)[0]);
    expect(text).toContain('1.2k tok');
    expect(text).toContain('3 turns');
    expect(text).toContain('$0.0500');
  });

  test('formats million-token counts', () => {
    const bar = new StatusBar();
    bar.setStats({ tokens: 2_500_000, cost: 0, turns: 50 });
    expect(strip(bar.render(120)[0])).toContain('2.5M tok');
  });

  test('truncates output to viewport width', () => {
    const bar = new StatusBar();
    bar.setProject('a-very-long-project-name-that-should-be-trimmed');
    bar.setExpert('long-expert-name');
    bar.setStats({ tokens: 999_999, cost: 12.34, turns: 100 });
    const [text] = bar.render(40);
    expect(visibleWidth(text)).toBeLessThanOrEqual(40);
  });

  test('context fill: percentage when the window is known, raw size when it is not', () => {
    const bar = new StatusBar();
    expect(strip(bar.render(120)[0])).not.toContain('ctx');
    bar.setContext({ used: 41_000, window: 100_000 });
    expect(strip(bar.render(120)[0])).toContain('ctx 41% (41.0k tok)');
    bar.setContext({ used: 41_000 });
    const noWindow = strip(bar.render(120)[0]);
    expect(noWindow).toContain('ctx 41.0k tok');
    expect(noWindow).not.toContain('%');
    bar.setContext(null);
    expect(strip(bar.render(120)[0])).not.toContain('ctx');
  });
});

test('keeps plan progress on its own bounded line', () => {
  const bar = new StatusBar();
  bar.setPlan('2/4 steps done · working: Check a very long change description');
  const lines = bar.render(40);
  expect(lines).toHaveLength(3);
  expect(strip(lines[0])).toContain('2/4 steps done');
  expect(lines.every(line => visibleWidth(line) <= 40)).toBe(true);
  bar.setPlan(null);
  expect(bar.render(40)).toHaveLength(1);
});
