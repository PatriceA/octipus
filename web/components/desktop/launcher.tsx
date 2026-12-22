import { ArrowLeft, ChevronRight, CircleHelp, Columns2, History, House, ListTodo, MessageSquare, NotebookPen, Pin, PinOff, Plus, Search, Settings, Shield, Sun, X } from 'lucide-react';
import Link from 'next/link';
import { useLocation, useNavigate } from 'react-router-dom';
import { useEffect, useLayoutEffect, useRef, useState, type MouseEvent } from 'react';
import { useSessionValue } from '@/components/chat/use-session-value';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { openQuickAddTodo } from '@/components/todos/quick-add-dialog';
import { useAuth } from '@/lib/auth-context';
import { useRooms } from '@/lib/rooms';
import { overlayOpen } from '@/lib/shortcut-guard';
import { useWorkspace } from '@/lib/workspace-context';
import { destinationForLocation, type Destination } from './destinations';
import { useDestinationGroups } from './use-destinations';
import { PaneLayoutPicker, useDesktopPanes } from './panes';
import { OPEN_SESSIONS_LAUNCHER } from './launcher-navigation';
import { LauncherSessionBrowser } from './launcher-session-browser';
import { useLauncherSessions } from './launcher-sessions';
import { BackgroundWork } from './background-work';
import { defaultLauncherPreferences, MAX_LAUNCHER_PINS, useLauncherPreferences } from './launcher-preferences';
import { windowLocation } from './window-pages';
import './workspace.css';

const row = 'flex min-h-11 w-full items-center gap-3 rounded-xl px-3 py-2 text-left hover:bg-surface-container-high focus-visible:outline-2 focus-visible:outline-primary';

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

const SESSION_GROUP = 'sessions';
const newSessionHref = '/chat?new=1';
const sessionHref = (id: string) => `/chat?session=${encodeURIComponent(id)}`;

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
  const catalog = useDestinationGroups();
  const { available, catalogReady } = catalog;
  const groups = catalog.groups.map(group => ({ ...group, entries: group.entries.filter(entry => !entry.contextOnly) }))
    .filter(group => group.entries.length);
  const dialog = useRef<HTMLDialogElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [query, setQuery] = useState('');
  const [group, setGroup] = useState('');
  const [launcherOpen, setLauncherOpen] = useState(false);
  const entries = groups.flatMap(item => item.entries);
  const sessionEntry = entries.find(entry => entry.id === 'sessions');
  const workspaceId = activeWorkspace?.id ?? null;
  const sessionQuery = useLauncherSessions(workspaceId, launcherOpen && !!sessionEntry);
  const companion = useCompanionChat();
  const companionSessionId = activeWorkspace?.kind === 'personal' ? companion.data?.supervisorSessionId : null;
  const sessions = (sessionQuery.data?.sessions ?? []).filter(session => session.id !== companionSessionId);
  const [, setPendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const showSessionBrowser = launcherOpen && group === SESSION_GROUP && !!sessionEntry && workspaceId !== null;
  const roomSpaceId = activeWorkspace?.kind === 'shared' && entries.some(entry => entry.id === 'rooms') ? activeWorkspace.id : null;
  const rooms = useRooms(roomSpaceId);
  const unreadRooms = (rooms.data ?? []).reduce((count, room) => count + (room.muted ? 0 : room.unreadCount), 0);
  const roomDescription = unreadRooms > 0 ? `${unreadRooms} unread room messages` : undefined;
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
    if (companionSessionId && windowLocation(item.href)?.identity === sessionHref(companionSessionId)) return [];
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
    const companionChat = companionSessionId && windowLocation(href)?.identity === sessionHref(companionSessionId);
    if (hereId && !inherited && !companionChat) rememberDestination(workspaceKey, { id: hereId, href });
  }, [companionSessionId, hereId, href, rememberDestination, workspaceKey]);
  const results = query.trim() ? entries.filter(entry => matches(entry, query)) : [];
  const visible = query.trim() ? results : currentGroup?.entries;
  const canCreate = !!activeWorkspace && activeWorkspace.kind !== 'remote' && access.canWrite;
  const actions = canCreate ? creationActions.filter(available) : [];
  const matchingActions = query.trim() ? actions.filter(action => matches(action, query)) : [];
  const matchingSessions = query.trim() ? sessions.filter(session =>
    matches({ id: session.id, href: '', title: session.title, aliases: session.projectName }, query)) : [];
  const paneSession = [...(desktop?.panes ?? []), ...(desktop?.hidden ?? [])].find(pane => pane.id === desktop?.selected);
  const activeSessionId = windowLocation(paneSession?.href ?? href)?.url.searchParams.get('session') ?? null;

  function close() {
    dialog.current?.close();
  }

  function show(initialGroup = '') {
    setQuery('');
    setGroup(initialGroup);
    if (!dialog.current?.open) dialog.current?.showModal();
    setLauncherOpen(true);
    if (!initialGroup) search.current?.focus();
  }

  useLayoutEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (event.defaultPrevented || event.repeat || (!event.ctrlKey && !event.metaKey) || event.altKey || event.shiftKey || event.key.toLowerCase() !== 'k') return;
      if (dialog.current?.open || overlayOpen()) return;
      event.preventDefault();
      show();
    }
    const openSessions = () => show(SESSION_GROUP);
    document.addEventListener('keydown', onKey);
    window.addEventListener(OPEN_SESSIONS_LAUNCHER, openSessions);
    return () => {
      document.removeEventListener('keydown', onKey);
      window.removeEventListener(OPEN_SESSIONS_LAUNCHER, openSessions);
    };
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
    } else if (action.id === 'new-session') {
      openSession(newSessionHref);
    } else newItem(action.href);
  }

  function creationButton(action: typeof creationActions[number]) {
    return <button key={action.id} type="button" className="launcher-action" onClick={() => runCreation(action)}>
      <action.icon size={15} aria-hidden />{action.title}
    </button>;
  }

  function selectGroup(title: string) {
    setGroup(title);
    queueMicrotask(() => search.current?.focus());
  }

  function openSession(next: string) {
    close();
    const companionChat = companionSessionId && windowLocation(next)?.identity === sessionHref(companionSessionId);
    if (workspaceKey && sessionEntry && next !== newSessionHref && !companionChat) rememberDestination(workspaceKey, { id: sessionEntry.id, href: next });
    if (desktop) desktop.openSession(next);
    else navigate(next);
  }

  function sessionDeleted(id: string) {
    setPendingDraft(current => current === id ? null : current);
    const target = sessionHref(id);
    for (const pane of [...(desktop?.panes ?? []), ...(desktop?.hidden ?? [])]) {
      if (windowLocation(pane.href)?.identity === target) desktop?.close(pane.id);
    }
    if (windowLocation(href)?.identity === target) navigate('/');
  }

  function focusOpenPane(entry: Destination) {
    const identity = windowLocation(entry.href)?.identity;
    const pane = [...(desktop?.panes ?? []), ...(desktop?.hidden ?? [])].find(item =>
      item.href === entry.href || !entry.href.includes('?') && !!identity && windowLocation(item.href)?.identity === identity);
    if (!pane) return false;
    desktop?.focus(pane.id);
    return true;
  }

  function openDestination(entry: Destination) {
    if (focusOpenPane(entry)) return true;
    if (desktop?.layout !== 'floating' || desktop.capacity <= 1) return false;
    if (desktop.openCurrent(entry.href)) return true;
    if (!desktop.canOpen(entry.href)) return false;
    desktop.open(entry.href);
    return true;
  }

  function openLink(event: MouseEvent<HTMLAnchorElement>, entry: Destination) {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    if (entry.id === 'sessions') {
      event.preventDefault();
      if (entry.href === '/chat') show(SESSION_GROUP);
      else openSession(entry.href);
      return;
    }
    if (workspaceKey) rememberDestination(workspaceKey, { id: entry.id, href: entry.href });
    if (openDestination(entry)) event.preventDefault();
    close();
  }

  function destinationLink(entry: Destination) {
    const isPinned = preferences.pins.includes(entry.id);
    const full = !isPinned && preferences.pins.length >= MAX_LAUNCHER_PINS;
    const label = `${isPinned ? 'Unpin' : 'Pin'} ${entry.title}`;
    return <div key={entry.id} className="flex items-center gap-1">
      <Link href={entry.href} onClick={event => openLink(event, entry)} className={`${row} min-w-0 flex-1`}
        aria-description={entry.id === 'rooms' ? roomDescription : undefined}>
        <span className="min-w-0 flex-1 truncate">{entry.title}</span>
        {entry.id === 'rooms' && unreadRooms > 0 && <span aria-hidden data-testid="nav-unread-rooms"
          className="rounded-full bg-primary px-2 py-0.5 text-xs font-medium text-on-primary">{unreadRooms}</span>}
        <ChevronRight size={16} aria-hidden />
      </Link>
      {entry.href !== '/chat' && desktop?.canOpen(entry.href) && <button type="button" className="launcher-action" title={`Open ${entry.title} beside`}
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
      <button type="button" className="workspace-launch-button" onClick={() => show()} aria-label="Open Octipus launcher"
        aria-haspopup="dialog" aria-keyshortcuts="Control+k Meta+k" title="Octipus launcher">
        <img src="/companion-mark.svg" width="32" height="32" alt="" />
      </button>
      <Link href="/" aria-label="Desktop" title="Desktop" aria-current={location.pathname === '/' ? 'page' : undefined}><House size={18} aria-hidden /></Link>
      {pinned.slice(0, 3).map(entry => {
        const Icon = shortcutIcons.get(entry.id) ?? Pin;
        return <Link key={entry.id} href={entry.href} onClick={event => openLink(event, entry)} aria-label={entry.title} title={entry.title}
          aria-description={entry.id === 'rooms' ? roomDescription : undefined}
          aria-current={hereId === entry.id ? 'page' : undefined} className="relative">
          <Icon size={18} aria-hidden />
          {entry.id === 'rooms' && unreadRooms > 0 && <span aria-hidden
            className="absolute right-0 top-0 rounded-full bg-primary px-1 text-[10px] font-medium text-on-primary">{unreadRooms > 99 ? '99+' : unreadRooms}</span>}
        </Link>;
      })}
      <BackgroundWork />
      {desktop && <PaneLayoutPicker />}
    </nav>

    <dialog ref={dialog} aria-labelledby="workspace-launcher-title" className="workspace-launcher"
      onClose={() => {
        if (!dialog.current?.open) setLauncherOpen(false);
      }}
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
        {!showSessionBrowser && <form className="mx-4 my-3 flex items-center gap-2 rounded-xl border border-outline-variant bg-surface-container-low px-3 focus-within:border-primary"
          onSubmit={event => {
            event.preventDefault();
            const first = results[0];
            const matchedSession = matchingSessions[0];
            const action = matchingActions.find(item => item.title.toLowerCase() === query.trim().toLowerCase())
              ?? (!first && !matchedSession ? matchingActions[0] : undefined);
            if (action) { runCreation(action); return; }
            if (matchedSession && (!first || matchedSession.title.toLowerCase() === query.trim().toLowerCase())) {
              openSession(sessionHref(matchedSession.id));
              return;
            }
            if (!first) return;
            if (first.id === 'sessions') { selectGroup(SESSION_GROUP); return; }
            close();
            if (workspaceKey) rememberDestination(workspaceKey, { id: first.id, href: first.href });
            if (!openDestination(first)) navigate(first.href);
          }}>
          <Search size={17} className="shrink-0 text-primary" aria-hidden />
          <input ref={search} type="search" aria-label="Search destinations" placeholder="Find a page or setting"
            className="h-11 min-w-0 flex-1 bg-transparent text-base outline-none"
            value={query} onChange={event => setQuery(event.target.value)} />
        </form>}
        <div className="workspace-launcher-scroll px-3 pb-3">
          {showSessionBrowser ? <>
            <button type="button" onClick={() => selectGroup('')} className={row}><ArrowLeft size={16} aria-hidden />Back to launcher</button>
            {sessionQuery.isPending ? <p role="status" className="px-3 py-5 text-sm text-on-surface-variant">Loading sessions…</p>
              : sessionQuery.isError ? <p role="alert" className="px-3 py-5 text-sm text-on-surface-variant">Could not load sessions. <button type="button" className="underline" onClick={() => void sessionQuery.refetch()}>Try again</button></p>
              : <LauncherSessionBrowser key={workspaceId} workspaceId={workspaceId} personal={activeWorkspace?.kind === 'personal'}
                  sessions={sessions} retentionDays={sessionQuery.data?.retentionDays} canWrite={canCreate} activeSessionId={activeSessionId}
                  onSelect={id => openSession(sessionHref(id))} onCreate={() => openSession(newSessionHref)}
                  onDeleted={sessionDeleted} />}
          </> : <>
          {currentGroup && !query.trim() && <button type="button" onClick={() => selectGroup('')} className={row}>
            <ArrowLeft size={16} aria-hidden />{currentGroup.title}
          </button>}
          {visible ? visible.length || matchingActions.length || matchingSessions.length ? <>
            {matchingActions.length > 0 && <div className="flex flex-wrap gap-2 px-1 pb-2">{matchingActions.map(creationButton)}</div>}
            {visible.map(destinationLink)}
            {matchingSessions.length > 0 && <section aria-label="Matching sessions" className="mt-2 border-t border-outline-variant/50">
              {matchingSessions.map(session => <button key={session.id} type="button" className={row} onClick={() => openSession(sessionHref(session.id))}>
                <MessageSquare size={16} aria-hidden />
                <span className="min-w-0 flex-1 truncate">{session.title}</span>
                <span className="shrink-0 text-xs text-on-surface-variant">Session</span>
              </button>)}
            </section>}
          </> : <p role="status" className="px-3 py-5 text-sm text-on-surface-variant">No destinations match.</p> : <>
            {(sessionEntry || actions.length > 0) && <div className="mb-2 flex flex-wrap gap-2 border-b border-outline-variant/50 px-1 pb-3">
              {sessionEntry && <button type="button" className="launcher-action" onClick={() => selectGroup(SESSION_GROUP)}>
                <MessageSquare size={15} aria-hidden />Browse sessions
              </button>}
              {actions.map(creationButton)}
            </div>}
            {!!desktop?.hidden.length && <section aria-label="Off-screen panes" className="mb-2 border-b border-outline-variant/50 pb-2">
              <h3 className="px-3 py-1 text-xs text-on-surface-variant">Off screen</h3>
              {desktop.hidden.map(pane => <button key={pane.id} type="button" className={row} onClick={() => { close(); desktop.focus(pane.id); }}>
                {desktop.title(pane.href)}
              </button>)}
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
          </>}
        </div>
        <div className="shrink-0 border-t border-outline-variant px-4 py-2">
          <Link href="/onboarding" onClick={close} className="inline-flex min-h-9 items-center gap-2 rounded-lg px-2 text-sm text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface">
            <CircleHelp size={16} aria-hidden />Getting started
          </Link>
        </div>
      </div>
    </dialog>
  </>;
}
