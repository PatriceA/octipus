'use client';

import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query';
import { Search } from 'lucide-react';
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { useWorkspaceId } from '@/lib/workspace-context';
import { useGatewayMessages } from '@/lib/gateway-context';
import { api, ApiError } from '@/lib/api';
import type { SessionWorkProduct, SessionWorkProducts } from '../../../src/shared/session-changes';

export const productQueryKey = (workspaceId: string | null, sessionId: string | null, mode: 'files' | 'changes') =>
  ['session-work-products', workspaceId, sessionId, mode] as const;

class ProductsUnavailable extends Error {}

export function WorkProducts({
  sessionId,
  mode,
  renderItem,
}: {
  sessionId: string | null;
  mode: 'files' | 'changes';
  renderItem: (item: SessionWorkProduct) => ReactNode;
}) {
  const workspaceId = useWorkspaceId();
  const client = useQueryClient();
  const [search, setSearch] = useState('');
  const [query, setQuery] = useState('');
  const liveRefresh = useRef<number | undefined>(undefined);
  useEffect(() => {
    const timer = window.setTimeout(() => setQuery(search.trim()), 250);
    return () => window.clearTimeout(timer);
  }, [search]);

  const queryKey = productQueryKey(workspaceId, sessionId, mode);
  useGatewayMessages(message => {
    const written = message.type === 'event' && message.event.sessionId === sessionId
      && message.event.type === 'agent.action' && (message.event.payload as { type?: string } | null)?.type === 'file_change';
    const replayGap = message.type === 'replay' && message.sessionId === sessionId && message.gap;
    if (!written && !replayGap) return;
    window.clearTimeout(liveRefresh.current);
    liveRefresh.current = window.setTimeout(() => void client.invalidateQueries({ queryKey }), 500);
  });
  useEffect(() => () => window.clearTimeout(liveRefresh.current), [workspaceId, sessionId, mode]);

  const items = useInfiniteQuery<SessionWorkProducts>({
    queryKey: [...queryKey, 'list', query],
    enabled: !!sessionId,
    initialPageParam: '',
    getNextPageParam: page => page.nextCursor ?? undefined,
    queryFn: async ({ pageParam }) => {
      let page: SessionWorkProducts;
      try {
        page = await api.get<SessionWorkProducts>(`/sessions/${encodeURIComponent(sessionId!)}/${mode}?${new URLSearchParams({
          view: mode === 'files' ? 'touched' : 'session', q: query, after: String(pageParam),
        })}`);
      } catch (error) {
        if (error instanceof ApiError && error.status === 400 && /missing required query param: path/i.test(error.message)) {
          throw new ProductsUnavailable();
        }
        throw error;
      }
      if (!Array.isArray(page?.items) || !(page.nextCursor === null || typeof page.nextCursor === 'string')) {
        throw new ProductsUnavailable();
      }
      return page;
    },
    refetchInterval: 30_000,
    retry: false,
  });
  const { data, fetchNextPage, hasNextPage, isFetching, isError } = items;
  useEffect(() => {
    // Continue through sparse evidence until the first search match. Each
    // request bounds the work and the server applies workspace checks first.
    if (query && query === search.trim() && hasNextPage && !isFetching && !isError
      && data?.pages.every(page => !page.items.length)) void fetchNextPage();
  }, [data, fetchNextPage, hasNextPage, isError, isFetching, query, search]);

  if (!sessionId) return <p className="text-sm text-on-surface-variant">Select a session first.</p>;

  const listed = new Set<string>();
  const groups = new Map<string, SessionWorkProduct[]>();
  for (const item of items.data?.pages.flatMap(page => page.items) ?? []) {
    if (listed.has(item.path)) continue;
    listed.add(item.path);
    const group = groups.get(item.group) ?? [];
    group.push(item);
    groups.set(item.group, group);
  }

  return <section aria-label={mode === 'files' ? 'Session files' : 'Session changes'} className="space-y-3">
    <div className="flex flex-wrap items-center gap-2">
      <label className="flex min-w-32 flex-1 items-center gap-2 rounded-lg border border-outline-variant bg-surface px-2.5 py-2 focus-within:ring-2 focus-within:ring-primary">
        <Search size={16} aria-hidden />
        <input type="search" aria-label={mode === 'files' ? 'Search session files' : 'Search session changes'}
          placeholder="Search paths" value={search} onChange={event => setSearch(event.target.value)} className="w-full min-w-0 bg-transparent text-sm outline-none" />
      </label>
      <button type="button" disabled={items.isFetching} className="rounded-lg border border-outline-variant px-3 py-2 text-sm disabled:opacity-50"
        onClick={() => void client.invalidateQueries({ queryKey })}>
        {mode === 'files' ? 'Refresh files' : 'Refresh changes'}
      </button>
    </div>
    {items.isPending && <p role="status" className="text-sm text-on-surface-variant">Loading…</p>}
    {items.isError && <p role="alert" className="text-sm text-error">{items.error instanceof ProductsUnavailable
      ? 'Session file activity is unavailable on this server. Update or restart the Octipus backend, then refresh.'
      : `Could not load ${mode}. Use Refresh to try again.`}</p>}
    {items.isSuccess && !listed.size && !items.hasNextPage && <p className="text-sm text-on-surface-variant">
      {query ? 'No matching paths.' : mode === 'files' ? 'No recorded files are available to open.' : 'No working-tree changes for this session’s recorded files.'}
    </p>}
    {items.data?.pages.some(page => page.limited) && <p className="text-xs text-on-surface-variant">Some activity may be missing because a repository could not be read.</p>}
    {Array.from(groups, ([group, entries]) => <section key={group} aria-label={group}>
      <h3 className="mb-2 mt-5 break-all text-xs font-medium text-primary">{group}</h3>
      <ul className="divide-y divide-outline-variant/50 overflow-hidden rounded-xl bg-surface-container-low">
        {entries.map(item => <li key={item.path}>{renderItem(item)}</li>)}
      </ul>
    </section>)}
    {items.hasNextPage && <button type="button" disabled={items.isFetchingNextPage} onClick={() => void items.fetchNextPage()}
      className="rounded-lg border border-outline-variant px-3 py-2 text-sm disabled:opacity-50">
      {items.isFetchingNextPage ? 'Loading…' : 'Show more'}
    </button>}
  </section>;
}
