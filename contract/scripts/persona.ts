/**
 * contract/persona.json — what the native `persona` route group
 * (rust/crates/octipus-api/src/routes/persona.rs) needs from Node besides
 * the `profiles` rows, as data:
 *
 * - `presets`: the persona registry (src/core/personas/registry.ts) after
 *   `ensureLoaded`, in its list order (the order `loadAllPersonas` read
 *   `personas/*.yaml`), each preset as the Zod schema returns it (defaults
 *   applied, schema key order). Responses copy these objects verbatim.
 * - `builtinRoles`: the keys of `ROLE_CONFIGS` at load, before any runtime
 *   (operator or plugin) role registers. Built-ins are never unregistered,
 *   so Rust may answer `/persona arm <role>` for them; every other role name
 *   is Node's (its registry changes at runtime).
 * - `companion`: the appearance values `isCompanionAppearance` accepts and
 *   the default (src/shared/companion.ts).
 *
 * Key order is kept (not `writeStable`): it is the order of the JSON the
 * routes answer.
 */
import { applyContractEnv, report, writeText } from './lib';

applyContractEnv();

const { getPersonaRegistry } = await import('../../src/core/personas/registry');
const { ROLE_CONFIGS } = await import('../../src/core/agent/role-registry');
const { COMPANION_COLORS, COMPANION_FORMS, DEFAULT_COMPANION_APPEARANCE } = await import('../../src/shared/companion');

const registry = getPersonaRegistry();
await registry.ensureLoaded();
const presets = registry.list();
const builtinRoles = Object.keys(ROLE_CONFIGS);

writeText('persona.json', `${JSON.stringify({
  presets,
  builtinRoles,
  companion: { forms: COMPANION_FORMS, colors: Object.keys(COMPANION_COLORS), default: DEFAULT_COMPANION_APPEARANCE },
}, null, 2)}\n`);
report('persona', { presets: presets.length, builtinRoles: builtinRoles.length });
