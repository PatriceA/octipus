import { ArrowLeft, ChevronRight, Columns2, House, ListTodo, MessageSquare, NotebookPen, Plus, Search, Settings, Shield, Sun, X } from 'lucide-react';
import Link from 'next/link';
import { useLocation, useNavigate } from 'react-router-dom';
import { useEffect, useRef, useState } from 'react';
import { openQuickAddTodo } from '@/components/todos/quick-add-dialog';
import { useAuth } from '@/lib/auth-context';
import { useModules, usePageOn } from '@/lib/modules';
import { pluginDashboardHref, pluginPageHref, usePluginDashboards, usePluginPages } from '@/lib/plugin-pages';
import { overlayOpen } from '@/lib/shortcut-guard';
import { useWorkspace } from '@/lib/workspace-context';
import { adminDestinations, destinationGroups, settingsDestinations, type Destination } from './destinations';
import { useDesktopPanes } from './panes';
import './workspace.css';

const row = 'flex min-h-11 w-full items-center gap-3 rounded-xl px-3 py-2 text-left hover:bg-surface-container-high focus-visible:outline-2 focus-visible:outline-primary';

function useDestinationGroups() {
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const pageOn = usePageOn();
  const modules = useModules().data;
  const pages = usePluginPages(!!user && activeWorkspace?.kind !== 'remote');
  const dashboards = usePluginDashboards(!!user && activeWorkspace?.kind !== 'remote');
  const kind = activeWorkspace?.kind;

  function available(entry: Destination) {
    if (entry.admin && !user?.isAdmin) return false;
    if (entry.module && !modules?.enabled.includes(entry.module) && !(entry.adminWhenOff && user?.isAdmin && modules)) return false;
    if (entry.space === 'rooms' && kind !== 'shared' && kind !== 'remote') return false;
    if (entry.space === 'personal' && kind !== 'personal') return false;
    if (entry.space === 'local' && (!kind || kind === 'remote')) return false;
    if (entry.space === 'remote' && kind !== 'remote') return false;
    return pageOn(entry.href);
  }

  const groups = [
    ...destinationGroups.map(item => ({
      ...item,
      entries: item.entries.map(entry => entry.space || ['todos', 'activity', 'notes'].includes(entry.id)
        ? entry : { ...entry, space: 'local' as const }),
    })),
    { title: 'Apps', description: 'Installed pages and dashboards', entries: kind === 'remote' ? [] : [
      ...(pages.data ?? []).map(page => ({ id: pluginPageHref(page), title: page.title, href: pluginPageHref(page), aliases: page.plugin })),
      ...(dashboards.data ?? []).map(dashboard => ({ id: pluginDashboardHref(dashboard), title: dashboard.title, href: pluginDashboardHref(dashboard), aliases: dashboard.plugin })),
    ] },
    { title: 'Settings', description: 'Preferences, models, connections and access', entries: settingsDestinations },
    { title: 'Administration', description: 'Installation settings and access', entries: adminDestinations },
  ].map(group => ({
    ...group,
    entries: group.entries
      .map(entry => entry.id === 'mail' && !pageOn('/email') ? { ...entry, href: '/mail' } : entry)
      .filter(available),
  })).filter(group => group.entries.length);

  return { groups, available };
}

const shortcuts = [
  { id: 'today', icon: Sun },
  { id: 'sessions', icon: MessageSquare },
  { id: 'todos', icon: ListTodo },
];

function matches(entry: Destination, query: string) {
  const words = `${entry.title} ${entry.aliases ?? ''}`.toLowerCase().split(/[^\p{L}\p{N}]+/u);
  return query.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter(Boolean)
    .every(term => words.some(word => word.startsWith(term)));
}

export function WorkspaceDock() {
  const { activeWorkspace, access } = useWorkspace();
  const desktop = useDesktopPanes();
  const location = useLocation();
  const navigate = useNavigate();
  const { groups, available } = useDestinationGroups();
  const dialog = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState('');
  const [group, setGroup] = useState('');
  const entries = groups.flatMap(item => item.entries);
  const currentGroup = groups.find(item => item.title === group);
  const pinned = shortcuts.flatMap(shortcut => {
    const entry = entries.find(item => item.id === shortcut.id);
    return entry ? [{ ...entry, icon: shortcut.icon }] : [];
  });
  const results = query.trim() ? entries.filter(entry => matches(entry, query)) : [];
  const visible = query.trim() ? results : currentGroup?.entries;
  const canCreate = !!activeWorkspace && activeWorkspace.kind !== 'remote' && access.canWrite;

  function close() {
    dialog.current?.close();
  }

  function show() {
    setQuery('');
    setGroup('');
    dialog.current?.showModal();
    search.current?.focus();
  }

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (event.defaultPrevented || event.repeat || (!event.ctrlKey && !event.metaKey) || event.altKey || event.shiftKey || event.key.toLowerCase() !== 'k') return;
      if (dialog.current?.open || overlayOpen()) return;
      event.preventDefault();
      show();
    }
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

  function newItem(path: string) {
    // Keep the selected item in the URL until its page handles the creation action.
    const params = new URLSearchParams(location.pathname === path ? location.search : '');
    params.set('new', '1');
    close();
    navigate(`${path}?${params}`);
  }

  function selectGroup(title: string) {
    setGroup(title);
    search.current?.focus();
  }

  function destinationLink(entry: Destination) {
    return <div key={entry.id} className="flex items-center gap-1">
      <Link href={entry.href} onClick={close} className={`${row} min-w-0 flex-1`}>
        <span className="min-w-0 flex-1 truncate">{entry.title}</span><ChevronRight size={16} aria-hidden />
      </Link>
      {desktop?.canOpen(entry.href) && <button type="button" className="launcher-action" title={`Open ${entry.title} beside`}
        aria-label={`Open ${entry.title} beside`} onClick={() => { close(); desktop.open(entry.href); }}>
        <Columns2 size={16} aria-hidden />
      </button>}
    </div>;
  }

  return <>
    <nav aria-label="Workspace dock" className="workspace-dock">
      <button type="button" className="workspace-launch-button" onClick={show} aria-label="Open Octipus launcher"
        aria-haspopup="dialog" aria-keyshortcuts="Control+k Meta+k" title="Octipus launcher">
        <img src="/companion-mark.svg" width="32" height="32" alt="" />
      </button>
      <Link href="/" aria-label="Desktop" title="Desktop" aria-current={location.pathname === '/' ? 'page' : undefined}><House size={18} aria-hidden /></Link>
      {pinned.map(entry => <Link key={entry.id} href={entry.href} aria-label={entry.title} title={entry.title}
        aria-current={location.pathname === entry.href ? 'page' : undefined}><entry.icon size={18} aria-hidden /></Link>)}
    </nav>

    <dialog ref={dialog} aria-labelledby="workspace-launcher-title" className="workspace-launcher"
      onClick={event => { if (event.target === event.currentTarget) close(); }}>
      <div className="workspace-launcher-panel">
        <div className="flex items-start gap-3 px-4 pt-4">
          <div className="min-w-0 flex-1">
            <h2 id="workspace-launcher-title" className="text-base font-semibold">Octipus launcher</h2>
            {activeWorkspace && <p className="break-words text-xs text-on-surface-variant">
              {activeWorkspace.name} · {activeWorkspace.kind === 'remote' ? `Remote · ${activeWorkspace.hostBadge}` : activeWorkspace.kind === 'shared' ? 'Shared' : 'Personal'}
            </p>}
          </div>
          <button type="button" aria-label="Close launcher" className="rounded-lg p-2 hover:bg-surface-container-high" onClick={close}><X size={18} aria-hidden /></button>
        </div>
        <form className="mx-4 my-3 flex items-center gap-2 rounded-xl border border-outline-variant bg-surface-container-low px-3 focus-within:border-primary"
          onSubmit={event => {
            event.preventDefault();
            if (results[0]) { close(); navigate(results[0].href); }
          }}>
          <Search size={17} className="shrink-0 text-primary" aria-hidden />
          <input ref={search} type="search" aria-label="Search destinations" placeholder="Find a page or setting"
            className="h-11 min-w-0 flex-1 bg-transparent text-base outline-none"
            value={query} onChange={event => setQuery(event.target.value)} />
        </form>
        <div className="workspace-launcher-scroll px-3 pb-3">
          {currentGroup && !query.trim() && <button type="button" onClick={() => selectGroup('')} className={row}>
            <ArrowLeft size={16} aria-hidden />{currentGroup.title}
          </button>}
          {visible ? visible.length ? visible.map(destinationLink)
            : <p role="status" className="px-3 py-5 text-sm text-on-surface-variant">No destinations match.</p> : <>
            {canCreate && <div className="mb-2 flex flex-wrap gap-2 border-b border-outline-variant/50 px-1 pb-3">
              {available({ id: 'new-session', title: 'New session', href: '/chat', space: 'local' }) && (
                <button type="button" className="launcher-action" onClick={() => newItem('/chat')}><Plus size={15} aria-hidden />New session</button>
              )}
              {available({ id: 'add-todo', title: 'Add to-do', href: '/tasks' }) && (
                <button type="button" className="launcher-action" onClick={() => { close(); openQuickAddTodo(); }}><ListTodo size={15} aria-hidden />Add to-do</button>
              )}
              {available({ id: 'new-note', title: 'New note', href: '/notes' }) && (
                <button type="button" className="launcher-action" onClick={() => newItem('/notes')}><NotebookPen size={15} aria-hidden />New note</button>
              )}
            </div>}
            {!!desktop?.hidden.length && <section aria-label="Off-screen panes" className="mb-2 border-b border-outline-variant/50 pb-2">
              <h3 className="px-3 py-1 text-xs text-on-surface-variant">Off screen</h3>
              {desktop.hidden.map(pane => {
                const entry = entries.find(item => item.href === pane.href);
                return entry && <button key={pane.id} type="button" className={row} onClick={() => { close(); desktop.focus(pane.id); }}>
                  {entry.title}
                </button>;
              })}
            </section>}
            {pinned.length > 0 && <div className="mb-2 border-b border-outline-variant/50 pb-2">
              {pinned.map(destinationLink)}
            </div>}
            {groups.map(item => <button type="button" key={item.title} onClick={() => selectGroup(item.title)} className={row}>
              {item.title === 'Settings' && <Settings size={17} aria-hidden />}
              {item.title === 'Administration' && <Shield size={17} aria-hidden />}
              <span className="min-w-0 flex-1">
                <span className="block font-medium">{item.title}</span>
                <span className="block text-xs text-on-surface-variant">{item.description}</span>
              </span>
              <ChevronRight className="shrink-0 text-primary" size={15} aria-hidden />
            </button>)}
          </>}
        </div>
      </div>
    </dialog>
  </>;
}
