/**
 * Node side of tests/mail_parity.rs: runs the ops in MAIL_OPS through
 * MailTool's own handlers (src/tools/mail/index.ts) with the real drafts,
 * send (nodemailer, imapflow) and host-pinning code, and writes one JSON
 * array of answers to MAIL_OUT.
 *
 *   MAIL_OPS=<file> MAIL_SEED=<file> MAIL_OUT=<file> \
 *     npx vitest run -c rust/crates/octipus-tools/tests/mail.vitest.config.ts
 *
 * What is not native in Rust yet is replaced identically on both sides from
 * MAIL_SEED: the mail repository (an in-memory store with MailRepo's
 * filters, order and claim rules; `u-throw` makes it fail), the vault's
 * system secrets, the email channel's mailbox id and `readLevel` (the
 * protection module on; each call is recorded). The SMTP and IMAP servers
 * are tests/fake-mail.py. `#state` answers the store and the recorded
 * levels. Each answer is `{ action, result | notExecuted | error }`.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { readFileSync, writeFileSync } from 'node:fs';
import { test, vi } from 'vitest';

type Address = { name?: string; address: string };
type Row = Record<string, unknown> & { id: string; accountId: string; status: string; date: Date; bodyText: string; subject: string; fromAddress: Address | null };
type Account = Record<string, unknown> & { id: string; label: string; address: string; displayName: string | null; defaultProtectionLevel: number | null };
type Context = { userId: string; sessionId?: string };

const seed = JSON.parse(readFileSync(process.env.MAIL_SEED as string, 'utf8')) as {
  channel: string | null;
  accounts: Array<Record<string, unknown>>;
  messages: Array<Record<string, unknown>>;
  passwords: Record<string, string>;
};
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const DRAFT_CLOCK = '2026-11-28T09:00:00.000Z';
const SENT_CLOCK = '2026-11-28T09:30:00.000Z';
const accounts: Account[] = seed.accounts.map((a) => ({ ...a, lastSyncAt: a.lastSyncAt ? new Date(a.lastSyncAt as string) : null }) as Account);
const rows: Row[] = seed.messages.map((m) => ({ ...m, date: new Date(m.date as string) }) as Row);
const levels: unknown[] = [];
let counter = 0;

const copy = (r: Row): Row => ({ ...structuredClone(r), date: new Date(r.date) });
const guard = (ctx: Context) => {
  if (ctx.userId === 'u-throw') throw new Error('database unavailable');
};
const same = (a: unknown, b: unknown) => JSON.stringify(a ?? null) === JSON.stringify(b ?? null);

function repoFor(ctx: Context) {
  const account = async (id: string) => {
    guard(ctx);
    return UUID.test(id) ? accounts.find((a) => a.id === id) ?? null : null;
  };
  return {
    accounts: async () => {
      guard(ctx);
      return [...accounts].sort((a, b) => (a.label < b.label ? -1 : a.label > b.label ? 1 : 0));
    },
    account,
    list: async (f: { accountId?: string; status?: string; unread?: boolean; q?: string; limit?: number }) => {
      guard(ctx);
      if (f.accountId && !UUID.test(f.accountId)) return [];
      const q = f.q?.trim().toLowerCase();
      return rows
        .filter((m) => !f.accountId || m.accountId === f.accountId)
        .filter((m) => !f.status || m.status === f.status)
        .filter((m) => !f.unread || m.unread === true)
        .filter((m) => !q || [m.subject, m.snippet, m.fromAddress?.address, m.fromAddress?.name].some((v) => typeof v === 'string' && v.toLowerCase().includes(q)))
        .sort((a, b) => b.date.getTime() - a.date.getTime() || (a.id < b.id ? 1 : a.id > b.id ? -1 : 0))
        .slice(0, Math.max(1, Math.min(200, f.limit ?? 50)))
        .map(copy);
    },
    message: async (id: string) => {
      guard(ctx);
      if (!UUID.test(id)) return null;
      const row = rows.find((m) => m.id === id);
      return row ? copy(row) : null;
    },
    createDraft: async (acc: Account, data: Record<string, unknown>, protectionLevel?: number | null) => {
      guard(ctx);
      if (!(await account(acc.id))) throw new Error('Mail account not found');
      counter += 1;
      const bodyText = data.bodyText as string;
      const row = {
        ...data,
        id: `00000000-0000-4000-8000-${String(counter).padStart(12, '0')}`,
        accountId: acc.id,
        status: 'draft',
        protectionLevel: protectionLevel !== undefined ? protectionLevel : acc.defaultProtectionLevel,
        fromAddress: { address: acc.address, ...(acc.displayName ? { name: acc.displayName } : {}) },
        replyTo: [],
        snippet: bodyText ? bodyText.replace(/\s+/g, ' ').trim().slice(0, 200) : '',
        bodyHtml: null,
        date: new Date(DRAFT_CLOCK),
        unread: false,
        attachments: [],
        messageIdHeader: null,
        error: null,
      } as unknown as Row;
      rows.push(row);
      return copy(row);
    },
    claimForSend: async (id: string, expected: Row) => {
      guard(ctx);
      if (!UUID.test(id)) return null;
      const row = rows.find((m) => m.id === id && ['draft', 'failed'].includes(m.status));
      if (!row) return null;
      for (const k of ['toAddresses', 'ccAddresses', 'subject', 'bodyText', 'bodyHtml', 'inReplyTo', 'references']) {
        if (!same(row[k], expected[k])) return null;
      }
      row.status = 'sending';
      row.error = null;
      return copy(row);
    },
  };
}

vi.mock('../../../../src/db/repositories/content', async (original) => ({
  ...(await original<object>()),
  reposFor: (ctx: Context) => ({ mail: repoFor(ctx) }),
}));
vi.mock('../../../../src/db/repositories/mail', async (original) => ({
  ...(await original<object>()),
  finishSend: async (id: string, outcome: { sent: boolean; messageIdHeader?: string; error?: string }) => {
    const row = rows.find((m) => m.id === id && m.status === 'sending');
    if (!row) return;
    if (outcome.sent) Object.assign(row, { status: 'sent', messageIdHeader: outcome.messageIdHeader, date: new Date(SENT_CLOCK), error: null });
    else Object.assign(row, { status: 'failed', error: (outcome.error as string).slice(0, 500) });
  },
}));
vi.mock('../../../../src/security/vault', async (original) => ({
  ...(await original<object>()),
  getVault: () => ({ getSystemSecret: async (name: string) => seed.passwords[name] ?? null }),
}));
vi.mock('../../../../src/core/mail/channel-mailbox', () => ({
  emailChannelAccountId: () => seed.channel,
  isEmailChannelMailbox: (id: string | null | undefined) => !!seed.channel && !!id && id === seed.channel,
}));
vi.mock('../../../../src/core/protection/content-read', () => ({
  readLevel: (ctx: { sessionId?: string }, level: number | null | undefined) => {
    levels.push([ctx.sessionId ?? null, level ?? null]);
    return typeof level === 'number' && level >= 1 && level <= 4 ? level : 4;
  },
}));

function state() {
  const messages = [...rows].sort((a, b) => (a.id < b.id ? -1 : 1)).map((m) => ({
    id: m.id,
    accountId: m.accountId,
    status: m.status,
    fromAddress: m.fromAddress,
    toAddresses: m.toAddresses,
    ccAddresses: m.ccAddresses,
    subject: m.subject,
    snippet: m.snippet,
    bodyText: m.bodyText,
    date: m.date.toISOString(),
    protectionLevel: m.protectionLevel ?? null,
    messageIdHeader: typeof m.messageIdHeader === 'string' ? m.messageIdHeader.replace(/^<[0-9a-f-]{36}@/, '<uuid@') : null,
    inReplyTo: m.inReplyTo ?? null,
    references: m.references ?? null,
    error: m.error ?? null,
  }));
  return { messages, levels };
}

test('mail peer', async () => {
  const { BaseTool } = await import('../../../../src/tools/base-tool');
  const { ToolNotExecutedError } = await import('../../../../src/core/tool-execution-error');
  const { MailTool } = await import('../../../../src/tools/mail');

  type Execute = (args: Record<string, unknown>, context: unknown) => Promise<unknown>;
  type Options = { permissionAction?: string; untrustedSource?: string };
  const handlers = new Map<string, { description: string; parameters: Record<string, unknown>; execute: Execute; options?: Options }>();
  (BaseTool.prototype as unknown as { registerTool: unknown }).registerTool = function (name: string, description: string, parameters: Record<string, unknown>, execute: Execute, options?: Options) {
    handlers.set(name, { description, parameters, execute, options });
  };
  await new MailTool().initialize();

  const answers: unknown[] = [];
  const ops = JSON.parse(readFileSync(process.env.MAIL_OPS as string, 'utf8')) as Array<{ tool: string; args: Record<string, unknown>; user?: string; session?: string }>;
  for (const op of ops) {
    if (op.tool === '#manifest') {
      const tool = new MailTool();
      answers.push({
        permissions: tool.getManifest().permissions,
        handlers: [...handlers].map(([name, h]) => ({ name, description: h.description, parameters: h.parameters, action: h.options?.permissionAction, untrustedSource: h.options?.untrustedSource })),
      });
      continue;
    }
    if (op.tool === '#state') {
      answers.push(JSON.parse(JSON.stringify(state())));
      continue;
    }
    const h = handlers.get(op.tool);
    if (!h) { answers.push({ result: { error: `Tool 'mail__${op.tool}' not found` } }); continue; }
    const required = (h.parameters.required as string[]).filter((n) => op.args[n] == null);
    if (required.length) {
      answers.push({ action: h.options?.permissionAction, result: { error: `Missing required parameter${required.length > 1 ? 's' : ''}: ${required.join(', ')}` } });
      continue;
    }
    const context = { id: 'agent-1', userId: op.user ?? 'u-1', sessionId: op.session ?? 's1', role: 'general', metadata: {} };
    const answer: Record<string, unknown> = { action: h.options?.permissionAction };
    try {
      answer.result = await h.execute(op.args, context);
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if (err instanceof ToolNotExecutedError) answer.notExecuted = message; else answer.error = message;
    }
    answers.push(JSON.parse(JSON.stringify(answer)));
  }
  // The Sent copies go out after the answers (`void appendToSent`).
  await new Promise((resolve) => setTimeout(resolve, 1500));
  writeFileSync(process.env.MAIL_OUT as string, JSON.stringify(answers));
}, 120_000);
