/**
 * Links that say which workspace their page belongs to. `?workspace=` names
 * it; an empty one means nobody knew, so the app asks the server before it
 * shows the page. `components/workspace-gate.tsx` reads and removes it.
 */
const PARAM = 'workspace';

function split(href: string) {
  const [, path, query, hash] = /^([^?#]*)(?:\?([^#]*))?(#.*)?$/.exec(href)!;
  const params = new URLSearchParams(query);
  return { params, build: () => `${path}${params.size ? `?${params}` : ''}${hash ?? ''}` };
}

export function inWorkspace(href: string, workspaceId: string | null | undefined): string {
  const { params, build } = split(href);
  params.set(PARAM, workspaceId ?? '');
  return build();
}

/** The workspace a link names: `''` when it is not known, null when it says nothing. */
export const linkWorkspace = (href: string) => split(href).params.get(PARAM);

export function withoutWorkspace(href: string): string {
  const { params, build } = split(href);
  if (!params.has(PARAM)) return href;
  params.delete(PARAM);
  return build();
}

/** A session, which may be in another workspace than the selected one. */
export const sessionHref = (sessionId: string, workspaceId: string | null | undefined) =>
  inWorkspace(`/chat?session=${encodeURIComponent(sessionId)}`, workspaceId);
