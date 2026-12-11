/**
 * Node side of tests/artifacts_parity.rs: runs src/core/artifacts' renderer,
 * CSP builder, slug rules and conflicts, version writer, share links and
 * viewer-token check over the seeded database and prints one JSON object:
 * `{ out: [...one result per op], state: {...tables after the ops} }`.
 *
 *   artifacts-peer.ts '<json ops>'
 *
 * ARTIFACT_BUNDLES_DIR names the bundles root (the settings service is not
 * running, so bundlesRoot() falls back to it; the token key falls back to
 * the HKDF of JWT_SECRET the same way).
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { existsSync, readFileSync } from 'fs';
import { join } from 'path';
import { closeDb, initializeDb, queryRaw } from '@/db/postgres';
import { artifactsRepository } from '@/db/repositories/artifacts-repository';
import { buildEmbedCsp, embedCspHeader, isEmbedOrigin } from '@/core/artifacts/csp';
import { escapeHtml, escapeTemplateValue, extractInteractiveScript, renderRssFeed, renderTemplate, sanitizeTemplate, BUILTIN_TEMPLATES } from '@/core/artifacts/render';
import { mintShareLink, verifyShareLinkToken } from '@/core/artifacts/share-link';
import { publicSlugConflict, slugTakenConflict, suggestFreeSlug } from '@/core/artifacts/slug';
import { restoreVersion, writeVersion } from '@/core/artifacts/version-writer';
import { authorizeArtifactViewerToken, revokeArtifactViewers } from '@/core/artifacts/viewer-access';
import { ARTIFACT_SLUG_RE, slugFromTitle } from '@/shared/artifacts';

// biome-ignore lint/suspicious/noExplicitAny: the ops are free-form JSON from the Rust test
type Op = Record<string, any>;

const root = process.env.ARTIFACT_BUNDLES_DIR as string;
const BUILD_FAILED = "The page's JavaScript did not build";

function readOr(path: string): string | null {
  return existsSync(path) ? readFileSync(path, 'utf8') : null;
}

/** Whether `<root>/<aid>/<vid>/bundle.js` is the seeded bundle carried forward. */
const carried = (aid: string, vid: string) => readOr(join(root, aid, vid, 'bundle.js')) === 'SEED';

async function guard<T>(run: () => Promise<T>): Promise<T | { error: string }> {
  try {
    return await run();
  } catch (err) {
    return { error: (err as Error).message };
  }
}

await initializeDb();
try {
  const out: unknown[] = [];
  for (const [i, op] of (JSON.parse(process.argv[2]) as Op[]).entries()) {
    if (process.env.PEER_TRACE) console.error(i, op.fn);
    switch (op.fn) {
      case 'render':
        out.push(await guard(async () => renderTemplate(op.builtin ? BUILTIN_TEMPLATES[op.builtin] : op.template, { data: op.data, title: op.title })));
        break;
      case 'sanitize':
        out.push(sanitizeTemplate(op.html));
        break;
      case 'extract':
        out.push(extractInteractiveScript(op.html));
        break;
      case 'escape':
        out.push(await guard(async () => [escapeHtml(op.value), escapeTemplateValue(op.value)]));
        break;
      case 'csp':
        out.push(await guard(async () => {
          const csp = buildEmbedCsp(op.input);
          return { csp, header: embedCspHeader(csp) };
        }));
        break;
      case 'origin':
        out.push(isEmbedOrigin(op.value));
        break;
      case 'slugFromTitle':
        out.push(slugFromTitle(op.title));
        break;
      case 'slugValid':
        out.push(ARTIFACT_SLUG_RE.test(op.slug));
        break;
      case 'rss':
        out.push(renderRssFeed(op.input));
        break;
      case 'suggest':
        out.push(await suggestFreeSlug(op.ws, op.slug, { public: op.public }));
        break;
      case 'taken':
        out.push(await slugTakenConflict(op.ws, op.slug, { public: op.public }));
        break;
      case 'publicConflict':
        out.push(await publicSlugConflict(op.ws, op.slug));
        break;
      case 'write':
        out.push(await guard(async () => {
          const r = await writeVersion(op.input);
          return {
            versionId: r.versionId,
            // The build itself is the caller's in Rust: drop its failure warning here.
            warnings: r.warnings.filter((w) => !w.startsWith(BUILD_FAILED)),
            buildSource: readOr(join(root, op.input.artifactId, r.versionId, 'entry.js')),
            bundleCopied: carried(op.input.artifactId, r.versionId),
          };
        }));
        break;
      case 'restore': {
        const target = await artifactsRepository.getVersion(op.targetVersionId);
        if (!target) throw new Error(`no version ${op.targetVersionId}`);
        out.push(await guard(async () => {
          const r = await restoreVersion({ artifactId: op.artifactId, target, userId: op.userId });
          return { versionId: r.versionId, bundleCopied: carried(op.artifactId, r.versionId) };
        }));
        break;
      }
      case 'verifyLink':
        out.push(await verifyShareLinkToken(op.token));
        break;
      case 'mintVerify': {
        const before = Date.now();
        const m = await mintShareLink({ artifactId: op.artifactId, createdByUserId: op.userId, ttlSeconds: op.ttl, scope: op.scope });
        out.push({
          id: m.id,
          tokenShape: /^[0-9a-f]{64}$/.test(m.token),
          ttlSeconds: Math.round((m.expiresAt.getTime() - before) / 1000),
          verified: await verifyShareLinkToken(m.token),
        });
        break;
      }
      case 'revoke':
        // The cutoff is set before the gateway hub is loaded; closing viewers is not compared.
        await revokeArtifactViewers(op.artifactId, 'test').catch(() => undefined);
        out.push(null);
        break;
      case 'authorize': {
        const r = await authorizeArtifactViewerToken(op.token, op.artifactId);
        out.push(r ? { payload: r.payload, artifactId: r.artifact.id } : null);
        break;
      }
      default:
        throw new Error(`unknown op ${op.fn}`);
    }
  }
  // Same statements as `state()` in artifacts_parity.rs.
  const artifacts = (await queryRaw(
    `SELECT id::text AS id, slug, current_version_id::text AS "currentVersionId", updated_at > created_at AS touched,
            deleted_at IS NOT NULL AS deleted FROM artifacts ORDER BY id`,
  )).rows;
  const versions = (await queryRaw(
    `SELECT id::text AS id, artifact_id::text AS "artifactId", html_template AS "htmlTemplate", js_bundle_sha256 AS "jsBundleSha256",
            css, schema_json AS "schemaJson", change_summary AS "changeSummary", created_by_user_id::text AS "createdByUserId"
       FROM artifact_versions ORDER BY created_at, id`,
  )).rows;
  const links = (await queryRaw(
    `SELECT artifact_id::text AS "artifactId", scope_json AS "scopeJson", created_by_user_id::text AS "createdByUserId",
            revoked_at IS NOT NULL AS revoked FROM artifact_share_links ORDER BY created_at, id`,
  )).rows;
  console.log(JSON.stringify({ out, state: { artifacts, versions, links } }));
} finally {
  await closeDb();
}
// The gateway hub (loaded by events.ts) keeps handles open: exit explicitly.
// Exit once stdout has drained: under load a pipe holds as little as 8 KiB.
process.stdout.write('', () => process.exit(0));
