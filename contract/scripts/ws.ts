/**
 * contract/ws-messages.schema.json — the WebSocket message contract.
 *
 * - Client → gateway (`/gateway`): `ClientMessageSchema` (Zod) through Zod's
 *   own `z.toJSONSchema`, input side (what a client may send).
 * - Gateway → client: `GatewayMessage` and `GatewayEvent` are TypeScript
 *   interfaces only, so they are converted with the TypeScript checker
 *   (src/core/gateway/protocol.ts). JSDoc comments become `description`.
 * - Federation link (`/federation`): every exported Zod schema of
 *   src/core/federation/protocol.ts and host-answers.ts.
 *
 * The other sockets (`/voice`, `/voice/media/:provider`, `/ws/browser-bridge`)
 * have no typed message definitions; README lists them as not captured.
 */
import { join } from 'node:path';
import { API, ObjectFlags, SignatureKind, SymbolFlags, TypeFlags, type ObjectType, type Symbol as TsSymbol, type Type, type TypeReference, type UnionType } from 'typescript/unstable/sync';
import { z } from 'zod';
import { applyContractEnv, REPO_ROOT, report, writeStable } from './lib';

applyContractEnv();

const protocol = await import('@/core/gateway/protocol');
const federation = await import('@/core/federation/protocol');
const hostAnswers = await import('@/core/federation/host-answers');

type Json = Record<string, unknown>;

// ── Zod side ────────────────────────────────────────────────────────────────

function zodSchema(schema: z.ZodType): Json {
  const out = z.toJSONSchema(schema, { io: 'input', unrepresentable: 'any', target: 'draft-2020-12' }) as Json;
  delete out.$schema;
  return out;
}

const clientMessages: Record<string, Json> = {};
for (const option of protocol.ClientMessageSchema.options) {
  const type = (option.shape.type as z.ZodLiteral<string>).value;
  clientMessages[type] = zodSchema(option);
}

function zodExports(mod: Record<string, unknown>): Record<string, Json> {
  const out: Record<string, Json> = {};
  for (const [name, value] of Object.entries(mod)) {
    if (value instanceof z.ZodType) out[name] = zodSchema(value);
    else if (value && typeof value === 'object' && Object.values(value).length > 0 && Object.values(value).every((v) => v instanceof z.ZodType)) {
      out[name] = Object.fromEntries(Object.entries(value as Record<string, z.ZodType>).map(([k, v]) => [k, zodSchema(v)]));
    }
  }
  return out;
}

// ── TypeScript side ─────────────────────────────────────────────────────────
// TypeScript 7 (the version this repository pins) has no in-process compiler
// API; its checker is reached through `typescript/unstable/sync`, which drives
// the same native binary `npm run typecheck` uses.

const PROTOCOL_FILE = join(REPO_ROOT, 'src/core/gateway/protocol.ts');
const tsApi = new API({ cwd: REPO_ROOT } as ConstructorParameters<typeof API>[0]);
const snapshot = tsApi.updateSnapshot({ openProjects: [join(REPO_ROOT, 'tsconfig.json')] } as Parameters<typeof tsApi.updateSnapshot>[0]);
const project = snapshot.getProjects()[0];
if (!project) throw new Error('TypeScript API opened no project for tsconfig.json');
const checker = project.checker;
const source = project.program.getSourceFile(PROTOCOL_FILE);
if (!source) throw new Error(`Cannot load ${PROTOCOL_FILE}`);
const moduleSymbol = checker.getSymbolAtLocation(source);
if (!moduleSymbol) throw new Error('protocol.ts has no module symbol');
const protocolExports = moduleSymbol.getExports() as ReadonlyMap<string, TsSymbol>;

const defs: Record<string, Json> = {};
let unrepresentable = 0;

function doc(symbol: TsSymbol): string | undefined {
  const text = checker.getDocumentationCommentOfSymbol(symbol).trim();
  return text || undefined;
}

type Lit = Type & { value: string | number };
function literalUnion(types: readonly Type[]): Json | null {
  if (types.every((t) => t.flags & TypeFlags.StringLiteral)) return { type: 'string', enum: types.map((t) => String((t as Lit).value)).sort() };
  if (types.every((t) => t.flags & TypeFlags.NumberLiteral)) return { type: 'number', enum: types.map((t) => Number((t as Lit).value)).sort((a, b) => a - b) };
  return null;
}

function toSchema(type: Type, depth = 0): Json {
  if (depth > 16) { unrepresentable++; return {}; }
  const f = type.flags;
  if (f & (TypeFlags.Any | TypeFlags.Unknown)) return {};
  if (f & TypeFlags.StringLiteral) return { const: String((type as Lit).value) };
  if (f & TypeFlags.NumberLiteral) return { const: Number((type as Lit).value) };
  if (f & TypeFlags.BooleanLiteral) return { const: (type as Type & { intrinsicName: string }).intrinsicName === 'true' };
  if (f & TypeFlags.String) return { type: 'string' };
  if (f & TypeFlags.Number) return { type: 'number' };
  if (f & TypeFlags.Boolean) return { type: 'boolean' };
  if (f & TypeFlags.Null) return { type: 'null' };
  if (f & TypeFlags.Union) {
    const members = (type as UnionType).getTypes().filter((t) => !(t.flags & (TypeFlags.Undefined | TypeFlags.Void)));
    // `boolean` is the union `true | false`.
    if (members.length === 2 && members.every((t) => t.flags & TypeFlags.BooleanLiteral)) return { type: 'boolean' };
    const literal = literalUnion(members);
    if (literal) return literal;
    if (members.length === 1) return toSchema(members[0], depth + 1);
    return { anyOf: members.map((t) => toSchema(t, depth + 1)) };
  }
  if (f & TypeFlags.Intersection) return { allOf: (type as UnionType).getTypes().map((t) => toSchema(t, depth + 1)) };
  if (checker.isArrayType(type)) {
    return { type: 'array', items: toSchema(checker.getTypeArguments(type as TypeReference)[0], depth + 1) };
  }
  if (checker.isTupleType(type)) {
    const items = checker.getTypeArguments(type as TypeReference).map((t) => toSchema(t, depth + 1));
    return { type: 'array', prefixItems: items, minItems: items.length, maxItems: items.length };
  }
  if (f & TypeFlags.Object) {
    const symbol = type.getSymbol();
    if (symbol?.name === 'Date') return { type: 'string', format: 'date-time' };
    if (checker.getSignaturesOfType(type, SignatureKind.Call).length > 0) { unrepresentable++; return {}; }
    const generic = (type as ObjectType).objectFlags & ObjectFlags.Reference && checker.getTypeArguments(type as TypeReference).length > 0;
    if (symbol && symbol.flags & SymbolFlags.Interface && !generic) {
      const name = symbol.name;
      if (!(name in defs)) {
        defs[name] = {}; // placeholder: breaks recursion
        defs[name] = objectSchema(type, depth, doc(symbol));
      }
      return { $ref: `#/$defs/${name}` };
    }
    return objectSchema(type, depth);
  }
  unrepresentable++;
  return {};
}

function objectSchema(type: Type, depth: number, description?: string): Json {
  const properties: Record<string, Json> = {};
  const required: string[] = [];
  for (const prop of checker.getPropertiesOfType(type)) {
    const propType = checker.getTypeOfSymbol(prop) as Type | undefined;
    if (!propType) { unrepresentable++; continue; }
    if (checker.getSignaturesOfType(propType, SignatureKind.Call).length > 0) continue;
    const schema = toSchema(propType, depth + 1);
    const d = doc(prop);
    properties[prop.name] = d ? { ...schema, description: d } : schema;
    if (!(prop.flags & SymbolFlags.Optional)) required.push(prop.name);
  }
  const out: Json = { type: 'object', properties };
  if (required.length) out.required = required.sort();
  const index = checker.getIndexInfosOfType(type)[0];
  if (index) out.additionalProperties = toSchema(index.valueType, depth + 1);
  if (description) out.description = description;
  return out;
}

function exportedType(name: string): Type {
  const symbol = protocolExports.get(name);
  if (!symbol) throw new Error(`protocol.ts does not export ${name}`);
  return checker.getDeclaredTypeOfSymbol(symbol);
}

const gatewayMessage = exportedType('GatewayMessage');
if (!(gatewayMessage.flags & TypeFlags.Union)) throw new Error('GatewayMessage is no longer a union');
const serverMessages: Record<string, Json> = {};
for (const member of (gatewayMessage as UnionType).getTypes()) {
  const typeProp = checker.getPropertyOfType(member, 'type');
  const typeType = typeProp && (checker.getTypeOfSymbol(typeProp) as Type | undefined);
  const key = typeType && typeType.flags & TypeFlags.StringLiteral ? String((typeType as Lit).value) : member.getSymbol()?.name ?? 'unknown';
  if (key in serverMessages) throw new Error(`Two GatewayMessage members share type "${key}"`);
  serverMessages[key] = toSchema(member);
}
const gatewayEvent = toSchema(exportedType('GatewayEvent'));
const eventTypes = toSchema(exportedType('GatewayEventType'));
tsApi.close();

const federationSchemas = { ...zodExports(federation as Record<string, unknown>), ...zodExports(hostAnswers as Record<string, unknown>) };

const out = {
  $schema: 'https://json-schema.org/draft/2020-12/schema',
  $id: 'octipus/ws-messages.schema.json',
  title: 'Octipus WebSocket messages (captured from the Node/TS backend)',
  description: 'Generated by contract/scripts/ws.ts. Do not edit by hand. `/gateway` speaks clientToServer and serverToClient; `/federation` speaks the federation schemas.',
  'x-protocol-version': protocol.PROTOCOL_VERSION,
  'x-supported-versions': protocol.SUPPORTED_VERSIONS,
  'x-global-event-types': Object.keys(protocol.GLOBAL_EVENT_TYPES).sort(),
  'x-federation-protocol-version': federation.PROTOCOL_VERSION,
  'x-federation-close-codes': federation.CLOSE,
  $defs: defs,
  properties: {
    clientToServer: { oneOf: Object.keys(clientMessages).sort().map((k) => ({ $ref: `#/x-messages/clientToServer/${k}` })) },
    serverToClient: { oneOf: Object.keys(serverMessages).sort().map((k) => ({ $ref: `#/x-messages/serverToClient/${k}` })) },
  },
  'x-messages': {
    clientToServer: clientMessages,
    serverToClient: serverMessages,
    gatewayEvent,
    gatewayEventType: eventTypes,
    federation: federationSchemas,
  },
};
writeStable('ws-messages.schema.json', out);

report('ws', {
  clientToServer: Object.keys(clientMessages).length,
  serverToClient: Object.keys(serverMessages).length,
  gatewayEventTypes: ((eventTypes.enum as unknown[]) ?? []).length,
  federationSchemas: Object.keys(federationSchemas).length,
  defs: Object.keys(defs).length,
  unrepresentable,
});
process.exit(0);
