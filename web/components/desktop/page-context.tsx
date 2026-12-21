import { ChevronRight } from 'lucide-react';
import Link from 'next/link';
import { useLocation } from 'react-router-dom';
import { destinationForLocation } from './destinations';
import { useDestinationGroups } from './use-destinations';

export function DesktopPageContext() {
  const { pathname, search } = useLocation();
  const { groups } = useDestinationGroups();
  const location = new URLSearchParams(search);
  // Creation flags are one-shot actions; the page still belongs to its destination.
  location.delete('new');
  const href = `${pathname}?${location}`;
  const entries = groups.flatMap(group => group.entries);
  const entry = destinationForLocation(entries, href);
  const group = groups.find(group => entry && group.entries.includes(entry));
  const parent = entry?.parent ? entries.find(candidate => candidate.id === entry.parent) : undefined;
  const fallback = /^\/spaces\/[^/]+\/settings$/.test(pathname) ? 'Manage this space'
    : pathname === '/onboarding' ? 'Getting started'
    : pathname === '/link-account' ? 'Link account'
    : null;
  if (!entry && !fallback) return null;

  const title = entry && parent ? entry.title.replace(`${parent.title} · `, '') : entry?.title ?? fallback;
  const category = group?.title ?? (fallback === 'Manage this space' ? 'Space' : null);
  const divider = <ChevronRight className="shrink-0 text-outline" size={13} aria-hidden />;

  return <nav aria-label="Page location" className="flex shrink-0 items-center gap-1.5 border-b border-outline-variant bg-surface-container-low px-3 py-1.5 text-xs text-on-surface-variant sm:px-4">
    {category && <><span className="shrink-0">{category}</span>{divider}</>}
    {entry?.section && <><span className="hidden sm:inline">{entry.section}</span><span className="hidden sm:inline">{divider}</span></>}
    {parent && <><Link className="truncate hover:underline" href={parent.href}>{parent.title}</Link>{divider}</>}
    <span aria-current="page" className="truncate font-medium text-on-surface">{title}</span>
  </nav>;
}
