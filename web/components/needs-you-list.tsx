'use client';

import { SessionLink, WorkspaceLink } from '@/components/desktop/session-link';
import { needsYouHref } from '@/lib/needs-you';
import { useWorkspace } from '@/lib/workspace-context';
import type { NeedsYouItem } from '../../src/shared/companion-threads';

/** The rows of the Needs you list; one in another workspace than the selected one names it. */
export function NeedsYouList({ items, onOpen }: { items: NeedsYouItem[]; onOpen?: () => void }) {
  const { workspaces, activeWorkspace } = useWorkspace();
  return (
    <ul>
      {items.map((item) => {
        // A goal or thread that waits by itself has a page, not a session to open beside this one.
        const Link = item.sessionId ? SessionLink : WorkspaceLink;
        return (
        <li key={item.id} className="border-b border-outline-variant/30 last:border-b-0">
          <Link href={needsYouHref(item)} workspaceId={item.workspaceId} onClick={onOpen}
            className="flex items-start gap-2 px-3 py-2 hover:bg-surface-container-high">
            <span aria-hidden className="mt-1.5 shrink-0 dot dot-warn" />
            <span className="min-w-0 flex-1">
              <span className="block truncate text-[13px] text-on-surface">{item.title}</span>
              <span className="block truncate text-[11px] text-on-surface-variant">
                {item.workspaceId !== activeWorkspace?.id && `${workspaces.find((w) => w.id === item.workspaceId)?.name ?? 'Another workspace'} · `}{item.activity}
              </span>
            </span>
          </Link>
        </li>
        );
      })}
    </ul>
  );
}
