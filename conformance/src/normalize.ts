/**
 * Normalisation rules — the ONE place that decides which differences between
 * two runs are noise. Everything recorded (HTTP pairs, WS frames, provider
 * log, DB snapshots) passes through `normalize` before it is written, so a
 * baseline file only ever contains normalised data.
 *
 * Add a rule here when a diff is provably volatile (an id, a clock, a secret);
 * never to hide a real behaviour difference. Each rule says why it exists.
 */
import { createHash } from 'node:crypto';
import { hostname, userInfo } from 'node:os';
import * as decoding from 'lib0/decoding';
import * as Y from 'yjs';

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
    // Trajectory runs log to `<workspace>/trajectories/<UTC date>.jsonl` (src/core/trajectories/recorder.ts trajectoryPath);
    // the date is the recording day, not behaviour. Masked in DB rows too, so it never feeds the canonical id order.
    { name: 'trajectory-date', re: /(\/trajectories\/)\d{4}-\d{2}-\d{2}\.jsonl\b/g, as: '$1<date>.jsonl' },
    { name: 'iso-ts', re: /\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}(:\d{2}(\.\d+)?)?(Z|[+-]\d{2}(:?\d{2})?)?\b/g, as: '<ts>' },
    { name: 'epoch-ms', re: /\b1[6-9]\d{11}\b/g, as: '<epoch>' },
    // Direct tool executions are audited as agent `api-<Date.now() base36>` (src/api/routes/tools.ts).
    { name: 'api-agent', re: /\bapi-[0-9a-z]{8}\b/g, as: 'api-<time36>' },
    // Durations inside markup the agent sees (`<ChildResult … durationMs="51">`).
    // MCP sessions are opened with channel id `mcp-<Date.now() base36>` (mcp-server/src/client.ts createSession).
    { name: 'mcp-channel', re: /\bmcp-[0-9a-z]{8}\b/g, as: 'mcp-<time36>' },
    // A quick capture appends `- HH:MM <text>` with the wall-clock time to the daily note (notes tool capture_note).
    { name: 'capture-time', re: /(^|\n)- \d{2}:\d{2} /g, as: '$1- <hh:mm> ' },
    // A note line made a to-do ends in ` ^todo-<random anchor>` (src/shared/note-todos.ts).
    // A fresh daily note moves the archived one aside to `daily/<date>-archived-<Date.now() base36>` (NoteService.startFreshDaily).
    { name: 'archived-aside', re: /-archived-[0-9a-z]{8}\b/g, as: '-archived-<time36>' },
    // A new shared space gets the slug `space-<generateToken(6)>`, 12 random hex chars (src/core/spaces/service.ts createSpace).
    { name: 'space-slug', re: /\bspace-[0-9a-f]{12}\b/g, as: 'space-<hex12>' },
    // An API token's display prefix is `octi_` plus the first 7 of its random base64url chars (src/security/api-tokens.ts).
    // The OAuth result page's inline script carries a per-response CSP nonce, 16 random bytes in base64 (src/api/routes/oauth.ts).
    { name: 'script-nonce', re: /(<script nonce=")[A-Za-z0-9+/]{22}==(")/g, as: '$1<nonce>$2' },
    { name: 'api-token-prefix', re: /\bocti_[A-Za-z0-9_-]{7}(?![A-Za-z0-9_-])/g, as: 'octi_<prefix7>' },
    // Numbered per recording like uuids (see `normString`), so a line's anchor still has to match its to-do's `anchor`.
    { name: 'todo-anchor', re: /\^todo-([a-z0-9]{6,16})\b/g },
    // The MCP chat tool's footer (`… | Latency: 47ms`, mcp-server/src/tools/chat.ts).
    { name: 'latency-ms', re: /\bLatency: \d+ms\b/g, as: 'Latency: <num>ms' },
    { name: 'attr-duration', re: /\b(\w*(?:Ms|_ms|[Dd]uration))="\d+"/g, as: '$1="<num>"' },
    // A failing knowledge list (`GET /api/knowledge?purpose=%00`) reports whichever of its two concurrent queries
    // rejects first (src/core/rag/embeddings.ts listAll, Promise.all of the page and the count): the SQL text races.
    { name: 'knowledge-list-sql', re: /(Failed to list knowledge entries: Failed query: )[\s\S]*/g, as: '$1<racing sql>' },
    { name: 'hex', re: /\b[0-9a-f]{32,}\b/gi, as: '<hex>' },
    { name: 'b64-secret', re: /\b(?=[A-Za-z0-9+/_-]*\d)(?=[A-Za-z0-9+/_-]*[A-Z])[A-Za-z0-9+/_-]{43,}={0,2}(?![A-Za-z0-9])/g, as: '<b64>' },
  ] as Array<{ name: string; re: RegExp; as?: string }>,
  /**
   * Keys holding app-minted ids that are not uuids (gateway event ids `<random hex><seq>`, `api-<time36>`,
   * `chat-<hex8>`): a value under such a key that contains a digit is replaced by a numbered label, like uuids.
   * Values without a digit (`filesystem`, `fake-model`) are names, not ids, and stay. A webchat channel id
   * (`chat-${generateId().slice(0, 8)}`, src/api/routes/chat.ts) is random hex and has no digit in (6/16)^8 of runs:
   * it is matched by its shape, else that run left it raw, so the session row sorted after the `api` one and every
   * later sessions snapshot differed (18-chat to 46-documents-native, plan item 29).
   */
  idKeys: /^(id|.*Id|.*_id|.*Ids|.*_ids)$/,
  idValue: /^(?:(?=.*\d)[A-Za-z0-9_.:-]{8,}|chat-[0-9a-f]{8})$/,
  /**
   * Keys holding a to-do's random line anchor (`TODO_ANCHOR`, src/shared/note-todos.ts): the value is numbered like a
   * uuid and shares its label with the `^todo-<anchor>` in the note body, so a to-do pointing at another line diffs.
   */
  anchorKeys: /^(anchor|noteAnchor)$/,
  anchorValue: /^[a-z0-9]{6,16}$/,
  /**
   * Keys holding a manual order whose default is clock-derived: a new to-do gets `-(epoch ms of now())` (migration
   * 0209 todo_personal_layer). Only a negative value within `clockOrderWindowMs` of minus the normalising clock is
   * masked (normalisation runs right after capture); any other order (`3`, `-1.5`, `1e12`, `-2e12`) is behaviour and
   * diffs. Ceiling: an explicit order inside that ±1 day band around `-now` is indistinguishable from the default.
   */
  clockOrderKeys: /^(sortOrder|sort_order)$/,
  /**
   * camelCase calendar-day keys (`myDayOn`, the day a to-do was put in My Day, src/core/tasks): the backend stamps the
   * run's day, so a date-only value is relabelled `<day+N>` relative to the normalising clock's UTC day (normalisation
   * runs right after capture; `midnightWait` keeps a run off midnight). A wrong day offset still diffs. snake_case
   * `_on` columns stay under `timeKeys`.
   */
  relativeDayKeys: /[a-z]On$/,
  clockOrderWindowMs: 86_400_000,
  /**
   * Prompt-composition sections whose text starts with the worker clock line `CURRENT DATE/TIME: <long-date>` (a Brief
   * is the worker's user text, src/core/agent-worker.ts measureRootRequest): its length follows the weekday and month
   * names, so that section's chars/tokens and the totals they add to (tokens, turnTokens) are masked. Every other
   * section and prefixTokens still diff. Ceiling: a Brief length change that is not the clock is invisible in these counts.
   */
  clockSections: ['Brief'],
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
  /**
   * Gateway `event` frames by `event.type` whose emitter awaits I/O before publishing, so their place among the other
   * events is scheduling: the narration bridge (src/core/personas/narration-bridge.ts handleSpawn/handleCompleted)
   * reads the session and the persona from the DB before publishing `swarm.narration`, while the agent loop publishes
   * `agent.event`/`agent.iteration` synchronously. Each gets its own WS frame group; order within the type is kept.
   */
  asyncGatewayEvents: ['swarm.narration'],
  /**
   * HTTP response arrays compared as multisets in concurrent scenarios — only these, every other array keeps its order.
   * `at` is the key path of the array inside the response.
   * - GET /api/swarm/nodes: findByRootSession orders by created_at desc (src/core/swarm/node-repository.ts:92); sibling
   *   nodes spawned in one parallel group are created concurrently, so their relative order is scheduling.
   * - GET /api/vault (`always`: sequential scenarios too): vault.list has no ORDER BY (src/security/vault.ts list, and
   *   the Rust port's identical query in octipus-api routes/vault.rs), so rows come in heap order. An UPDATE writes a
   *   new tuple version and page pruning reuses freed line pointers whenever it happens to run, so a row updated
   *   earlier in the scenario lands before or after its siblings from run to run.
   * - GET /api/scan-folders (`always`): ScanFolderRepo.list orders by label (src/db/repositories/scan-folders.ts:34)
   *   under the database's en_US.utf8 collation, and 46-documents-native's second folder defaults its label to its
   *   absolute path under the run's work dir. That collation skips punctuation, so `/tmp/…/scan-other` sorts after
   *   `Scanner` but `/home/…/scan-other` before it: the order follows TMPDIR, which `<work>` masks.
   *   ponytail: Node's label order is then not checked by this recording; give the folders fixed labels in a
   *   re-recorded baseline if a native port must prove it.
   */
  unorderedArrays: [
    { method: 'GET', path: /^\/api\/swarm\/nodes\?/, at: ['nodes'] },
    { method: 'GET', path: /^\/api\/vault(\?|$)/, at: ['credentials'], always: true },
    { method: 'GET', path: /^\/api\/scan-folders(\?|$)/, at: [], always: true },
  ] as Array<{ method: string; path: RegExp; at: string[]; always?: boolean }>,
  /** Tables whose content is runtime bookkeeping that differs run to run. */
  excludeTables: [
    '__drizzle_migrations', // migration bookkeeping (hashes, timestamps)
    'kv_queue', // job queue rows come and go with worker timing
    'kv_store', // cache entries: TTLs and warmup timing
    'rate_limits', // window counters
  ],
  /**
   * A pgvector literal in a DB row: replaced by its dimension and a digest of its text, so the baseline stays readable
   * while any change of content still diffs (the fake provider's embedder is deterministic per input).
   */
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
    // Set by Node's in-process Companion observation loop on its own timer (src/core/companion/observation.ts), so a
    // snapshot sees it set or not depending on scheduling. The consumer moves with the companion group (4f-3).
    companion_events: ['consumed_at'],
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
export function runReplacements(run: { work: string; ref?: string; repo: string; providerUrl: string; backendOrigin: string; port: number; dbUrl: string }): Array<[string, string]> {
  // The Node reference lives inside the repo; its root stands for the repo the baseline was recorded in.
  return [[run.work, '<work>'], ...(run.ref ? [[run.ref, '<repo>'] as [string, string]] : []), [run.repo, '<repo>'], [run.providerUrl, '<provider>'], [run.backendOrigin, '<backend>'], [`127.0.0.1:${run.port}`, '<backend-host>'], [run.dbUrl, '<db>'], [`${userInfo().username}@${hostname()}`, '<account>']];
}

const CLOCK_PATTERNS = RULES.patterns.filter((p) => p.name === 'long-date' || p.name === 'http-date');

/** Clock texts masked before a raw cut (fake provider log): their length varies with the date and would move the cut. */
export function maskClocks(s: string): string {
  return CLOCK_PATTERNS.reduce((out, p) => out.replace(p.re, p.as ?? '<x>'), s);
}

/** `clockSections` applied to a prompt composition `{ sections, totals }`; any other object is returned as is. */
function maskClockSections(o: Record<string, unknown>): Record<string, unknown> {
  const { sections, totals } = o;
  const isClock = (sec: unknown) => Boolean(sec) && RULES.clockSections.includes(String((sec as { label?: unknown }).label));
  if (!Array.isArray(sections) || !totals || typeof totals !== 'object' || !sections.some(isClock)) return o;
  const num = (x: Record<string, unknown>, keys: string[]) => ({ ...x, ...Object.fromEntries(keys.filter((k) => typeof x[k] === 'number').map((k) => [k, '<num>'])) });
  return { ...o, sections: sections.map((sec) => (isClock(sec) ? num(sec as Record<string, unknown>, ['chars', 'tokens']) : sec)), totals: num(totals as Record<string, unknown>, ['tokens', 'turnTokens']) };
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
    } else if (p.name === 'todo-anchor') {
      out = out.replace(p.re, (_m, a: string) => `^todo-${label(a, ctx, 'anchor')}`);
    } else {
      out = out.replace(p.re, p.as ?? '<x>');
    }
  }
  return out;
}

/**
 * Decoded Yjs content (canonicalDocFrames): its keys are user document data, not protocol fields, so no key rule
 * (time, redact, id, anchor, clock sections) and no JSON-in-string parsing applies inside; only string patterns do.
 * Otherwise e.g. a map entry `{ updatedAt }` would mask to `<time>` and a changed value would compare equal.
 */
const DOC_CONTENT = new WeakSet<object>();

function normalizeDocContent(value: unknown, ctx: NormalizeContext): unknown {
  if (typeof value === 'string') return normString(value, ctx);
  if (Array.isArray(value)) return value.map((v) => normalizeDocContent(v, ctx));
  if (value && typeof value === 'object') {
    const obj = value as Record<string, unknown>;
    return Object.fromEntries(Object.keys(obj).sort().map((k) => [normString(k, ctx), normalizeDocContent(obj[k], ctx)]));
  }
  return value ?? null;
}

/** A `YYYY-MM-DD` day as `<day+N>` / `<day-N>` against the current UTC day; an invalid date stays as it is. */
export function relativeDay(day: string, nowMs = Date.now()): string {
  if (!/^\d{4}-\d{2}-\d{2}$/.test(day)) return day;
  const at = Date.parse(`${day}T00:00:00Z`);
  if (Number.isNaN(at) || new Date(at).toISOString().slice(0, 10) !== day) return day;
  const n = Math.round((at - Math.floor(nowMs / 86_400_000) * 86_400_000) / 86_400_000);
  return `<day${n < 0 ? '' : '+'}${n}>`;
}

/** Recursively normalise a JSON value. Object keys are sorted so key order never counts as a difference. */
export function normalize(value: unknown, ctx: NormalizeContext, key = ''): unknown {
  if (value === null || value === undefined) return value ?? null;
  if (typeof value === 'object' && DOC_CONTENT.has(value)) return normalizeDocContent(value, ctx);
  if (key && RULES.redactKeys.test(key) && !RULES.keepKeys.test(key) && (typeof value === 'string' || typeof value === 'number')) return value === '' ? '' : '<redacted>';
  if (key && typeof value === 'string' && RULES.anchorKeys.test(key) && RULES.anchorValue.test(value)) return label(value, ctx, 'anchor');
  if (key && typeof value === 'number' && RULES.clockOrderKeys.test(key) && value < 0 && Math.abs(value + Date.now()) <= RULES.clockOrderWindowMs) return '<time>';
  if (key && typeof value === 'string' && RULES.relativeDayKeys.test(key) && /^\d{4}-\d{2}-\d{2}$/.test(value)) return relativeDay(value);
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
    const obj = maskClockSections(value as Record<string, unknown>);
    return Object.fromEntries(Object.keys(obj).sort().map((k) => [normString(k, ctx), normalize(obj[k], ctx, k)]));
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

const digest = (s: string, n = 12) => createHash('sha256').update(s).digest('hex').slice(0, n);

/**
 * A DB row: excluded columns dropped, pgvector values reduced to dimension + digest, racy paths dropped after a
 * concurrent scenario. Ids are numbered through `ctx.ids` when given, else masked to `<uuid>` / `<id>`.
 */
export function normalizeRow(table: string, row: Record<string, unknown>, ctx: NormalizeContext): unknown {
  const drop = new Set(RULES.excludeColumns[table] ?? []);
  const kept: Record<string, unknown> = Object.fromEntries(Object.entries(structuredClone(row))
    .filter(([k]) => !drop.has(k))
    .map(([k, v]) => [k, typeof v === 'string' && RULES.vector.test(v) ? `<vector:${v.split(',').length}:${digest(v)}>` : v]));
  if (ctx.afterConcurrent) for (const path of RULES.racyPaths[table] ?? []) deletePath(kept, path.split('.'));
  return normalize(kept, ctx);
}

const MARKER = /<(uuid|id|anchor):\d+>/g;

/**
 * Normalise every table of a DB snapshot with ids numbered canonically, so cross-table references (a message's
 * session_id, a node's parent) stay comparable even though physical row order and insertion order are not.
 *
 * `known` holds the labels of earlier snapshots of the same recording; they are kept, so an unchanged table keeps
 * its rows. New ids are numbered in a canonical order computed by colour refinement: an id's colour is refined from
 * the (table, row) contexts it appears in, with other ids replaced by their colours, until the partition is stable;
 * ids that still share a colour and occur more than once are then individualised one at a time (first id of the
 * smallest tied colour gets its own colour, then refinement reruns), and only then are rows visited by table name and
 * canonical form and new ids numbered by first appearance. Without that step tied rows were taken in physical order
 * class by class, so two symmetric ids tied in several row classes (a deleted note's 200 and 404 audit rows) could
 * pair up differently when the physical row order changed.
 * Ids occurring once are not individualised: rows tied on them differ only by those ids and are interchangeable.
 * Ceiling: the individualised id is the first in row order, canonical only when tied ids are symmetric (true for the
 * 34-notes-native snapshots, which number the same under shuffled row orders); graphs colour refinement cannot split
 * (CFI-like) could still flake.
 * Labels carried in `known` are fixed: ids symmetric when first seen and told apart only in a later snapshot keep
 * their first labels.
 */
export function normalizeTables(raw: Record<string, Array<Record<string, unknown>>>, ctx: NormalizeContext, known: ReadonlyMap<string, string> = new Map()): { tables: Record<string, unknown[]>; ids: Map<string, string> } {
  const marks = new Map<string, string>(); // id value → per-call marker `<kind:n>`
  const tables = Object.keys(raw).sort();
  const templates = tables.map((t) => (raw[t] ?? []).map((r) => JSON.stringify(normalizeRow(t, r, { ...ctx, ids: marks }))));
  const valueOf = new Map([...marks].map(([v, m]) => [m, v]));
  const kind = (m: string) => m.slice(1, m.indexOf(':'));
  let colour = new Map([...valueOf].map(([m, v]) => [m, known.get(v) ?? `<${kind(m)}>`]));
  const render = (tpl: string, self?: string) => tpl.replace(MARKER, (m) => (m === self ? '<self>' : (colour.get(m) as string)));
  const refine = () => {
    for (let round = 0; round < 16; round++) {
      const seen = new Map<string, string[]>();
      templates.forEach((rows, ti) => {
        for (const tpl of rows) for (const m of new Set(tpl.match(MARKER))) {
          if (!seen.has(m)) seen.set(m, []);
          (seen.get(m) as string[]).push(`${tables[ti]}\t${render(tpl, m)}`);
        }
      });
      const next = new Map([...colour].map(([m, c]) => [m, known.has(valueOf.get(m) as string) ? c : `<${kind(m)}#${digest(`${c}\n${(seen.get(m) ?? []).sort().join('\n')}`)}>`]));
      const stable = new Set(next.values()).size === new Set(colour.values()).size;
      colour = next;
      if (stable) break;
    }
  };
  refine();
  const uses = new Map<string, number>();
  for (const rows of templates) for (const tpl of rows) for (const m of tpl.match(MARKER) ?? []) uses.set(m, (uses.get(m) ?? 0) + 1);
  for (;;) {
    const tied = new Map<string, string[]>();
    for (const [m, c] of colour) if ((uses.get(m) ?? 0) > 1) tied.set(c, [...(tied.get(c) ?? []), m]);
    const smallest = [...tied].filter(([, ms]) => ms.length > 1).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))[0];
    if (!smallest) break;
    colour.set(smallest[1][0], `${smallest[0]}!`);
    refine();
  }
  const ids = new Map(known);
  const final = new Map<string, string>();
  templates.forEach((rows) => {
    for (const tpl of rows.map((r) => [render(r), r] as const).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)).map(([, r]) => r)) {
      for (const m of tpl.match(MARKER) ?? []) {
        if (final.has(m)) continue;
        const v = valueOf.get(m) as string;
        if (!ids.has(v)) ids.set(v, `<${kind(m)}:${ids.size + 1}>`);
        final.set(m, ids.get(v) as string);
      }
    }
  });
  return {
    tables: Object.fromEntries(tables.map((t, ti) => [t, sortRows(templates[ti].map((tpl) => JSON.parse(tpl.replace(MARKER, (m) => final.get(m) as string))))])),
    ids,
  };
}

/** Stable order for rows whose physical order is not part of the contract. */
export function sortRows(rows: unknown[]): unknown[] {
  return rows.map((r) => [JSON.stringify(r), r] as const).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0)).map(([, r]) => r);
}

/**
 * `unorderedArrays` applied to normalised HTTP pairs: only the listed response arrays are sorted, nothing else.
 * Outside concurrent scenarios (`concurrent` false) only the `always` rules apply.
 */
export function sortUnorderedArrays<T extends { method: string; path: string; response: unknown }>(http: T[], concurrent = true): T[] {
  return http.map((pair) => {
    const rule = RULES.unorderedArrays.find((r) => (concurrent || r.always) && r.method === pair.method && r.path.test(pair.path));
    if (!rule) return pair;
    const sortAt = (v: unknown, [head, ...rest]: string[]): unknown => {
      if (head === undefined) return Array.isArray(v) ? sortRows(v) : v;
      if (!v || typeof v !== 'object' || Array.isArray(v) || !(head in v)) return v;
      return { ...(v as Record<string, unknown>), [head]: sortAt((v as Record<string, unknown>)[head], rest) };
    };
    return { ...pair, response: sortAt(pair.response, rule.at) };
  });
}

const frameType = (f: { dir: string; data: unknown }) => {
  const d = f.data && typeof f.data === 'object' ? (f.data as { type?: unknown; event?: { type?: unknown } }) : undefined;
  const async = d?.type === 'event' && RULES.asyncGatewayEvents.includes(String(d.event?.type));
  return `${f.dir}:${d ? String(d.type) : ''}${async ? `:${String(d.event?.type)}` : ''}`;
};

/**
 * One WS stream in canonical form: `dropWsTypes` and `dropGatewayEvents` removed, frames grouped by direction + type, an
 * `asyncGatewayEvents` event type counting as its own type (groups sorted),
 * arrival order kept within a group. Command replies, bus events and the close frame come from independent
 * emitters whose interleaving is not part of the contract; the order of frames of one type is.
 */
export function canonicalWsFrames<T extends { dir: string; data: unknown }>(raw: T[]): T[] {
  const frames = canonicalDocFrames(raw);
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

/**
 * Live-document frames (`doc.*`, src/core/docs/hub.ts) carry Yjs bytes whose client ids are random per process
 * (`new Y.Doc()`) and an `epoch` of 9 random bytes per opened document. Within one WS stream, in arrival order:
 * - `epoch` → `<epoch:n>` by first appearance, so a frame naming a stale epoch still differs from the current one;
 * - `state` / `update` (Yjs updates) → their decoded structs (id, origins, parent, parentSub, full content payload)
 *   and delete set;
 * - `stateVector` → `[client label, clock]` pairs;
 * - `doc.awareness` `update` → `[client label, clock, state]` entries.
 * Client ids → `c<n>`. A client keeps the label it first got; clients new in a frame are labelled in the order of
 * what they wrote (rendered with unlabelled refs as `?`), never by their numeric id, which decides the wire order
 * (`Y.encodeStateAsUpdate` writes clients by descending id). Entries are emitted in label order.
 * Clocks, lengths, parents, content, deletes and awareness states stay, so any content difference still diffs.
 * Bytes that do not decode, and non-string values, are kept as `{ undecodable: <raw> }`, so they diff and no key
 * rule masks them (`update` ends in `date`). Decoded results are marked DOC_CONTENT: `normalize` applies only string
 * patterns inside them, never key rules, so user keys such as `updatedAt` keep their values.
 */
export function canonicalDocFrames<T extends { dir: string; data: unknown }>(frames: T[]): T[] {
  const epochs = new Map<string, string>();
  const clients = new Map<number, number>();
  type Lab = (id: number) => string;
  const known: Lab = (id) => (clients.has(id) ? `c${clients.get(id)}` : '?');
  const final: Lab = (id) => `c${clients.get(id)}`;
  /** Labels the clients new in this frame by their rendered signature (ties are indistinguishable writers). */
  const assign = (ids: Iterable<number>, signature: (id: number) => string) => {
    const fresh = [...new Set(ids)].filter((id) => !clients.has(id)).map((id) => [signature(id), id] as const);
    // ponytail: two new writers with byte-identical signatures keep wire order; only cross refs could tell them apart.
    fresh.sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0));
    for (const [, id] of fresh) clients.set(id, clients.size + 1);
  };
  const byLabel = (a: number, b: number) => (clients.get(a) as number) - (clients.get(b) as number);
  const bytes = (b64: string) => new Uint8Array(Buffer.from(b64, 'base64'));
  const payload = (v: unknown): unknown => {
    if (v instanceof Uint8Array) return { bytes: Buffer.from(v).toString('base64') };
    if (v instanceof Y.Doc) return { doc: v.guid };
    if (v instanceof Y.AbstractType) return { yType: v.constructor.name, ...(v instanceof Y.XmlElement ? { nodeName: v.nodeName } : {}) };
    return v;
  };
  const update = (b64: string): unknown => {
    const { structs, ds } = Y.decodeUpdate(bytes(b64));
    const render = (lab: Lab) => (s: (typeof structs)[number]) => {
      const ref = (id: { client: number; clock: number } | null) => (id ? `${lab(id.client)}:${id.clock}` : null);
      const item = s instanceof Y.Item ? s : null;
      const parent = item?.parent;
      return {
        kind: s.constructor.name,
        id: ref(s.id),
        length: s.length,
        ...(item
          ? { origin: ref(item.origin), rightOrigin: ref(item.rightOrigin), parent: typeof parent === 'string' || parent === null ? parent : parent instanceof Y.ID ? ref(parent) : payload(parent), parentSub: item.parentSub }
          : {}),
        ...(item ? { content: item.content.constructor.name, payload: Object.fromEntries(Object.entries(item.content).map(([k, v]) => [k, payload(v)])) } : {}),
      };
    };
    const deletes = (id: number) => (ds.clients.get(id) ?? []).map((d) => [d.clock, d.len]);
    const ids = [...structs.map((s) => s.id.client), ...ds.clients.keys()];
    assign(ids, (id) => JSON.stringify([structs.filter((s) => s.id.client === id).map(render(known)), deletes(id)]));
    const order = (s: (typeof structs)[number], t: (typeof structs)[number]) => byLabel(s.id.client, t.id.client) || s.id.clock - t.id.clock;
    return {
      structs: [...structs].sort(order).map(render(final)),
      deletes: [...ds.clients.keys()].sort(byLabel).map((id) => [final(id), deletes(id)]),
    };
  };
  const stateVector = (b64: string): unknown => {
    const sv = Y.decodeStateVector(bytes(b64));
    assign(sv.keys(), (id) => String(sv.get(id)).padStart(16, '0'));
    return [...sv.keys()].sort(byLabel).map((id) => [final(id), sv.get(id)]);
  };
  const awareness = (b64: string): unknown => {
    const dec = decoding.createDecoder(bytes(b64));
    const n = decoding.readVarUint(dec);
    const entries = Array.from({ length: n }, () => {
      const id = decoding.readVarUint(dec);
      const clock = decoding.readVarUint(dec);
      return { id, clock, state: JSON.parse(decoding.readVarString(dec)) as unknown };
    });
    assign(entries.map((e) => e.id), (id) => JSON.stringify(entries.filter((e) => e.id === id).map((e) => [e.clock, e.state])));
    return [...entries].sort((a, b) => byLabel(a.id, b.id)).map((e) => [final(e.id), e.clock, e.state]);
  };
  const decoded = (fn: (b64: string) => unknown, v: unknown) => {
    if (typeof v !== 'string') return { undecodable: v };
    // A failed decode may have labelled clients already; restore so the bytes leave no trace.
    const before = new Map(clients);
    try {
      const out = fn(v);
      if (out && typeof out === 'object') DOC_CONTENT.add(out);
      return out;
    } catch {
      clients.clear();
      for (const [k, l] of before) clients.set(k, l);
      return { undecodable: v };
    }
  };
  return frames.map((f) => {
    const d = f.data as Record<string, unknown> | null;
    if (!d || typeof d !== 'object' || typeof d.type !== 'string' || !d.type.startsWith('doc.')) return f;
    const out: Record<string, unknown> = { ...d };
    if (typeof d.epoch === 'string') {
      if (!epochs.has(d.epoch)) epochs.set(d.epoch, `<epoch:${epochs.size + 1}>`);
      out.epoch = epochs.get(d.epoch);
    }
    if ('state' in d) out.state = decoded(update, d.state);
    if ('stateVector' in d) out.stateVector = decoded(stateVector, d.stateVector);
    if ('update' in d) out.update = decoded(d.type === 'doc.awareness' ? awareness : update, d.update);
    return { ...f, data: out };
  });
}
