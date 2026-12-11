/**
 * Plugin packages (docs/PLUGIN-PACKAGES.md): the shapes the server and the web
 * share. Dependency-free so `web/` imports it as is; the manifest is parsed
 * and checked in src/plugins/packages/manifest.ts.
 */
import type { PluginDeclarationItem, PluginGuidanceWarning } from './plugin-declarations';
import type { FieldDef } from './record-fields';
import type { PluginSetupDecl } from './plugin-setup';

/** The manifest file at a package's root. */
export const PLUGIN_MANIFEST_FILE = 'octipus-plugin.json';

/** The longest value a plugin package secret holds (`PUT /api/plugin-packages/:name/secrets/:key`). */
export const MAX_PLUGIN_SECRET_LENGTH = 10_000;

/** The manifest contract this host reads (`apiVersion`, same MAJOR, MINOR not newer). */
export const PLUGIN_PACKAGE_API_VERSION = '1.3.0';

/**
 * What a tool does, as its package declares it. The host decides the
 * permission from it, and the declaration can only make a tool stricter:
 *
 * - `read`: reads only. Default ALLOW.
 * - `write`: changes data in the system it connects to. Default ASK.
 * - `external`: an effect outside the organisation — a payment, a message to
 *   a person, a post. Always ASK: a permission rule cannot lower it, and an
 *   unattended run is refused.
 *
 * A tool the package does not declare is hidden and refused.
 */
export const PLUGIN_TOOL_EFFECTS = ['read', 'write', 'external'] as const;
export type PluginToolEffect = (typeof PLUGIN_TOOL_EFFECTS)[number];

export interface PluginToolDecl {
  effect: PluginToolEffect;
  /** One line shown at install time. */
  description?: string;
}

/** A credential the package needs, stored in the vault and handed to it as an environment variable of the same name. */
export interface PluginSecretDecl {
  /** The environment variable name, e.g. `FINAPI_CLIENT_SECRET`. */
  key: string;
  label: string;
  help?: string;
  required?: boolean;
}

export interface PluginManifest extends PluginManifestContributions {
  /** Lower-case package name, e.g. `finapi`. */
  name: string;
  version: string;
  apiVersion: string;
  /** Shown in the plugin list. */
  title: string;
  description: string;
  publisher?: string;
  homepage?: string;
  /**
   * How the host starts the package: a local MCP server over stdio, in the
   * package directory. Required for runtime `package`; absent for `in-process`.
   */
  server?: {
    command: string;
    args?: string[];
    /** Per-request timeout for slow tools, in milliseconds. */
    requestTimeoutMs?: number;
  };
  /**
   * Every tool the package offers and what it does. Required for runtime
   * `package`; absent for `in-process` (its tools are registered with
   * `octi.registerTool`, each with its own effect).
   */
  tools?: Record<string, PluginToolDecl>;
  /** Hosts the package talks to. Shown at install; the sandbox gets network only when there is at least one. */
  network?: string[];
  /**
   * The highest protection level (1-4, docs/plans/business-os.md C6) of data
   * the package may see. Recorded now; enforced by the privacy gateway.
   */
  maxProtection?: 1 | 2 | 3 | 4;
  /** Non-secret settings, handed to the package as `OCTIPUS_SETTING_<KEY>`. */
  settings?: FieldDef[];
  /** Guided configuration using existing environments, folders and connections. */
  setup?: PluginSetupDecl;
  secrets?: PluginSecretDecl[];
  /** Pages shown in the web app (see "Pages and host API" below). */
  ui?: PluginUiDecl;
  /** Host API scopes the package asks for (see "Pages and host API" below). */
  host?: PluginHostScope[];
  /**
   * What the package says about the prompts of its `model:complete` calls
   * (see "Model calls on CLI lanes" below). Absent: untrusted.
   */
  model?: PluginModelDecl;
  /**
   * The per-user store (see "The store" below): the host keeps small JSON
   * values for the package, separately for each user. Needs the host scope
   * `store:read` and/or `store:write`.
   */
  store?: PluginStoreDecl;
  /**
   * Dashboards the host draws with its own components (docs/PLUGIN-PACKAGES.md#dashboards):
   * each widget's data is what one of the package's `read` tools returns.
   */
  dashboards?: PluginDashboardDecl[];
  /** Downloadable services installed manually outside the plugin sandbox. */
  companions?: PluginCompanionDecl[];
}

export interface PluginCompanionDecl {
  id: string;
  title: string;
  description: string;
  optional: boolean;
  runsOn: string;
  platforms: Array<'linux' | 'macos' | 'windows'>;
  requirements: string[];
  dataAccess: string[];
  privileges: string;
  installation: 'manual';
  bundle: string;
  guide: string;
}

// ── Dashboards (docs/PLUGIN-PACKAGES.md#dashboards) ─────────────────────────

/** The widgets the host draws. Nothing of the package runs in the browser. */
export const PLUGIN_WIDGET_TYPES = ['stat', 'list', 'table', 'chart', 'text'] as const;
export type PluginWidgetType = (typeof PLUGIN_WIDGET_TYPES)[number];

/** How often a widget may refresh while it is shown, at least and at most (seconds). */
export const PLUGIN_WIDGET_MIN_REFRESH_SECONDS = 60;
export const PLUGIN_WIDGET_MAX_REFRESH_SECONDS = 86_400;

/** One widget: its data is what `tool` (a `read` tool of the package) returns for `input`. */
export interface PluginWidgetDecl {
  /** Unique in its dashboard: lower-case letters, digits and `-`. */
  id: string;
  type: PluginWidgetType;
  title: string;
  tool: string;
  /** The tool's arguments, fixed in the manifest (nothing from the browser reaches the tool). */
  input?: Record<string, unknown>;
  /** Refresh while shown, every so many seconds (60 to 86400); none: on open and on demand only. */
  refreshSeconds?: number;
  /** Columns it spans in a three-column grid; 1 by default. */
  width?: 1 | 2 | 3;
}

export interface PluginDashboardDecl {
  /** Unique in the package: lower-case letters, digits and `-`. */
  id: string;
  title: string;
  /** A lucide icon name for the sidebar. */
  icon?: string;
  widgets: PluginWidgetDecl[];
}

/** A dashboard of an enabled package, as the sidebar lists it (`GET /api/plugin-ui`). */
export interface PluginDashboardLink {
  plugin: string;
  pluginTitle: string;
  id: string;
  title: string;
  icon: string | null;
}

/** A dashboard as the app draws it (`GET /api/plugins/:name/dashboards/:id`): its widgets, without their tools or input. */
export interface PluginDashboardView extends PluginDashboardLink {
  widgets: Array<{ id: string; type: PluginWidgetType; title: string; width: 1 | 2 | 3; refreshSeconds: number | null }>;
}

export type PluginWidgetTone = 'good' | 'warn' | 'bad' | 'neutral';

/** A link in a widget: https, to a host the package declares in `network`. */
export interface PluginWidgetLink { url: string; label?: string }

/** A table cell or chart value. */
export type PluginWidgetValue = string | number | boolean | null;

/**
 * What a widget's tool returns (as JSON text or structured content), checked
 * by the host against its widget type before anything is drawn
 * (src/plugins/packages/dashboard-data.ts). Text is drawn as text.
 */
export type PluginWidgetData =
  | { type: 'stat'; value: number | string; label?: string; unit?: string; delta?: number; tone?: PluginWidgetTone; caption?: string; updatedAt?: string }
  | { type: 'list'; items: Array<{ title: string; subtitle?: string; value?: string; tone?: PluginWidgetTone; link?: PluginWidgetLink }>; updatedAt?: string }
  | {
    type: 'table';
    columns: Array<{ key: string; label: string; align?: 'left' | 'right' }>;
    rows: Array<{ values: Record<string, PluginWidgetValue>; tone?: PluginWidgetTone; link?: PluginWidgetLink }>;
    updatedAt?: string;
  }
  | { type: 'chart'; kind: 'bar' | 'line' | 'area' | 'pie'; x: string; series: Array<{ key: string; label: string }>; points: Array<Record<string, PluginWidgetValue>>; updatedAt?: string }
  | { type: 'text'; text: string; updatedAt?: string };

/** An installed package as the API returns it. */
/**
 * How a package's network is held on this host (docs/PLUGIN-PACKAGES.md#network):
 *
 * - `offline` — it declares no host and the sandbox gives it no network;
 * - `restricted` — it declares hosts and reaches only those, through the
 *   egress proxy, with direct network off in the sandbox;
 * - `not_enforced` — no sandbox wraps it on this platform (sandbox off, no
 *   bwrap/firejail on Linux, no sandbox-exec on macOS, no native Windows helper): the
 *   declared hosts are advice, and a package with hosts is only pointed at
 *   the proxy;
 * - `refused` — `security.shellSandbox` is `required` and no runner can
 *   enforce it here, so the server is not started at all.
 */
export interface PluginNetworkStatus {
  state: 'offline' | 'restricted' | 'not_enforced' | 'refused';
  /** A sentence for the operator. */
  detail: string;
}

/** The signature state of a package's approved content (docs/PLUGIN-PACKAGES.md#signed-packages). */
export interface PluginSignatureStatus {
  status: 'valid' | 'unsigned' | 'unknown_key' | 'revoked' | 'expired' | 'invalid' | 'changed';
  keyId: string | null;
  /** The publisher named in plugins.trustedPublishers, when the key is listed there. */
  publisher: string | null;
  /** A sentence for the operator. */
  detail: string;
}

/** A package one of `plugins.registries` lists (`GET /api/plugin-packages/registry`). */
export interface PluginRegistryEntry {
  /** The registry's `name` in the config. */
  registry: string;
  name: string;
  version: string;
  description: string | null;
  /** The https tarball (.tar.gz). */
  url: string;
  /** The sha256 of the tarball, `sha256:<hex>`, checked before it is unpacked. */
  sha256: string;
  /** The version installed here, or null. */
  installedVersion: string | null;
}

export interface PluginRegistryListing {
  packages: PluginRegistryEntry[];
  /** Registries that could not be read, and why; their packages are missing from the list. */
  errors: Array<{ registry: string; error: string }>;
}

export interface PluginPackageView {
  name: string;
  version: string;
  manifest: PluginManifest;
  enabled: boolean;
  settings: Record<string, string | number | boolean>;
  /** Which declared secrets have a value in the vault (never the values). */
  secretsSet: string[];
  /** Why the package is not running, when it should be. */
  problem: string | null;
  /** Whether its network is actually limited on this host, and how. */
  network: PluginNetworkStatus;
  /** Whether its MCP server is connected right now. */
  connected: boolean;
  /**
   * The hash its files were approved with (`sha256:<hex>`, docs/PLUGIN-PACKAGES.md#content-pinning);
   * null until the first start of a package installed before pinning.
   */
  contentHash: string | null;
  /**
   * What its files hash to now, when they do not match `contentHash` (the
   * problem is the hash mismatch): the hash to review and approve with
   * `approveContent`. Null otherwise.
   */
  actualHash: string | null;
  /**
   * The trusted publisher (`plugins.trustedPublishers`) whose valid signature
   * covers `contentHash` (docs/PLUGIN-PACKAGES.md#signed-packages), recomputed
   * for each view against the keys trusted now and the approved signature
   * file; null for unsigned content, an untrusted or removed key, a changed
   * signature file, or content approved without a signature.
   */
  signedBy: string | null;
  /**
   * The signature over `contentHash` now, in words and by state (null before
   * the first start of a package installed before pinning): `valid`,
   * `unsigned`, `unknown_key`, `revoked` or `expired` (a key withdrawn in
   * `plugins.trustedPublishers` / `plugins.revokedKeys`), `invalid`, or
   * `changed` (not the signature file approved with the content).
   */
  signature: PluginSignatureStatus | null;
  /** What it adds besides tools (docs/PLUGIN-PACKAGES.md#contributions). */
  contributions: PluginContributionsView;

  /**
   * The host API scopes an admin approved (docs/PLUGIN-PACKAGES.md#host-api);
   * null before any approval. A scope the manifest declares and this list
   * lacks is not granted, and enabling asks for it again.
   */
  approvedHostScopes: PluginHostApproval[] | null;
  /**
   * The manifest's `model.trustedInput` and whether an admin approved it
   * (`model:cli-tools` in `approveHostScopes`); null when the manifest does
   * not declare it (see "Model calls on CLI lanes" below).
   */
  modelCliTools: PluginModelCliToolsView | null;
  installedBy: string | null;
  installedAt: string;
  updatedAt: string;
}

// ---------------------------------------------------------------------------
// Runtimes (docs/PLUGIN-PACKAGES.md#runtimes, docs/plans/plugins-everything.md
// phase 1): a package runs as a sandboxed MCP server (`package`, the default)
// or as a trusted extension loaded into the server process (`in-process`),
// or as a WebAssembly component (`wasm`, wasm32-wasip2) that only the Rust
// backend runs (docs/plans/rust-port-plan.md decision D6).
// The fields below merge into the interfaces above.
// ---------------------------------------------------------------------------

/** How a plugin runs. */
export const PLUGIN_RUNTIMES = ['package', 'in-process', 'wasm'] as const;
export type PluginRuntime = (typeof PLUGIN_RUNTIMES)[number];

export interface PluginManifest {
  /** How the plugin runs; `package` when absent. */
  runtime?: PluginRuntime;
  /**
   * For `in-process`: the module (`.ts`, `.js` or `.mjs`, relative to the
   * package root) whose default export is the extension factory
   * (`(octi) => void | Promise<void>`, docs/PLUGINS.md#from-an-extension-octihook-trusted-extensions-only).
   * For `wasm`: the `.wasm` component, the package's only code file.
   */
  entry?: string;
}

/**
 * The extra approval an `in-process` plugin needs before it may be enabled:
 * running in the server process, recorded with the content hash it covers.
 * Approving other content (an upgrade, a content approval of new bytes)
 * clears it.
 */
export interface PluginInProcessStatus {
  /** Whether the approval covers the approved content now (`approvedHash === contentHash`). */
  approved: boolean;
  /** The content hash approved to run in the server process, or null. */
  approvedHash: string | null;
  approvedBy: string | null;
  approvedAt: string | null;
  /** Whether its module is loaded in this server process now. */
  loaded: boolean;
}

export interface PluginPackageView {
  /** `manifest.runtime`, defaulted. */
  runtime: PluginRuntime;
  /** For an `in-process` plugin, its in-process approval and whether it is loaded; null for `package`. */
  inProcess: PluginInProcessStatus | null;
}

/** The runtime a manifest declares, defaulted. */
export function pluginRuntime(m: { runtime?: PluginRuntime }): PluginRuntime {
  return m.runtime ?? 'package';
}
// --- end runtimes ----------------------------------------------------------

// ── Contributions: commands, schedules, events, prompt, context ─────────────
// (docs/PLUGIN-PACKAGES.md#contributions; checked in
// src/plugins/packages/manifest-contributions.ts, bound in
// src/plugins/packages/contributions/). Each one names one of the package's
// own declared tools and runs through the same authorization as an agent call.

/**
 * The gateway events a package may subscribe to (`events[].on`). Each reaches
 * the tool as ids only (never message text, file contents or secrets):
 *
 * - `chat.response` — a root turn answered: `{ type, at, userId, sessionId }`;
 * - `document.completed` — an uploaded document was processed: `{ type, at, userId, documentId }`;
 * - `document.failed` — processing an uploaded document failed: `{ type, at, userId, documentId }`.
 */
export const PLUGIN_EVENT_TYPES = ['chat.response', 'document.completed', 'document.failed'] as const;
export type PluginEventType = (typeof PLUGIN_EVENT_TYPES)[number];

/** `/name args` calls `tool` as the user who typed it, without a model turn. */
export interface PluginCommandDecl {
  /** The command without the slash; also reachable as `/<package>:<name>`. */
  name: string;
  tool: string;
  description: string;
  /**
   * The tool's arguments. A string value `"$args"` is replaced by the text
   * after the command. Default `{ "text": "$args" }`.
   */
  input?: Record<string, unknown>;
}

/** The cron runner calls `tool` with `input` (UTC, five fields). */
export interface PluginScheduleDecl {
  id: string;
  cron: string;
  tool: string;
  input?: Record<string, unknown>;
}

export interface PluginEventDecl {
  on: PluginEventType;
  tool: string;
}

/** Static markdown from the package, added to the system prompt of `roles` (all when omitted). */
export interface PluginPromptDecl {
  /** A `.md` file in the package, relative to its root. */
  file: string;
  roles?: string[];
}

/** A `read` tool called at the start of every turn of `roles` (all when omitted); its text rides the turn. */
export interface PluginContextDecl {
  tool: string;
  roles?: string[];
}

/**
 * An agent role the package adds (docs/PLUGIN-PACKAGES.md#roles), registered
 * in the role registry while the package is enabled and its contributions
 * approved. Declarative only: an id, a prompt file, tools the host already
 * gives some built-in role, a text lane and optional spawn rules and limits.
 * Needs apiVersion 1.3.0.
 */
export interface PluginRoleDecl {
  /** The role id agents name in `spawn_child`: a fresh id, not a built-in or reserved one. */
  id: string;
  displayName: string;
  /** The one line the delegating model reads when choosing a role. */
  description: string;
  /** A `.md` file in the package with the role's instructions. */
  prompt: string;
  /** Host tool ids (as `GET /api/tools` lists them); `mcp` reaches MCP tools, the package's own included. */
  tools: string[];
  /** The subset of `tools` advertised with full schemas (lazy discovery). */
  coreTools?: string[];
  /** The model lane, a text lane such as `everyday` or `coding`. */
  lane: string;
  /** The roles an agent of this role may spawn; omitted: any, `[]`: none. */
  spawns?: string[];
  /** The roles that may spawn this one; omitted: any. */
  spawnedBy?: string[];
  criticalRules?: string[];
  readOnly?: boolean;
  limits?: { maxTokens?: number; maxWallClockMs?: number };
}

/** A declared role as the admin reviews it: every field of the declaration, its prompt text and whether it is registered. */
export interface PluginRoleView {
  id: string;
  displayName: string;
  description: string;
  lane: string;
  tools: string[];
  coreTools: string[] | null;
  spawns: string[] | null;
  spawnedBy: string[] | null;
  criticalRules: string[];
  readOnly: boolean;
  limits: { maxTokens?: number; maxWallClockMs?: number } | null;
  prompt: string;
  text: string | null;
  bound: boolean;
}

/** A role's terms in one line (lane, tools, spawn rules, limits), for the admin page and the CLI. */
export function pluginRoleTerms(r: Pick<PluginRoleView, 'lane' | 'tools' | 'coreTools' | 'spawns' | 'spawnedBy' | 'readOnly' | 'limits'>): string {
  const parts = [`lane ${r.lane}`, `tools ${r.tools.join(', ')}`];
  if (r.coreTools?.length) parts.push(`core tools ${r.coreTools.join(', ')}`);
  parts.push(r.spawns === null ? 'may spawn any role that accepts it' : r.spawns.length ? `may spawn ${r.spawns.join(', ')}` : 'may spawn no agents');
  parts.push(r.spawnedBy === null ? 'spawned by any role' : `spawned only by ${r.spawnedBy.join(', ')}`);
  if (r.readOnly) parts.push('read-only');
  if (r.limits?.maxTokens) parts.push(`at most ${r.limits.maxTokens} tokens`);
  if (r.limits?.maxWallClockMs) parts.push(`at most ${Math.round(r.limits.maxWallClockMs / 1000)} s`);
  return parts.join('; ');
}

export interface PluginManifestContributions {
  commands?: PluginCommandDecl[];
  schedules?: PluginScheduleDecl[];
  events?: PluginEventDecl[];
  prompt?: PluginPromptDecl;
  context?: PluginContextDecl;
  roles?: PluginRoleDecl[];
}

/** The last run of a schedule, event or context contribution (on the plugin's row). */
export interface PluginContributionRun {
  at: string;
  ok: boolean;
  /** Why it failed, or what was skipped (rate limit). */
  error: string | null;
}

/**
 * What an installed package adds to the host, and whether each part is bound
 * now. Nothing binds until an admin approves `hash` (`approveContributions`).
 */
export interface PluginContributionsView {
  /** The contributions hash now (`sha256:<hex>`): what `approveContributions` takes. Null when it adds nothing (or cannot be read). */
  hash: string | null;
  /** The hash an admin approved, or null. */
  approvedHash: string | null;
  /** Whether `approvedHash` is `hash`: only then is anything bound. */
  approved: boolean;
  commands: Array<{ name: string; tool: string; effect: PluginToolEffect | null; description: string; bound: boolean }>;
  schedules: Array<{ id: string; cron: string; tool: string; effect: PluginToolEffect | null; bound: boolean; lastRun: PluginContributionRun | null }>;
  events: Array<{ on: PluginEventType; tool: string; effect: PluginToolEffect | null; bound: boolean; lastRun: PluginContributionRun | null }>;
  /** `text`: the whole prompt file, for review (null when it cannot be read). */
  prompt: { file: string; roles: string[] | null; text: string | null; bound: boolean; chars: number | null } | null;
  context: { tool: string; effect: PluginToolEffect | null; roles: string[] | null; bound: boolean; lastRun: PluginContributionRun | null } | null;
  /** Its agent roles, every declared field; `text` is the whole prompt file, for review (null when it cannot be read). */
  roles: PluginRoleView[];
  /** Why a declared contribution is not bound right now (not approved, a name taken since install, content not approved). */
  problems: string[];
}
// ── end contributions ───────────────────────────────────────────────────────

// ── Pages and host API (docs/PLUGIN-PACKAGES.md#pages, #host-api) ─────────

/**
 * What a package may do through the host API, as the user who triggered the
 * call. A small explicit set: each scope maps to one narrow endpoint group of
 * `/api/plugin-host/*`. Write scopes (`PLUGIN_HOST_WRITE_SCOPES`) are handed
 * only to calls of a tool whose declared effect is `write` or `external`: a
 * `read` tool reads.
 *
 * `web:read` has the host fetch one public web page (through its SSRF guard)
 * and hand back its readable text; `model:complete` runs one text completion
 * on the calling user's `everyday` model. Neither changes data, so a `read`
 * tool gets them; `web:read` lets a package name any URL, so it counts as
 * network for the package's default `maxProtection` (docs/PLUGIN-PACKAGES.md#host-api).
 *
 * `agent:run` starts a background agent run of the host's (as the user, with
 * a prompt and a role) and reads its status and result by its id: the run
 * outlives the call's token, the package only ever holds the run id. A `read`
 * tool gets it to read a run; starting one needs a `write` or `external` tool
 * (`PLUGIN_HOST_START_SCOPES`). Its agent can search and fetch the web with the
 * user's tools, so it counts as network too.
 *
 * Mail and calendar (docs/PLUGIN-PACKAGES.md#mail-and-calendar): `mail:read`
 * lists and reads the user's mail (the Mail module's mailboxes, and the
 * connected Gmail or Microsoft 365 inbox); `mail:draft` saves drafts, never
 * sending; `mail:send` sends, and only an `external` tool gets it
 * (`PLUGIN_HOST_EXTERNAL_SCOPES`). Sending carries data out of the house, so
 * it counts as network. `calendar:read` lists the connected calendars' events
 * in a window; `calendar:write` creates events and changes the ones the
 * package created.
 *
 * `repos:collect` has the host gather read-only evidence in the background
 * from Git repositories of the caller's execution environment (fixed Git read
 * operations, fetches into an audit-only ref namespace through an approved
 * connection) and paginated GETs of approved connections, inside folders and
 * connections an admin approved for the package; the package holds only the
 * run id (src/plugins/packages/host-collector.ts). Starting needs a `write`
 * or `external` tool (`PLUGIN_HOST_START_SCOPES`).
 */
export const PLUGIN_HOST_SCOPES = [
  'notes:read', 'notes:write', 'tasks:read', 'tasks:write', 'documents:read', 'documents:write', 'notify', 'web:read', 'model:complete',
  'agent:run', 'store:read', 'store:write', 'mail:read', 'mail:draft', 'mail:send', 'calendar:read', 'calendar:write',
  'connections:read', 'repos:collect',
] as const;
export type PluginHostScope = (typeof PLUGIN_HOST_SCOPES)[number];

/** The scopes that change data or reach the user: only for `write`/`external` tools. */
export const PLUGIN_HOST_WRITE_SCOPES: readonly PluginHostScope[] = [
  'notes:write', 'tasks:write', 'documents:write', 'notify', 'store:write', 'mail:draft', 'mail:send', 'calendar:write',
];

/** The scopes that act outside Octipus: only for `external` tools, whose every call is asked about. */
export const PLUGIN_HOST_EXTERNAL_SCOPES: readonly PluginHostScope[] = ['mail:send'];

/**
 * Scopes a `read` tool holds to read with, whose starting endpoint still needs
 * a `write` or `external` tool: `agent:run` (a read tool polls a run, a write
 * tool starts one).
 */
export const PLUGIN_HOST_START_SCOPES: readonly PluginHostScope[] = ['agent:run', 'repos:collect'];

/** One page a package adds to the web app. */
export interface PluginUiPage {
  /** The page's path under `/plugins/<name>/`, e.g. `dashboard` (lower-case, `a-z0-9-`, `/`-separated). */
  path: string;
  /** Sidebar label and page title. */
  title: string;
  /** A lucide icon name (e.g. `chart-bar`); a default icon when missing or unknown. */
  icon?: string;
  /** The static HTML file, relative to `ui.dir`. */
  entry: string;
}

export interface PluginUiDecl {
  /** The directory (relative to the package root) whose files are served; default `ui`. */
  dir?: string;
  pages: PluginUiPage[];
}

/** A page of an enabled package, as the sidebar lists it (`GET /api/plugin-ui`). */
export interface PluginPageLink {
  /** Native host renderer, with no plugin JavaScript. */
  protected?: boolean;
  plugin: string;
  /** The package's title. */
  pluginTitle: string;
  path: string;
  title: string;
  icon: string | null;
  /** The entry file's URL, served by `/api/plugin-ui/<name>/…`. */
  src: string;
}

/** What `_meta["octipus/host"]` of a `tools/call` carries to a package that declares `host`. */
export interface PluginHostCallMeta {
  /** Where the host API is reached, through the package's egress proxy: `http://octipus-host.internal`. */
  url: string;
  /** The bearer token for this one call. */
  token: string;
  /** ISO time the token expires (the call's timeout). */
  expiresAt: string;
  /** What the token may do: the declared, approved scopes the user holds, for this tool's effect. */
  scopes: PluginHostScope[];
}

/** The `_meta` key a tool call carries the host API token under. */
export const PLUGIN_HOST_META_KEY = 'octipus/host';

/** The name a package reaches the host API by, through its egress proxy only (never resolved by DNS). */
export const PLUGIN_HOST_ALIAS = 'octipus-host.internal';

// ── end pages and host API ─────────────────────────────────────────────

// ── The store (docs/PLUGIN-PACKAGES.md#store) ───────────────────────────────
// Small JSON values the host keeps for a package, per key, separately for
// each user: a call's token names its user, and the store answers for that
// user only. There is no store shared across users, and no way to name
// another user. `store:read` reads, `store:write` writes (a write or
// external tool only); a page reaches its own user's entries through the bridge.

/** The store scopes; a package that declares either must declare `store`. */
export const PLUGIN_STORE_SCOPES: readonly PluginHostScope[] = ['store:read', 'store:write'];
/** The quota per user when `store.quotaBytes` is left out: 5 MB. */
export const PLUGIN_STORE_DEFAULT_QUOTA_BYTES = 5 * 1024 * 1024;
/** The largest quota per user a package may declare: 20 MB. */
export const PLUGIN_STORE_MAX_QUOTA_BYTES = 20 * 1024 * 1024;
/** The smallest quota per user a package may declare: 1 KB. */
export const PLUGIN_STORE_MIN_QUOTA_BYTES = 1024;
/** The largest value, as JSON (UTF-8 bytes): 64 KB. */
export const PLUGIN_STORE_MAX_VALUE_BYTES = 64 * 1024;
/** At most 128 nested object/array containers, independent of the JS engine's stack. */
export const PLUGIN_STORE_MAX_VALUE_DEPTH = 128;
/** A key: letters, digits and `._:/-`, 1 to 200 characters. */
export const PLUGIN_STORE_KEY_RE = /^[A-Za-z0-9._:/-]{1,200}$/;
/** The most keys one list answers. */
export const PLUGIN_STORE_MAX_LIST = 1000;
/** What every entry counts against the quota on top of its key and value: 128 bytes. */
export const PLUGIN_STORE_ENTRY_OVERHEAD_BYTES = 128;
/** The most entries a user keeps in one package's store (every workspace): 10,000. */
export const PLUGIN_STORE_MAX_ENTRIES = 10_000;

/** What `store` in the manifest declares. */
export interface PluginStoreDecl {
  /** The most bytes (keys and JSON values) kept per user; default 5 MB, at most 20 MB. */
  quotaBytes?: number;
}

/** The per-user quota a manifest declares (defaulted), or null when it declares no store. */
export function pluginStoreQuota(m: Pick<PluginManifest, 'store'>): number | null {
  if (!m.store) return null;
  return m.store.quotaBytes ?? PLUGIN_STORE_DEFAULT_QUOTA_BYTES;
}

/** A size in words: `5 MB`, `2.5 MB`, `512 KB`, `100 bytes`. */
export function formatStoreBytes(bytes: number): string {
  const mb = 1024 * 1024;
  if (bytes >= mb) return `${Number((bytes / mb).toFixed(2))} MB`;
  if (bytes >= 1024) return `${Number((bytes / 1024).toFixed(1))} KB`;
  return `${bytes} ${bytes === 1 ? 'byte' : 'bytes'}`;
}

/** One entry of a list (`GET /api/plugin-host/store`, the page bridge's `store.list`). */
export interface PluginStoreKeyView {
  key: string;
  /** Its size as counted against the quota (128 bytes of overhead, the key, and the value as the database keeps it). */
  size: number;
  version: number;
  updatedAt: string;
}

/** What a package keeps in the store (`PluginUsageView.store`, `GET /api/plugin-packages/my-usage`). */
export interface PluginStoreUsage {
  /** Bytes counted against the quota, entries; of every user (admin view) or the caller's own. */
  bytes: number;
  entries: number;
  /** The per-user quota the installed manifest declares, or null when it declares no store. */
  quotaBytes: number | null;
  /** Per user (admin view only; ids and sizes, no content). */
  byUser?: Array<{ userId: string; bytes: number; entries: number }>;
}
// ── end the store ───────────────────────────────────────────────────────────

// ── Model calls on CLI lanes (docs/PLUGIN-PACKAGES.md#model-calls-on-cli-lanes) ──
// A plugin's `model:complete` call is refused (409 cli_model) when the user's
// `everyday` lane is bound to a CLI model: a vendor CLI is an agent harness
// with its own tools (shell, files), run as the Octipus server user, and a
// plugin's prompt may carry outside data written to steer it. A package whose
// prompts carry none can say so (`model.trustedInput`, with a reason), and
// only an admin's explicit approval of `model:cli-tools` lets its calls run
// on such a lane. An upgrade clears the approval, like every host scope.

/** The most characters `model.reason` may have. */
export const MAX_MODEL_TRUST_REASON_CHARS = 300;

/** What `model` in the manifest declares. */
export interface PluginModelDecl {
  /**
   * The package's prompts to `model:complete` are built only from its own
   * constants or from sources the admin trusts, never from outside data
   * (web pages, mail, user files, other people's words). Default false.
   * Needs `model:complete`, refuses `web:read` and runtime `in-process`.
   */
  trustedInput?: boolean;
  /** Why the prompts carry no outside data; required with `trustedInput`, shown to the admin. */
  reason?: string;
}

/**
 * The approval item of `model.trustedInput`, sent in `approveHostScopes`
 * next to the host scopes. Not a scope a manifest declares in `host`, and
 * never handed to a package's token.
 */
export const PLUGIN_MODEL_CLI_TOOLS_APPROVAL = 'model:cli-tools';
export type PluginHostApproval = PluginHostScope | typeof PLUGIN_MODEL_CLI_TOOLS_APPROVAL;

/** The warning the admin approves `model:cli-tools` under. */
export const MODEL_CLI_TOOLS_WARNING = 'Its model calls may run on CLI agents with their own tools (shell, files) as the Octipus server user; '
  + 'only approve if its prompts never carry outside data.';

export interface PluginModelCliToolsView {
  /** The manifest's `model.reason`. */
  reason: string;
  /** Whether an admin approved `model:cli-tools` for this version. */
  approved: boolean;
  /** Approved, and `model:complete` is approved too: its calls may run on a CLI lane. */
  active: boolean;
  /** The package's other sources of data the admin must trust: `network` hosts and `*:read` host scopes; null when none. */
  sourcesWarning: string | null;
}

/** Whether a manifest declares `model.trustedInput`. */
export function declaresTrustedModelInput(m: Pick<PluginManifest, 'model'>): boolean {
  return m.model?.trustedInput === true;
}

/**
 * The sources a package with `model.trustedInput` can still build prompts
 * from, which only the admin can judge: its `network` hosts and its `*:read`
 * host scopes (`web:read` is refused outright). Null when it has none.
 */
export function modelCliToolsSourcesWarning(m: Pick<PluginManifest, 'network' | 'host'>): string | null {
  const hosts = m.network ?? [];
  // store:read reads back what the package itself stored: no new source.
  const reads = (m.host ?? []).filter((s) => s.endsWith(':read') && s !== 'store:read');
  if (hosts.length === 0 && reads.length === 0) return null;
  const parts = [
    ...(hosts.length > 0 ? [`the network hosts ${hosts.join(', ')}`] : []),
    ...(reads.length > 0 ? [`the host scopes ${reads.join(', ')}`] : []),
  ];
  return `It also reads from ${parts.join(' and ')}: approve only if you trust what they return, since it can reach its prompts.`;
}
// ── end model calls on CLI lanes ────────────────────────────────────────────

/**
 * A first-party plugin shipped with Octipus (`plugins/<name>` in the install),
 * as `GET /api/plugin-packages/bundled` lists it (docs/PLUGIN-PACKAGES.md#bundled-plugins).
 */
export interface BundledPluginView {
  name: string;
  version: string;
  title: string;
  description: string;
  /** Host API scopes it asks for (approved when enabling). */
  host: PluginHostScope[];
  /** Hosts it reaches itself. */
  network: string[];
  /** The installed version of this bundle, or null. */
  installed: string | null;
  /** Another package (not this bundle) holds the name: it cannot be installed until that one is removed. */
  taken?: boolean;
  /** Its manifest does not parse: why (it cannot be installed). */
  problem?: string;
}


// ── Creator mode (docs/PLUGIN-PACKAGES.md#writing-a-plugin-with-an-agent) ───
// An agent may write a `package` plugin in its workspace and install it with
// `plugin_dev__plugin_install` (src/tools/plugin-dev): always disabled, for an
// admin to review and enable. The install's audit row records who asked.

/** The agent that wrote and installed a package's current version. */
export interface PluginAgentAuthorship {
  /** The user whose agent installed it (an admin, who approved the call). */
  userId: string;
  /** The chat session the agent ran in, when it ran in one. */
  sessionId: string | null;
  agentId: string | null;
  /** When it was installed. */
  at: string;
}

export interface PluginPackageView {
  /**
   * Set when the current version was installed by an agent (creator mode),
   * read from its `installed`/`upgraded` audit row; null when a person
   * installed it.
   */
  authoredBy: PluginAgentAuthorship | null;
}
// ── end creator mode ────────────────────────────────────────────────────────

// ── Marketplace, provenance, revocation, updates and usage ──────────────────
// (docs/PLUGIN-PACKAGES.md#marketplace). The fields below merge into the
// interfaces above.

/**
 * Where an installed version came from (`plugin_packages.origin`):
 * - `marketplace`: the built-in Octipus marketplace;
 * - `registry:<name>`: a registry of `plugins.registries`;
 * - `url`, `directory`, `bundled`, `agent`: a direct install by an admin, a
 *   plugin shipped with Octipus, or creator mode.
 */
export interface PluginOrigin {
  source: 'marketplace' | `registry:${string}` | 'url' | 'directory' | 'bundled' | 'agent';
  /** The registry's name (the marketplace's is "Octipus"), for a registry install. */
  registry?: string;
  /** The tarball URL, for a URL or registry install. */
  url?: string;
  /** The version the listing offered (equal to the installed version). */
  listingVersion?: string;
  /** The `generatedAt` of the signed index it was installed from. */
  indexGeneratedAt?: string | null;
}

/** Why an installed package (or its signing key) is revoked, as the package view shows it. */
export interface PluginRevocationView {
  kind: 'package' | 'key';
  /** The revoked key id, for a key revocation. */
  keyId: string | null;
  reason: string;
  /** Where the revocation came from: `marketplace` (its signed index) or `config` (plugins.revokedKeys / a revoked trusted publisher). */
  source: 'marketplace' | 'config';
  /** When this host first saw it (marketplace revocations only). */
  since: string | null;
}

export interface PluginPackageView {
  /** Where the installed version came from; null when installed before provenance was recorded. */
  origin: PluginOrigin | null;
  /** Set when this version, or the key that signed it, is revoked: it does not start, and enabling is refused. */
  revocation: PluginRevocationView | null;
  /** What it declares it will do, item by item (`declarationItems`), for the admin to read and agree to. */
  declarations: PluginDeclarationItem[];
}

/**
 * What a package asks for, computed from its manifest alone
 * (`computePermissions`, `octi plugin permissions --json`); an index v2 entry
 * carries it, and the host recomputes it at install.
 */
export interface PluginPermissionsSummary {
  name: string;
  version: string;
  apiVersion: string;
  runtime: PluginRuntime;
  host: string[];
  network: string[];
  /** The names (keys) of the secrets it asks for, sorted; never their labels or values. */
  secrets: string[];
  /** The names (keys) of its settings, sorted. */
  settings: string[];
  /** Its per-user store and the quota it declares (defaulted), or null when it keeps none. */
  store: { quotaBytes: number } | null;
  tools: Array<{ name: string; effect: PluginToolEffect }>;
  effects: Record<PluginToolEffect, number>;
  /**
   * What it adds besides tools, with what each part is bound to, so a schedule
   * switched to another tool, a new cron, new prompt text or another context
   * tool is a change of its own (docs/PLUGIN-PACKAGES.md#packing-and-publishing).
   */
  contributions: PluginPermissionsContributions;
  /** Its pages, sorted by path. */
  pages: Array<{ path: string; title: string; entry: string }>;
  /** The directory its pages are served from and the hash of that tree (`uiTreeHash`); null without pages. */
  ui: { dir: string; sha256: string | null } | null;
  /**
   * Its dashboards, sorted by id; each widget (in its declared order) with the
   * tool and input its data comes from (`input` only when the manifest gives one).
   */
  dashboards: PluginPermissionsDashboard[];
  trustedInput: boolean;
  maxProtection: 1 | 2 | 3 | 4;
  /** Omitted for older packages; declarations, not lifecycle permissions. */
  companions?: PluginCompanionDecl[];
}

/** A dashboard in a permissions summary. */
export interface PluginPermissionsDashboard {
  id: string;
  title: string;
  widgets: Array<{ id: string; type: PluginWidgetType; title: string; tool: string; input?: Record<string, unknown> }>;
}

/**
 * `PluginPermissionsSummary.contributions`. Lists are sorted (commands by
 * name, schedules by id, events by `on` then tool); `roles` is sorted and
 * left out when the manifest names none (every role). `prompt.sha256` is the
 * hex sha256 of the prompt file's bytes, null only where no package directory
 * was at hand (a manifest alone).
 */
export interface PluginPermissionsContributions {
  /** `input` only when the manifest gives the command one. */
  commands: Array<{ name: string; tool: string; input?: Record<string, unknown> }>;
  schedules: Array<{ id: string; cron: string; tool: string; input?: Record<string, unknown> }>;
  events: Array<{ on: string; tool: string }>;
  prompt: { file: string; sha256: string | null; roles?: string[] } | null;
  context: { tool: string; roles?: string[] } | null;
  /**
   * Its agent roles, sorted by id, each with its tools sorted and the hex
   * sha256 of its prompt file. Left out when it adds none, so a summary from
   * before roles reads the same.
   */
  roles?: PluginPermissionsRole[];
}

/** A role in a permissions summary: every field of the declaration, the prompt by its hash. */
export interface PluginPermissionsRole {
  id: string;
  displayName: string;
  description: string;
  lane: string;
  tools: string[];
  coreTools?: string[];
  promptSha256: string | null;
  spawns?: string[];
  spawnedBy?: string[];
  criticalRules?: string[];
  readOnly?: boolean;
  limits?: { maxTokens?: number; maxWallClockMs?: number };
}

/** One change between two permission summaries (`PluginUpdateView.diff`). */
export interface PluginPermissionChange {
  kind: 'runtime' | 'apiVersion' | 'host' | 'network' | 'secrets' | 'settings' | 'store' | 'tool' | 'contribution' | 'pages' | 'dashboards' | 'companions' | 'trustedInput' | 'maxProtection';
  change: 'added' | 'removed' | 'wider' | 'narrower' | 'changed';
  /** In words, e.g. "host API scope notes:write". */
  text: string;
  /** Whether it asks for more than before. */
  widens: boolean;
}

export interface PluginPermissionDiff {
  /** Whether anything asks for more than before. */
  widened: boolean;
  changes: PluginPermissionChange[];
}

/** Whether a listed version can run here. */
export interface PluginCompatibility {
  ok: boolean;
  /** Why not, in words; null when it can. */
  reason: string | null;
}

/** One version of a plugin in the marketplace (or a registry). */
export interface MarketplaceVersionView {
  version: string;
  publishedAt: string | null;
  /** The tarball's sha256 (`sha256:<hex>`). */
  sha256: string;
  contentHash: string | null;
  apiVersion: string | null;
  minOctipus: string | null;
  compatibility: PluginCompatibility;
  /** The reason, when this version is revoked. */
  revoked: string | null;
}

/** One plugin as the in-app Marketplace page shows it (`GET /api/plugin-packages/marketplace`). */
export interface MarketplacePluginView {
  /** `marketplace`, or a registry's name. */
  registry: string;
  name: string;
  title: string;
  /** The listing's one-line summary (may be empty). */
  summary: string;
  description: string;
  category: string | null;
  tags: string[];
  author: { name: string; url: string | null } | null;
  homepage: string | null;
  license: string | null;
  publisher: string | null;
  /** The icon through the host's asset proxy (`/api/plugin-packages/marketplace/asset?…`), or null. */
  icon: string | null;
  /** Screenshots through the host's asset proxy. */
  screenshots: string[];
  /** README.md as raw Markdown text (render sanitized, without raw HTML or remote images), or null. */
  readme: string | null;
  /** CHANGELOG.md as raw Markdown text, or null. */
  changelog: string | null;
  /** The newest version that can be installed here (compatible, not revoked), or null. */
  latest: string | null;
  /** Every listed version, newest first. */
  versions: MarketplaceVersionView[];
  /** The permissions of `latest` (else of the newest version), as the index lists them; checked again at install. */
  permissions: PluginPermissionsSummary | null;
  /** `permissions` in words, e.g. "Reads your tasks", "No network access". */
  askSummary: string[];
  /** `permissions` item by item (`declarationItems`; no secrets or page titles: the listing does not carry the manifest). */
  declarations: PluginDeclarationItem[];
  /** Guidance for the admin (an egress scope beside a read scope, deprecation, a source change); never a refusal. */
  warnings: PluginGuidanceWarning[];
  /** Whether `latest` can be installed here. */
  compatibility: PluginCompatibility;
  installedVersion: string | null;
  /** Where the installed version came from, when installed. */
  installedOrigin: PluginOrigin | null;
  /** A newer installable version than the installed one, from the same source. */
  updateAvailable: string | null;
  /** Set when the installed version is revoked (or every listed version is). */
  revoked: string | null;
  deprecated: string | null;
  /** Downloads as the marketplace's unsigned stats.json reports them; display only, never part of trust. Null when unknown. */
  downloads: number | null;
}

export interface MarketplaceListing {
  /**
   * `ready`: listed; `off`: plugins.marketplace is false; `unconfigured`: this
   * build has no marketplace keys yet (`message` says so); `error`: the index
   * could not be read or verified (`message` says why).
   */
  state: 'ready' | 'off' | 'unconfigured' | 'error';
  message: string | null;
  /** The index's `generatedAt`, when listed. */
  generatedAt: string | null;
  plugins: MarketplacePluginView[];
  /** Categories present in `plugins`, sorted. */
  categories: string[];
  /**
   * Registries (from plugins.registries, or the marketplace) that could not be
   * read, and why; and listed versions refused because they replace a
   * published version ("replaced: refused"), the rest of that index kept.
   */
  errors: Array<{ registry: string; error: string }>;
  /** The marketplace's index or keys.json last accepted more than 7 days ago (a banner; the admins are notified once). */
  stale: MarketplaceStaleFile[];
}

/** A marketplace file whose last accepted version is old: revocations published since may not have reached this host. */
export interface MarketplaceStaleFile {
  file: 'index' | 'keys.json';
  generatedAt: string;
  message: string;
}

/** A newer version of an installed package from the same source (`GET /api/plugin-packages/updates`). */
export interface PluginUpdateView {
  name: string;
  installed: string;
  latest: string;
  /** `marketplace` or the registry's name. */
  registry: string;
  /** Installed permissions (recomputed from the installed manifest) → the new entry's; null when the listing states none (an index v1 registry). */
  diff: PluginPermissionDiff | null;
  /** Guidance: what widens, what the new version adds that needs saying. */
  warnings: PluginGuidanceWarning[];
}

/** Tokens, spend and calls of one plugin package (`GET /api/plugin-packages/:name/usage`). */
export interface PluginUsageView {
  name: string;
  days: number;
  since: string;
  /** `all` for the admin view (every user), `me` for the caller's own. */
  scope: 'all' | 'me';
  /** `model:complete` calls: cost rows tagged `plugin:<name>`. */
  modelCalls: number;
  /** Background runs (`agent:run`) started. */
  runs: number;
  inputTokens: number;
  outputTokens: number;
  /** Spend in the cost log's currency (USD), model calls and runs together. */
  cost: number;
  /** Per user (admin view only; ids, no content). */
  byUser?: Array<{ userId: string; modelCalls: number; runs: number; tokens: number; cost: number }>;
  /** What it keeps in the store now (not limited to `days`): every user's (admin view, with `byUser`) or the caller's own. */
  store: PluginStoreUsage;
}

/** `GET /api/plugin-packages/sandbox`: the sandbox plugin package servers get on this host (src/plugins/packages/sandbox-policy.ts). */
export interface PluginSandboxStatus {
  /** `plugins.sandbox`. */
  setting: 'required' | 'off';
  /** The working runner, or null. */
  runner: 'bwrap' | 'firejail' | 'sandbox-exec' | 'appcontainer' | null;
  /** Why no runner works here, with how to get one; null when one does. */
  unavailable: string | null;
  platform: string;
  /** One line: "active runner bwrap" or "unavailable: …". */
  summary: string;
}
