/**
 * Normalisation rules — the ONE place that decides which differences between
 * two runs are noise. Everything recorded (HTTP pairs, WS frames, provider
 * log, DB snapshots) passes through `normalize` before it is written, so a
 * baseline file only ever contains normalised data.
 *
 * Add a rule here when a diff is provably volatile (an id, a clock, a secret);
 * never to hide a real behaviour difference. Each rule says why it exists.
 */

export const RULES = {
  /** Object keys whose value is a secret or derived from one: always replaced. */
  redactKeys: /(token|secret|password|passphrase|hash|salt|nonce|cookie|signature|api_?key|apikey|credential|ciphertext|encrypted|(^|_)iv$|auth_tag|authtag|challenge)/i,
  /** Exceptions to `redactKeys`: token COUNTS are data, not secrets. */
  keepKeys: /(tokens|Tokens|_tokens|token_?count|TokenCount|tokensUsed)$/,
  /** Keys holding wall-clock values (ISO strings or epoch numbers). */
  timeKeys: /(At|_at|_on|Time|_time|time|timestamp|Timestamp|date|Date|expires|Expires|expiry|created|updated|lastSeen|last_seen|since|until|heartbeat|started|finished|completed|nextRun|next_run|lastRun|last_run|deadline)$/,
  /** Keys holding measured durations / counters of work done by the clock. */
  durationKeys: /(ms|Ms|_ms|duration|Duration|latency|Latency|elapsed|Elapsed|uptime|Uptime|took|Took|memory|Memory|rss|heapUsed|heapTotal|cpu|pid|loadavg|freeMem|totalMem)$/,
  /** Value patterns replaced wherever they occur inside a string, in order. */
  patterns: [
    // UUIDs: numbered per recording by first appearance so references stay checkable (see `numberIds`).
    // Lookarounds instead of \b: app ids embed uuids after `_` (`run_<uuid>`), which \b does not split.
    { name: 'uuid', re: /(?<![0-9a-f])[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?![0-9a-f])/gi },
    // Mid-string truncation (`<text>… [856 more chars]`) can split a uuid; the count depends on volatile lengths.
    { name: 'cut-uuid', re: /(?<![0-9a-f])[0-9a-f]{8}(-[0-9a-f]{0,12}){0,4}(?=…)/gi, as: '<uuid-cut>' },
    { name: 'more-chars', re: /… \[\d+ more chars\]/g, as: '… [<n> more chars]' },
    { name: 'jwt', re: /\beyJ[\w-]+\.[\w-]+\.[\w-]+/g, as: '<jwt>' },
    // Human-readable clock in prompt context ("Tue, 24 Nov 2026 10:04:51 GMT").
    { name: 'http-date', re: /\b(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{1,2} [A-Z][a-z]{2} \d{4} \d{2}:\d{2}:\d{2} GMT\b/g, as: '<http-date>' },
    // Prompt clock line ("Tuesday, November 24, 2026 10:10 (UTC)").
    { name: 'long-date', re: /\b(Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday), [A-Z][a-z]+ \d{1,2}, \d{4} \d{1,2}:\d{2}( \([A-Za-z/_+-]+\))?/g, as: '<long-date>' },
    { name: 'iso-ts', re: /\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}(:?\d{2})?)?\b/g, as: '<ts>' },
    { name: 'epoch-ms', re: /\b1[6-9]\d{11}\b/g, as: '<epoch>' },
    // Direct tool executions are audited as agent `api-<Date.now() base36>` (src/api/routes/tools.ts).
    { name: 'api-agent', re: /\bapi-[0-9a-z]{8}\b/g, as: 'api-<time36>' },
    // Durations inside markup the agent sees (`<ChildResult … durationMs="51">`).
    { name: 'attr-duration', re: /\b(\w*(?:Ms|_ms|[Dd]uration))="\d+"/g, as: '$1="<num>"' },
    { name: 'hex', re: /\b[0-9a-f]{32,}\b/gi, as: '<hex>' },
    { name: 'b64-secret', re: /\b(?=[A-Za-z0-9+/_-]*\d)(?=[A-Za-z0-9+/_-]*[A-Z])[A-Za-z0-9+/_-]{43,}={0,2}(?![A-Za-z0-9])/g, as: '<b64>' },
  ] as Array<{ name: string; re: RegExp; as?: string }>,
  /**
   * Keys holding app-minted ids that are not uuids (gateway event ids `<random hex><seq>`, `api-<time36>`,
   * `chat-<hex8>`): a value under such a key that contains a digit is replaced by a numbered label, like uuids.
   * Values without a digit (`filesystem`, `fake-model`) are names, not ids, and stay.
   */
  idKeys: /^(id|.*Id|.*_id|.*Ids|.*_ids)$/,
  idValue: /^(?=.*\d)[A-Za-z0-9_.:-]{8,}$/,
  /**
   * A string the app truncated (ends in `…` / `...`) was cut at a raw length; masking volatile parts before the
   * cut (a 2- vs 3-digit duration becomes `<num>`) shifts where the cut lands, so it is compared up to its raw
   * length minus N chars, and a multi-line string only up to its last complete line: text assembled from parts
   * (child results under headers with durations) varies in raw length, which moves the cut by a few chars.
   * Ceiling: a mask that shrinks text by more than N chars before the cut, or a cut that moves across a line
   * break, can still differ.
   */
  truncatedTail: 40,
  /** HTTP statuses that are client back-off noise (APIClient retries them). */
  dropStatuses: [429],
  /** WS frame types that are timing noise, not contract (heartbeats, metrics ticks). */
  dropWsTypes: ['ping', 'pong', 'heartbeat', 'metrics', 'system.metrics', 'presence', 'typing'],
  /**
   * Gateway `event` frames by `event.type` that race the client: `session.stats` is published fire-and-forget after
   * a turn (src/core/gateway/message-handler.ts publishSessionStats), so whether it beats the suite closing the socket
   * is scheduling. Its numbers come from the cost log, which the DB snapshot compares.
   */
  dropGatewayEvents: ['session.stats'],
  /** Tables whose content is runtime bookkeeping that differs run to run. */
  excludeTables: [
    '__drizzle_migrations', // migration bookkeeping (hashes, timestamps)
    'kv_queue', // job queue rows come and go with worker timing
    'kv_store', // cache entries: TTLs and warmup timing
    'rate_limits', // window counters
  ],
  /** A pgvector literal in a DB row: reduced to its dimension; the content is fixed by the fake provider's deterministic embedder. */
  vector: /^\[-?\d+(\.\d+)?(e-?\d+)?(,-?\d+(\.\d+)?(e-?\d+)?){7,}\]$/,
  /**
   * Row values (column or dotted path into a json column) dropped once a concurrent scenario has run, and in every
   * later snapshot since the value carries over. Each is a race in the backend, decided by scheduling:
   * - vault.access_count: read-modify-write without a lock (src/security/vault.ts getCredential) loses increments.
   * - sessions.context.activeAgentId / currentTopic: every concurrent spawn writes them (src/core/agent-manager.ts
   *   spawn), the last writer wins.
   * Sequential scenarios still compare them.
   */
  racyPaths: { vault: ['access_count'], sessions: ['context.activeAgentId', 'context.currentTopic'] } as Record<string, string[]>,
  /** Columns dropped from DB rows (vectors are digested, not dropped — see `normalizeRow`). */
  excludeColumns: {
    agent_events: ['id'], // serial; concurrent agent events insert in either order
    run_events: ['seq'], // global sequence; parallel children append in either order
  } as Record<string, string[]>,
};

export interface NormalizeContext {
  /** uuid → stable label, per recording. When absent, uuids become `<uuid>` (used for DB rows, whose order is not stable before sorting). */
  ids?: Map<string, string>;
  /** Literal strings (temp paths, ports) replaced before the patterns. */
  replace: Array<[string, string]>;
  /** A concurrent scenario has run in this recording: `racyPaths` are dropped from DB rows. */
  afterConcurrent?: boolean;
}

/**
 * Literal per-run values (temp work dir, repository checkout path, ports of the backend / fake provider / database)
 * → fixed placeholders. They vary by run or machine and are not behaviour; an origin is replaced before its host.
 */
export function runReplacements(run: { work: string; repo: string; providerUrl: string; backendOrigin: string; port: number; dbUrl: string }): Array<[string, string]> {
  return [[run.work, '<work>'], [run.repo, '<repo>'], [run.providerUrl, '<provider>'], [run.backendOrigin, '<backend>'], [`127.0.0.1:${run.port}`, '<backend-host>'], [run.dbUrl, '<db>']];
}

const HAS_UUID = new RegExp(RULES.patterns[0].re.source, 'i');

function label(value: string, ctx: NormalizeContext, kind: string): string {
  if (!ctx.ids) return `<${kind}>`;
  const key = value.toLowerCase();
  if (!ctx.ids.has(key)) ctx.ids.set(key, `<${kind}:${ctx.ids.size + 1}>`);
  return ctx.ids.get(key) as string;
}

function normString(s: string, ctx: NormalizeContext): string {
  // Both runs' normalised strings are prefixes of the same normalised whole, so cutting them at the same
  // point (raw length minus the tail, raw lengths being equal for equal truncation) makes them equal.
  if (/(…|\.\.\.)$/.test(s) && s.length > RULES.truncatedTail * 2) {
    const head = normString(s.replace(/(…|\.\.\.)$/, ''), ctx).slice(0, s.length - RULES.truncatedTail);
    const nl = head.lastIndexOf('\n');
    return `${nl > 0 ? head.slice(0, nl + 1) : head}<…truncated>`;
  }
  let out = s;
  for (const [from, to] of ctx.replace) if (from) out = out.split(from).join(to);
  for (const p of RULES.patterns) {
    if (p.name === 'uuid') {
      out = out.replace(p.re, (m) => label(m, ctx, 'uuid'));
    } else {
      out = out.replace(p.re, p.as ?? '<x>');
    }
  }
  return out;
}

/** Recursively normalise a JSON value. Object keys are sorted so key order never counts as a difference. */
export function normalize(value: unknown, ctx: NormalizeContext, key = ''): unknown {
  if (value === null || value === undefined) return value ?? null;
  if (key && RULES.redactKeys.test(key) && !RULES.keepKeys.test(key) && (typeof value === 'string' || typeof value === 'number')) return value === '' ? '' : '<redacted>';
  if (key && RULES.timeKeys.test(key) && (typeof value === 'string' || typeof value === 'number')) return '<time>';
  if (key && RULES.durationKeys.test(key) && typeof value === 'number') return '<num>';
  // An id the string patterns already recognise (uuid, api-<time36>) keeps that more specific form.
  if (key && typeof value === 'string' && RULES.idKeys.test(key) && RULES.idValue.test(value) && !HAS_UUID.test(value) && normString(value, { replace: ctx.replace }) === value) return label(value, ctx, 'id');
  if (typeof value === 'string') {
    // A string that is itself JSON is normalised structurally (e.g. jsonb text, WS payloads).
    if (/^\s*[[{]/.test(value)) {
      try {
        return { $json: normalize(JSON.parse(value), ctx) };
      } catch { /* not JSON: fall through to string rules */ }
    }
    return normString(value, ctx);
  }
  if (Array.isArray(value)) return value.map((v) => normalize(v, ctx));
  if (typeof value === 'object') {
    const out: Record<string, unknown> = {};
    for (const k of Object.keys(value as object).sort()) out[normString(k, ctx)] = normalize((value as Record<string, unknown>)[k], ctx, k);
    return out;
  }
  return value;
}

function deletePath(obj: Record<string, unknown>, [head, ...rest]: string[]): void {
  if (!rest.length) {
    delete obj[head];
    return;
  }
  const next = obj[head];
  if (next && typeof next === 'object' && !Array.isArray(next)) deletePath(next as Record<string, unknown>, rest);
}

/** A DB row: excluded columns dropped, pgvector values reduced to their length (content is covered by the provider's deterministic embedder). */
export function normalizeRow(table: string, row: Record<string, unknown>, ctx: NormalizeContext): unknown {
  const drop = new Set(RULES.excludeColumns[table] ?? []);
  const kept: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(row)) {
    if (drop.has(k)) continue;
    kept[k] = typeof v === 'string' && RULES.vector.test(v) ? `<vector:${v.split(',').length}>` : v;
  }
  if (ctx.afterConcurrent) for (const path of RULES.racyPaths[table] ?? []) deletePath(kept, path.split('.'));
  return normalize(kept, { ...ctx, ids: undefined });
}

/** Stable order for rows whose physical order is not part of the contract. */
export function sortRows(rows: unknown[]): unknown[] {
  return rows.map((r) => [JSON.stringify(r), r] as const).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)).map(([, r]) => r);
}

/** Every array, at any depth, in stable order: for responses of concurrent scenarios whose list order follows completion order. */
export function sortArraysDeep(value: unknown): unknown {
  if (Array.isArray(value)) return sortRows(value.map(sortArraysDeep));
  if (value && typeof value === 'object') return Object.fromEntries(Object.entries(value).map(([k, v]) => [k, sortArraysDeep(v)]));
  return value;
}

const frameType = (f: { dir: string; data: unknown }) => `${f.dir}:${f.data && typeof f.data === 'object' ? String((f.data as { type?: unknown }).type) : ''}`;

/**
 * One WS stream in canonical form: `dropWsTypes` and `dropGatewayEvents` removed, frames grouped by direction + type (groups sorted),
 * arrival order kept within a group. Command replies, bus events and the close frame come from independent
 * emitters whose interleaving is not part of the contract; the order of frames of one type is.
 */
export function canonicalWsFrames<T extends { dir: string; data: unknown }>(frames: T[]): T[] {
  const dropped = (data: unknown) => {
    if (!data || typeof data !== 'object') return false;
    const d = data as { type?: unknown; event?: { type?: unknown } };
    return RULES.dropWsTypes.includes(String(d.type)) || (d.type === 'event' && RULES.dropGatewayEvents.includes(String(d.event?.type)));
  };
  const kept = frames.filter((f) => !dropped(f.data));
  const groups = new Map<string, T[]>();
  for (const f of kept) groups.set(frameType(f), [...(groups.get(frameType(f)) ?? []), f]);
  return [...groups.keys()].sort().flatMap((k) => groups.get(k) as T[]);
}
