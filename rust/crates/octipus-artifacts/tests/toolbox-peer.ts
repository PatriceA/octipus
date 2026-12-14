/**
 * Node side of tests/toolbox_parity.rs: runs src/core/artifacts' toolbox
 * (transforms, widgets, exporters, collector dispatch), the data bus, the
 * widget renderer and the embed/export bodies of artifact-pages.ts over the
 * seeded database and prints one JSON object `{ out: [...one per op] }`.
 *
 *   toolbox-peer.ts '<json ops>'
 *
 * Op `bundles` builds each source with esbuild (as bundler.ts does) and runs
 * that bundle and the Rust bundle handed in, each in a fresh `vm` context,
 * returning what each left behind: the bundler's bytes differ by decision
 * (item 5d1366fd), its behaviour must not.
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import vm from 'vm';
import { build } from 'esbuild';
import { closeDb, initializeDb } from '@/db/postgres';
import { artifactsRepository } from '@/db/repositories/artifacts-repository';
import { validateUserBundle } from '@/core/artifacts/bundler';
import { buildDataBus } from '@/core/artifacts/pipeline';
import { BUILTIN_TEMPLATES, renderTemplate } from '@/core/artifacts/render';
import { dispatchCollector, ensureToolboxLoaded, getToolboxRegistry, validatePipeline } from '@/core/artifacts/toolbox';
import {
  ARTIFACT_BASE_CSS,
  DEFAULT_LAYOUT_CSS,
  renderDefaultLayout,
  renderWidgets,
  resolveWidgetTags,
} from '@/core/artifacts/widget-render';

// biome-ignore lint/suspicious/noExplicitAny: the ops are free-form JSON from the Rust test
type Op = Record<string, any>;

async function guard<T>(run: () => Promise<T>): Promise<T | { error: string }> {
  try {
    return await run();
  } catch (err) {
    return { error: (err as Error).message };
  }
}

function tool(id: string) {
  const t = getToolboxRegistry().get(id);
  if (!t) throw new Error(`no tool ${id}`);
  return t;
}

/** `handleEmbed` between authorization and the token: body and stylesheet. */
async function embed(artifactId: string) {
  const artifact = await artifactsRepository.getById(artifactId);
  if (!artifact) throw new Error('artifact missing');
  const version = artifact.currentVersionId ? await artifactsRepository.getVersion(artifact.currentVersionId) : null;
  const data = (await buildDataBus(artifactId)).data;
  const widgetRender = await renderWidgets(artifactId, data);
  const baseTemplate = version?.htmlTemplate || '';
  const hasWidgets = Object.keys(widgetRender.bySlot).length > 0;
  const defaultLayout = hasWidgets ? await renderDefaultLayout(artifactId, widgetRender.bySlot) : '';
  const template = baseTemplate
    || (hasWidgets ? defaultLayout : (BUILTIN_TEMPLATES[artifact.type] || BUILTIN_TEMPLATES.dashboard));
  const widgetCss = hasWidgets ? `${DEFAULT_LAYOUT_CSS}\n${widgetRender.css}` : '';
  const css = `${ARTIFACT_BASE_CSS}\n${widgetCss}\n${version?.css ?? ''}`.trim();
  const body = await guard(async () => resolveWidgetTags(renderTemplate(template, { data, title: artifact.title }), widgetRender.bySlot));
  return { body, css };
}

function resolveBusPath(root: Record<string, unknown>, expr: string): unknown {
  if (!expr) return root;
  const parts = expr.split('.').map((p) => p.trim()).filter(Boolean);
  let cur: unknown = root;
  for (const p of parts) {
    if (cur == null) return undefined;
    if (Array.isArray(cur)) cur = cur[Number(p)];
    else if (typeof cur === 'object') cur = (cur as Record<string, unknown>)[p];
    else return undefined;
  }
  return cur;
}

/** `handleExport` from the export lookup on. */
async function exportRun(artifactId: string, exportId: string) {
  const exp = await artifactsRepository.getExportByPublicId(artifactId, exportId);
  if (!exp) return { status: 404 };
  const t = getToolboxRegistry().get(exp.toolId);
  if (!t || t.family !== 'export') return { status: 500, text: 'Export tool not registered' };
  const bus = await buildDataBus(artifactId);
  const resolved: Record<string, unknown> = { ...(exp.paramsJson ?? {}) };
  for (const [paramName, pathExpr] of Object.entries(exp.bindJson ?? {})) {
    resolved[paramName] = resolveBusPath(bus.data, pathExpr);
  }
  try {
    const out = await t.execute(resolved, { principalId: '', workspaceId: '', artifactId, nodeName: exportId });
    const payload = out as { filename: string; contentType: string; body: string };
    if (!out || typeof out !== 'object') throw new Error('export tool returned non-object');
    if (typeof payload.body !== 'string') throw new Error('export tool returned no `body` string');
    return { status: 200, filename: payload.filename, contentType: payload.contentType, body: payload.body };
  } catch {
    return { status: 500, text: 'Export failed' };
  }
}

/** What a bundle leaves behind in a small DOM-less global. */
function effects(code: string): unknown {
  const sandbox: Record<string, unknown> = { document: { title: '' }, window: {}, out: [] as unknown[] };
  sandbox.window = sandbox;
  try {
    vm.runInNewContext(code, sandbox, { timeout: 1000 });
  } catch (err) {
    return { threw: (err as Error).message };
  }
  return JSON.parse(JSON.stringify({ title: (sandbox.document as { title: string }).title, out: sandbox.out, x: sandbox.x ?? null }));
}

await initializeDb();
await ensureToolboxLoaded();
try {
  const out: unknown[] = [];
  for (const op of JSON.parse(process.argv[2]) as Op[]) {
    switch (op.fn) {
      case 'transform':
        out.push(await guard(async () => {
          const v = await tool(op.id).execute(op.params, { principalId: '', workspaceId: '', input: op.input, previousInput: op.previous });
          return v === undefined ? { undefined: true } : { value: v };
        }));
        break;
      case 'widget':
        out.push(await guard(async () => tool(op.id).execute(op.params, { principalId: '', workspaceId: '' })));
        break;
      case 'export':
        out.push(await guard(async () => {
          const r = (await tool(op.id).execute(op.params, { principalId: '', workspaceId: '' })) as Record<string, unknown>;
          return typeof r.body === 'string' ? r : { noBody: true };
        }));
        break;
      case 'collect':
        out.push(await guard(async () => ({ value: await dispatchCollector(op.id, op.params, { principalId: 'p', workspaceId: 'w' }) })));
        break;
      case 'bus':
        out.push(await buildDataBus(op.artifactId));
        break;
      case 'embed':
        out.push(await embed(op.artifactId));
        break;
      case 'exportRun':
        out.push(await exportRun(op.artifactId, op.exportId));
        break;
      case 'bundleCheck':
        out.push(await guard(async () => {
          validateUserBundle(op.source);
          // The compiler's message is the bundler's own (an accepted deviation).
          const built = await build({ stdin: { contents: op.source }, bundle: true, platform: 'browser', format: 'iife', minify: true, write: false, logLevel: 'silent' })
            .then(() => true, () => false);
          return built ? { ok: true } : { error: 'bundler: build failed' };
        }));
        break;
      case 'registry': {
        const r = getToolboxRegistry();
        out.push({
          list: r.list(),
          search: (op.searches as [string, number][]).map(([q, k]) => r.search(q, k)),
          describe: (op.ids as string[]).map((id) => r.describe(id)),
          validate: await Promise.all((op.specs as Op[]).map((s) => guard(async () => validatePipeline(s as never)))),
        });
        break;
      }
      case 'bundles':
        out.push(await Promise.all((op.cases as { source: string; rust: string }[]).map(async (c) => {
          const built = await build({ stdin: { contents: c.source }, bundle: true, platform: 'browser', format: 'iife', minify: true, write: false, logLevel: 'silent' });
          return { node: effects(built.outputFiles[0].text), rust: effects(c.rust) };
        })));
        break;
      default:
        throw new Error(`unknown op ${op.fn}`);
    }
  }
  console.log(JSON.stringify({ out }));
} finally {
  await closeDb();
}
await new Promise((resolve) => process.stdout.write('', resolve));
process.exit(0);
