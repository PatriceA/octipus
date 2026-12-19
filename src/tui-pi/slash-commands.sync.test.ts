import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import { expect, test } from 'vitest';
import { OCTIPUS_SLASH_COMMANDS } from './slash-commands';

/**
 * The composer's autocomplete list is static; the gateway's registry (the
 * `COMMANDS` table of the Rust gateway) is the truth. Neither side may gain or lose a command without the other — `/persona`
 * sat in the registry for months while the TUI never offered it.
 */
const HIDDEN = new Set(['work-plan-status']); // internal poll, not a user command

test('gateway slash entries mirror the registry (names and aliases)', () => {
  const rust = readFileSync(resolve(import.meta.dirname, '../../rust/crates/octipus-api/src/gateway/handlers/commands.rs'), 'utf8');
  const table = rust.slice(rust.indexOf('static COMMANDS'), rust.indexOf('];', rust.indexOf('static COMMANDS')));
  const registered = new Map([...table.matchAll(/def\(\s*"([^"]+)",\s*&\[([^\]]*)\]/g)]
    .map((m) => [m[1], [...m[2].matchAll(/"([^"]+)"/g)].map((a) => a[1]).sort()] as const));
  expect(registered.size).toBeGreaterThan(10);
  const listed = new Map(OCTIPUS_SLASH_COMMANDS.filter((c) => c.source === 'gateway').map((c) => [c.name, [...(c.aliases ?? [])].sort()]));

  const missingFromTui = [...registered.keys()].filter((n) => !HIDDEN.has(n) && !listed.has(n));
  const unknownToGateway = [...listed.keys()].filter((n) => !registered.has(n));
  expect({ missingFromTui, unknownToGateway }).toEqual({ missingFromTui: [], unknownToGateway: [] });
  for (const [name, aliases] of listed) expect({ name, aliases }).toEqual({ name, aliases: registered.get(name) });
});

test('TUI-local entries match app command handlers and shared terminal actions', () => {
  const source = readFileSync(resolve(import.meta.dirname, 'app.ts'), 'utf8');
  const body = source.slice(source.indexOf('private handleCommand('));
  const terminal = readFileSync(resolve(import.meta.dirname, 'terminal-actions.ts'), 'utf8');
  const shared = [...terminal.matchAll(/name [!=]== '([a-z-]+)'/g)].map(m => m[1]);
  const cases = [...body.matchAll(/^\s+case '([a-z-]+)':/gm)].map((m) => m[1]).concat(shared).sort();
  const local = OCTIPUS_SLASH_COMMANDS.filter((c) => c.source === 'tui').map((c) => c.name).sort();
  expect(cases.length).toBeGreaterThan(5);
  expect(local).toEqual(cases);
});
