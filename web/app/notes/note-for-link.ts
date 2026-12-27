import type { NoteIndexEntry } from './types';

/** Client mirror of `slugify()` in rust/crates/octipus-rag/src/scope.rs: a `[[target]]`'s slug. */
export function slugOf(input: string): string {
  return input.trim().toLowerCase().replace(/\s+/g, '-').replace(/[^a-z0-9/_-]/g, '').replace(/-{2,}/g, '-').replace(/\/{2,}/g, '/').replace(/^[-/]+|[-/]+$/g, '');
}

/**
 * The note a `[[target]]` means: the one at that slug, else one moved away
 * from it, else one of that title. The workspace's own note comes before one
 * of the same name that applies to everything, as on the server.
 */
export function noteForLink<T extends Pick<NoteIndexEntry, 'slug' | 'title' | 'workspaceId' | 'movedFrom'>>(notes: T[], target: string): T | undefined {
  const own = [...notes].sort((a, b) => Number(!a.workspaceId) - Number(!b.workspaceId));
  const slug = slugOf(target);
  const title = target.trim().toLowerCase();
  return own.find((n) => n.slug === slug)
    ?? own.find((n) => n.movedFrom?.includes(slug))
    ?? own.find((n) => n.title.toLowerCase() === title);
}
