import { openSessionsLauncher } from '../desktop/launcher-navigation';
import { ArrowRight, ChevronDown, CircleHelp, Search, X } from 'lucide-react';
import Link from 'next/link';
import { useCallback, useEffect, useId, useRef, useState, type MouseEvent } from 'react';
import { useLocation } from 'react-router-dom';
import { useWorkspace } from '@/lib/workspace-context';
import { useDesktopPanes } from '../desktop/panes';
import { useDestinationGroups } from '../desktop/use-destinations';
import { OPEN_HELP_TOPIC } from './open-help-topic';
import { availableHelpTopics, helpDestination, searchHelpTopics, type AvailableHelpTopic } from './search';

export function WorkspaceHelp() {
  const dialog = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const titleId = useId();
  const [query, setQuery] = useState('');
  const [open, setOpen] = useState<{ topicId?: string } | null>(null);

  const show = useCallback((topicId?: string) => {
    setQuery('');
    setOpen({ topicId });
    if (!dialog.current?.open) dialog.current?.showModal();
    search.current?.focus();
  }, []);

  useEffect(() => {
    function onOpen(event: Event) {
      if (event instanceof CustomEvent && typeof event.detail === 'string') show(event.detail);
    }
    window.addEventListener(OPEN_HELP_TOPIC, onOpen);
    return () => window.removeEventListener(OPEN_HELP_TOPIC, onOpen);
  }, [show]);

  return <>
    <button type="button" aria-label="Help" aria-haspopup="dialog" title="Help"
      className="flex min-h-8 shrink-0 cursor-pointer items-center gap-1.5 rounded-lg px-2 text-sm text-on-surface-variant hover:bg-surface-container hover:text-on-surface"
      onClick={event => { event.currentTarget.focus(); show(); }}>
      <CircleHelp size={17} aria-hidden /><span className="hidden sm:inline">Help</span>
    </button>
    <dialog ref={dialog} aria-labelledby={titleId}
      className="inset-0 m-auto w-[calc(100%-1.5rem)] max-w-2xl overflow-hidden rounded-2xl border border-outline-variant bg-surface-container-low font-sans text-on-surface shadow-2xl backdrop:bg-black/60"
      onClose={() => { if (!dialog.current?.open) setOpen(null); }}
      onClick={event => { if (event.target === event.currentTarget) dialog.current?.close(); }}>
      <div className="flex h-[min(42rem,calc(100dvh-1.5rem))] flex-col">
        <div className="shrink-0 space-y-3 border-b border-outline-variant px-4 py-4 sm:px-6">
          <div className="flex items-center justify-between gap-3">
            <h2 id={titleId} className="text-xl font-semibold">Help</h2>
            <button type="button" aria-label="Close Help" onClick={() => dialog.current?.close()}
              className="cursor-pointer rounded-lg p-2 text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface">
              <X size={18} aria-hidden />
            </button>
          </div>
          <div className="relative">
            <Search size={16} aria-hidden className="pointer-events-none absolute start-3 top-1/2 -translate-y-1/2 text-on-surface-variant" />
            <input ref={search} type="search" aria-label="Search Help" placeholder="Search guides"
              className="w-full rounded-lg border border-outline-variant bg-surface px-3 py-2 ps-9 text-sm placeholder:text-on-surface-variant focus:border-primary"
              value={query} onChange={event => setQuery(event.target.value)} />
          </div>
        </div>
        {open && <HelpResults query={query} topicId={open.topicId} close={() => dialog.current?.close()} />}
      </div>
    </dialog>
  </>;
}

function HelpResults({ query, topicId, close }: { query: string; topicId?: string; close: () => void }) {
  const { pathname, search } = useLocation();
  const desktop = useDesktopPanes();
  const { access } = useWorkspace();
  const { groups } = useDestinationGroups();
  const entries = groups.flatMap(group => group.entries);
  const pane = desktop?.panes.find(item => item.id === desktop.selected);
  const current = helpDestination(entries, pane?.href ?? pathname + search);
  const topics = availableHelpTopics(entries, access);
  const requested = topics.find(({ topic }) => topic.id === topicId);
  const searching = query.trim().length > 0;
  const matching = searching ? searchHelpTopics(topics, query) : [];
  const contextual = !searching && current ? topics.filter(({ topic }) =>
    topic.destinations.includes(current.id) || topic.context?.includes(current.id)) : [];
  const remaining = topics.filter(topic => !contextual.includes(topic));

  function follow(event: MouseEvent<HTMLAnchorElement>, href: string) {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    if (href === '/chat') {
      event.preventDefault();
      close();
      openSessionsLauncher();
      return;
    }
    if (desktop?.openCurrent(href)) event.preventDefault();
    close();
  }

  function guides(list: readonly AvailableHelpTopic[], expand = false) {
    return <ul className="divide-y divide-outline-variant">
      {list.map(({ topic, links }) => <li key={topic.id}>
        <details open={expand && list.length === 1 ? true : undefined} className="group">
          <summary className="flex cursor-pointer list-none items-start justify-between gap-3 rounded-sm py-3 [&::-webkit-details-marker]:hidden">
            <span>
              <span className="block font-medium text-on-surface">{topic.title}</span>
              <span className="mt-1 block text-sm text-on-surface-variant">{topic.summary}</span>
            </span>
            <ChevronDown size={16} aria-hidden className="mt-1 shrink-0 text-on-surface-variant group-open:rotate-180" />
          </summary>
          <div className="space-y-3 pb-4 text-sm leading-relaxed">
            <ol className="list-decimal space-y-1.5 ps-5">
              {topic.steps.map(step => <li key={step}>{step}</li>)}
            </ol>
            {topic.example && <p className="rounded-lg bg-surface-container px-3 py-2"><strong>Example.</strong> {topic.example}</p>}
            <p><strong>If you get stuck.</strong> {topic.recovery}</p>
            <div className="flex flex-wrap gap-2">
              {links.map(link => <Link key={link.id} href={link.href} onClick={event => follow(event, link.href)}
                className="inline-flex items-center gap-1.5 rounded-lg border border-outline-variant px-2.5 py-1.5 font-medium text-primary hover:bg-surface-container-high">
                {link.title}<ArrowRight size={14} aria-hidden />
              </Link>)}
            </div>
          </div>
        </details>
      </li>)}
    </ul>;
  }

  return <div className="min-h-0 flex-1 overflow-y-auto px-4 py-4 sm:px-6">
    {searching ? <>
      <h3 role="status" className="text-sm font-medium text-on-surface-variant">
        {matching.length === 0 ? 'No guides match this search.' : `${matching.length} matching ${matching.length === 1 ? 'guide' : 'guides'}`}
      </h3>
      {guides(matching, true)}
    </> : requested ? guides([requested], true) : <>
      {topicId && <p role="status" className="mb-3 text-sm text-on-surface-variant">This guide is unavailable in the current workspace.</p>}
      {contextual.length > 0 && current && <section className="mb-4">
        <h3 className="text-sm font-semibold text-primary">Help for {current.title}</h3>
        {guides(contextual)}
      </section>}
      {remaining.length > 0 && <section>
        <h3 className="text-sm font-semibold text-on-surface-variant">{contextual.length ? 'More guides' : 'Browse guides'}</h3>
        {guides(remaining)}
      </section>}
    </>}
  </div>;
}
