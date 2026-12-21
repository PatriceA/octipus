import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { useWorkspaceId } from '@/lib/workspace-context';

export function businessDetailHref(path: string, key: string, id: string, workspaceId: string | null) {
  const params = new URLSearchParams({ [key]: id });
  if (workspaceId) params.set('space', workspaceId);
  return `${path}?${params}`;
}

export function useBusinessSelection(key: string) {
  const workspaceId = useWorkspaceId();
  const params = useSearchParams();
  const pathname = usePathname();
  const router = useRouter();
  const space = params.get('space');
  const id = params.get(key);
  const selected = id && /^[\w-]{1,128}$/.test(id) && (!space || space === workspaceId) ? id : null;

  function select(id: string | null) {
    const next = new URLSearchParams(params);
    if (id) {
      next.set(key, id);
      if (workspaceId) next.set('space', workspaceId);
    } else {
      next.delete(key);
      next.delete('space');
    }
    const query = next.toString();
    if (query !== params.toString()) router.push(query ? `${pathname}?${query}` : pathname);
  }

  return [selected, select] as const;
}
