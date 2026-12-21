import { ArrowLeft, ChevronRight, Columns2, History, House, ListTodo, MessageSquare, NotebookPen, Pin, PinOff, Plus, Search, Settings, Shield, Sun, X } from 'lucide-react';
import Link from 'next/link';
import { useLocation, useNavigate } from 'react-router-dom';
import { useEffect, useRef, useState, type MouseEvent } from 'react';
import { openQuickAddTodo } from '@/components/todos/quick-add-dialog';
import { useAuth } from '@/lib/auth-context';
import { useModules, usePageOn } from '@/lib/modules';
import { pluginDashboardHref, pluginPageHref, usePluginDashboards, usePluginPages } from '@/lib/plugin-pages';
import { overlayOpen } from '@/lib/shortcut-guard';
import { useWorkspace } from '@/lib/workspace-context';
import { adminDestinations, destinationForLocation, destinationGroups, settingsDestinations, type Destination } from './destinations';
import { useDesktopPanes } from './panes';
import { BackgroundWork } from './background-work';
import { defaultLauncherPreferences, MAX_LAUNCHER_PINS, useLauncherPreferences } from './launcher-preferences';
import './workspace.css';

const row = 'flex min-h-11 w-full items-center gap-3 rounded-xl px-3 py-2 text-left hover:bg-surface-container-high focus-visible:outline-2 focus-visible:outline-primary';

function useDestinationGroups() {
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const pageOn = usePageOn();
  const moduleQuery = useModules();
  const modules = moduleQuery.data;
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

  const catalogReady = !!kind && !moduleQuery.isPending && (kind === 'remote' || !pages.isPending && !dashboards.isPending);
  return { groups, available, catalogReady };
}

const shortcutIcons = new Map([
  ['today', Sun],
  ['sessions', MessageSquare],
  ['todos', ListTodo],
]);

const creationActions = [
  { id: 'new-session', title: 'New session', href: '/chat', aliases: 'start chat conversation', space: 'local', icon: Plus },
  { id: 'add-todo', title: 'Add to-do', href: '/tasks', aliases: 'new create task todo todos', icon: ListTodo },
  { id: 'new-note', title: 'New note', href: '/notes', aliases: 'add create document', icon: NotebookPen },
] as const;

const commonWords = new Set(['a', 'an', 'the', 'to', 'do', 'i', 'me', 'my', 'where', 'what', 'how', 'can', 'from', 'for', 'in']);

function matches(entry: Destination, query: string) {
  const tokenize = (value: string) => value.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  const words = tokenize(`${entry.title} ${entry.aliases ?? ''}`);
  const queryWords = tokenize(query);
  const meaningful = queryWords.filter(word => !commonWords.has(word));
  // Match a literal term when the query consists of common words, e.g. “me”.
  const terms = meaningful.length ? meaningful : queryWords;
  return !!terms.length && terms.every(term => words.some(word => word.startsWith(term)));
}

export function WorkspaceDock() {
  const { activeWorkspace, access } = useWorkspace();
  const { user } = useAuth();
  const desktop = useDesktopPanes();
  const location = useLocation();
  const navigate = useNavigate();
  const { groups, available, catalogReady } = useDestinationGroups();
  const dialog = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState('');
  const [group, setGroup] = useState('');
  const entries = groups.flatMap(item => item.entries);
  const currentGroup = groups.find(item => item.title === group);
  const workspaceKey = user && activeWorkspace
    ? JSON.stringify([user.id, activeWorkspace.kind, activeWorkspace.id])
    : null;
  const preferences = useLauncherPreferences(state =>
    (workspaceKey && state.workspaces[workspaceKey]) || defaultLauncherPreferences);
  const rememberDestination = useLauncherPreferences(state => state.rememberDestination);
  const togglePin = useLauncherPreferences(state => state.togglePin);
  const toggleRecent = useLauncherPreferences(state => state.toggleRecent);
  const pinned = preferences.pins.flatMap(id => entries.find(entry => entry.id === id) ?? []);
  const unavailablePins = catalogReady ? preferences.pins.filter(id => !pinned.some(entry => entry.id === id)) : [];
  const recent = preferences.recent.flatMap(item => {
    const entry = destinationForLocation(entries, item.href);
    const isDuplicate = pinned.some(pin => pin.id === item.id && pin.href === item.href);
    return entry?.id === item.id && !isDuplicate ? [{ ...entry, href: item.href }] : [];
  });
  const href = location.pathname + location.search + location.hash;
  const hereId = destinationForLocation(entries, href)?.id;
  const trackedLocation = useRef<{ workspace: string; href: string; inherited: boolean } | null>(null);
  useEffect(() => {
    if (!workspaceKey) return;
    const previous = trackedLocation.current;
    const inherited = !!previous && previous.href === href && (previous.workspace !== workspaceKey || previous.inherited);
    trackedLocation.current = { workspace: workspaceKey, href, inherited };
    if (hereId && !inherited) rememberDestination(workspaceKey, { id: hereId, href });
  }, [hereId, href, rememberDestination, workspaceKey]);
  const results = query.trim() ? entries.filter(entry => matches(entry, query)) : [];
  const visible = query.trim() ? results : currentGroup?.entries;
  const canCreate = !!activeWorkspace && activeWorkspace.kind !== 'remote' && access.canWrite;
  const actions = canCreate ? creationActions.filter(available) : [];
  const matchingActions = query.trim() ? actions.filter(action => matches(action, query)) : [];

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

  function runCreation(action: typeof creationActions[number]) {
    if (action.id === 'add-todo') {
      close();
      openQuickAddTodo();
    } else newItem(action.href);
  }

  function creationButton(action: typeof creationActions[number]) {
    return <button key={action.id} type="button" className="launcher-action" onClick={() => runCreation(action)}>
      <action.icon size={15} aria-hidden />{action.title}
    </button>;
  }

  function selectGroup(title: string) {
    setGroup(title);
    search.current?.focus();
  }

  function focusOpenPane(entry: Destination) {
    const pane = [...(desktop?.panes ?? []), ...(desktop?.hidden ?? [])].find(item => item.href === entry.href);
    if (!pane) return false;
    desktop?.focus(pane.id);
    return true;
  }

  function openLink(event: MouseEvent<HTMLAnchorElement>, entry: Destination) {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    if (workspaceKey) rememberDestination(workspaceKey, { id: entry.id, href: entry.href });
    if (focusOpenPane(entry)) event.preventDefault();
    close();
  }

  function destinationLink(entry: Destination) {
    const isPinned = preferences.pins.includes(entry.id);
    const full = !isPinned && preferences.pins.length >= MAX_LAUNCHER_PINS;
    const label = `${isPinned ? 'Unpin' : 'Pin'} ${entry.title}`;
    return <div key={entry.id} className="flex items-center gap-1">
      <Link href={entry.href} onClick={event => openLink(event, entry)} className={`${row} min-w-0 flex-1`}>
        <span className="min-w-0 flex-1 truncate">{entry.title}</span><ChevronRight size={16} aria-hidden />
      </Link>
      {desktop?.canOpen(entry.href) && <button type="button" className="launcher-action" title={`Open ${entry.title} beside`}
        aria-label={`Open ${entry.title} beside`} onClick={() => { close(); desktop.open(entry.href); }}>
        <Columns2 size={16} aria-hidden />
      </button>}
      {workspaceKey && <button type="button" className="launcher-action disabled:opacity-40"
        aria-label={label} title={full ? 'Unpin a shortcut before adding another' : label} disabled={full}
        onClick={() => togglePin(workspaceKey, entry.id)}>
        {isPinned ? <PinOff size={16} aria-hidden /> : <Pin size={16} aria-hidden />}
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
      {pinned.slice(0, 3).map(entry => {
        const Icon = shortcutIcons.get(entry.id) ?? Pin;
        return <Link key={entry.id} href={entry.href} onClick={event => openLink(event, entry)} aria-label={entry.title} title={entry.title}
          aria-current={hereId === entry.id ? 'page' : undefined}><Icon size={18} aria-hidden /></Link>;
      })}
      <BackgroundWork />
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
            const first = results[0];
            const action = matchingActions.find(item => item.title.toLowerCase() === query.trim().toLowerCase())
              ?? (!first ? matchingActions[0] : undefined);
            if (action) { runCreation(action); return; }
            if (!first) return;
            close();
            if (workspaceKey) rememberDestination(workspaceKey, { id: first.id, href: first.href });
            if (!focusOpenPane(first)) navigate(first.href);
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
          {visible ? visible.length || matchingActions.length ? <>
            {matchingActions.length > 0 && <div className="flex flex-wrap gap-2 px-1 pb-2">{matchingActions.map(creationButton)}</div>}
            {visible.map(destinationLink)}
          </> : <p role="status" className="px-3 py-5 text-sm text-on-surface-variant">No destinations match.</p> : <>
            {actions.length > 0 && <div className="mb-2 flex flex-wrap gap-2 border-b border-outline-variant/50 px-1 pb-3">
              {actions.map(creationButton)}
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
            {(pinned.length > 0 || unavailablePins.length > 0) && <section aria-label="Pinned destinations" className="mb-2 border-b border-outline-variant/50 pb-2">
              <h3 className="px-3 py-1 text-xs text-on-surface-variant">Pinned</h3>
              {pinned.map(destinationLink)}
              {workspaceKey && unavailablePins.map((id, index) => (
                <div key={id} className="flex items-center justify-between gap-2 rounded-xl px-3 py-1 text-sm text-on-surface-variant">
                  <span>Unavailable shortcut</span>
                  <button type="button" className="launcher-action" aria-label={`Remove unavailable shortcut ${index + 1}`}
                    onClick={() => togglePin(workspaceKey, id)}><PinOff size={16} aria-hidden /></button>
                </div>
              ))}
            </section>}
            {workspaceKey && (recent.length > 0 || !preferences.showRecent) && <section aria-label="Recent destinations" className="mb-2 border-b border-outline-variant/50 pb-2">
              <div className="flex items-center justify-between gap-2 px-3 py-1 text-xs text-on-surface-variant">
                <h3>Recent</h3>
                <button type="button" className="flex items-center gap-1 rounded px-2 py-1.5 hover:bg-surface-container-high"
                  onClick={() => toggleRecent(workspaceKey)}>
                  <History size={13} aria-hidden />{preferences.showRecent ? 'Hide recents' : 'Show recents'}
                </button>
              </div>
              {preferences.showRecent && recent.map(destinationLink)}
            </section>}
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
