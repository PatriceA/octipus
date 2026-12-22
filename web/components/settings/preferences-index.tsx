'use client';

import { ArrowLeft, ChevronRight, Search, type LucideIcon } from 'lucide-react';
import Link from 'next/link';
import { useState, type ReactNode } from 'react';
import type { PreferenceScope } from './settings-map';

interface PreferenceLink {
  href: string;
  title: string;
  description?: string;
  keywords?: string;
  scope?: PreferenceScope | readonly PreferenceScope[];
}

interface PreferenceGroup {
  id: string;
  name: string;
  description: string;
  icon: LucideIcon;
  entries: readonly PreferenceLink[];
}

export function ScopeLabel({ scope }: { scope: NonNullable<PreferenceLink['scope']> }) {
  return <span className="text-xs text-on-surface-variant">
    {typeof scope === 'string' ? scope : scope.join(' · ')}
  </span>;
}

function words(value: string) {
  return value.toLowerCase().split(/[^a-z0-9]+/).filter(Boolean);
}

export function PreferencesIndex({
  href,
  groupId,
  groups,
  searchLabel,
  backLabel,
  footer,
}: {
  href: string;
  groupId: string | null;
  groups: readonly PreferenceGroup[];
  searchLabel: string;
  backLabel: string;
  footer?: ReactNode;
}) {
  const [query, setQuery] = useState('');
  const terms = words(query);
  const permitted = groups.filter(group => group.entries.length > 0);
  const selected = permitted.find(group => group.id === groupId);
  const results = terms.length ? permitted.map(group => ({
    ...group,
    entries: group.entries.filter(entry => {
      const candidates = words(`${group.name} ${entry.title} ${entry.description ?? ''} ${entry.keywords ?? ''}`);
      return terms.every(term => candidates.some(word => word.startsWith(term)));
    }),
  })).filter(group => group.entries.length) : selected ? [selected] : [];
  const browsing = !terms.length && !selected;

  return <div className="preferences-index" data-view={terms.length ? 'search' : selected ? 'group' : 'overview'}>
    {selected && <Link href={href} onClick={() => setQuery('')} className="preferences-back inline-flex items-center gap-2 text-sm text-primary hover:underline">
      <ArrowLeft size={16} aria-hidden />{backLabel}
    </Link>}
    <label className="settings-search !mb-0 focus-within:outline-2 focus-within:outline-primary">
      <Search size={18} aria-hidden />
      <span className="sr-only">{searchLabel}</span>
      <input type="search" placeholder={searchLabel} value={query} onChange={event => setQuery(event.target.value)} />
    </label>

    {!terms.length && <nav aria-label="Categories" className="preferences-categories">
      <ul>
        {permitted.map(({ id, name, description, icon: Icon }) => <li key={id}>
          <Link aria-current={selected?.id === id ? 'page' : undefined} href={`${href}?group=${id}`} className="flex items-center gap-3 px-4 py-3 hover:bg-surface-container-high focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary">
            <Icon size={20} aria-hidden className="shrink-0 text-primary" />
            <span className="min-w-0 flex-1">
              <span className="block text-sm font-medium">{name}</span>
              <span className="preferences-description block text-xs text-on-surface-variant">{description}</span>
            </span>
            <ChevronRight size={16} aria-hidden className="shrink-0 text-on-surface-variant" />
          </Link>
        </li>)}
      </ul>
    </nav>}

    {results.map(group => <section key={group.id} aria-label={group.name}>
      <h2 className="mb-3 text-lg font-medium text-on-surface">{group.name}</h2>
      <ul className="divide-y divide-outline-variant overflow-hidden rounded-xl border border-outline-variant bg-surface-container-low">
        {group.entries.map(entry => <li key={entry.href}>
          <Link href={entry.href} className="flex items-center gap-3 px-4 py-3 hover:bg-surface-container-high focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary">
            <span className="min-w-0 flex-1">
              <span className="block text-sm font-medium">{entry.title}</span>
              {entry.description && <span className="block text-xs text-on-surface-variant">{entry.description}</span>}
              {entry.scope && <ScopeLabel scope={entry.scope} />}
            </span>
            <ChevronRight size={16} aria-hidden className="shrink-0 text-on-surface-variant" />
          </Link>
        </li>)}
      </ul>
    </section>)}
    {!!terms.length && !results.length && <p role="status" className="text-sm text-on-surface-variant">No matches found.</p>}
    {browsing && footer}
  </div>;
}
