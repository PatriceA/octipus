import { ArrowLeft, Blocks, Briefcase, CalendarDays, ChevronRight, CircleHelp, Columns2, Cpu, Ellipsis, Grid2X2, History, House, Layers, ListTodo, Mail, MessageSquare, NotebookPen, PanelsTopLeft, Pin, PinOff, Plug, Plus, Search, Settings, Shield, Sparkles, Sun, UserRound, Workflow, X } from 'lucide-react';
import Link from 'next/link';
import { useLocation, useNavigate } from 'react-router-dom';
import { useEffect, useLayoutEffect, useRef, useState, type MouseEvent } from 'react';
import { useSessionValue } from '@/components/chat/use-session-value';
import { desktopSettingsGroups } from '@/components/settings/settings-map';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useHomeView } from '@/hooks/useHomeView';
import { openQuickAddTodo } from '@/components/todos/quick-add-dialog';
import { useAuth } from '@/lib/auth-context';
import { useRooms } from '@/lib/rooms';
import { overlayOpen } from '@/lib/shortcut-guard';
import { useWorkspace } from '@/lib/workspace-context';
import { useLinkOnItsWay } from '@/lib/link-on-its-way';
import { destinationForLocation, type Destination } from './destinations';
import { useDestinationGroups } from './use-destinations';
import { PaneLayoutPicker, useDesktopPanes } from './panes';
import { OPEN_SESSIONS_LAUNCHER } from './launcher-navigation';
import { LauncherSessionBrowser } from './launcher-session-browser';
import { useLauncherSessions } from './launcher-sessions';
import { BackgroundWork } from './background-work';
import { PaneControl } from './pane-control';
import { defaultLauncherPreferences, MAX_LAUNCHER_PINS, useLauncherPreferences } from './launcher-preferences';
import { windowLocation } from './window-pages';
import './launcher.css';

const row = 'launcher-row';
const destinationIcons = { today: Sun, sessions: MessageSquare, todos: ListTodo, notes: NotebookPen, settings: Settings };
const groupIcons: Record<string, typeof Settings> = {
  'Daily work': CalendarDays, 'Messages & calendar': Mail, Library: NotebookPen,
  'Agents & automation': Workflow, Business: Layers, Apps: Blocks, Settings,
  Administration: Shield, Personal: UserRound, Companion: Sparkles, Models: Cpu,
  Connections: Plug, Access: Shield, 'Usage & features': History,
};

const creationActions = [
  { id: 'new-session', title: 'New session', href: '/chat', aliases: 'start chat conversation', space: 'local', icon: Plus },
  { id: 'add-todo', title: 'Add to-do', href: '/tasks', aliases: 'new create task todo todos', icon: ListTodo },
  { id: 'new-note', title: 'New note', href: '/notes', aliases: 'add create document', icon: NotebookPen },
] as const;

const SESSION_GROUP = 'sessions';
const BROWSE_GROUP = 'browse';
const WINDOWS_GROUP = 'windows';
const SHORTCUTS_GROUP = 'shortcuts';
const SETTINGS_GROUP = 'Settings';
const ADMIN_GROUP = 'Administration';
const newSessionHref = '/chat?new=1';
const sessionHref = (id: string, messageId?: string) => `/chat?session=${encodeURIComponent(id)}${messageId ? `&message=${encodeURIComponent(messageId)}` : ''}`;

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
  const { activeWorkspace, access, workspaces, spaces, remoteSpaces, switchWorkspace, disabled } = useWorkspace();
  const homeLabel = useHomeView().startsHere ? 'Project home' : 'Desktop';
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
  const scroll = useRef<HTMLDivElement>(null);
  const backButton = useRef<HTMLButtonElement>(null);
  const [query, setQuery] = useState('');
  const [group, setGroup] = useState('');
  const [adding, setAdding] = useState(false);
  const [rowActions, setRowActions] = useState<string | null>(null);
  const [launcherOpen, setLauncherOpen] = useState(false);
  const entries = groups.flatMap(item => item.entries);
  const sessionEntry = entries.find(entry => entry.id === 'sessions');
  const workspaceId = activeWorkspace?.id ?? null;
  const sessionQuery = useLauncherSessions(workspaceId, launcherOpen && !!sessionEntry);
  const companion = useCompanionChat();
  const companionSessionId = activeWorkspace?.kind === 'personal' ? companion.data?.supervisorSessionId : null;
  const sessions = sessionEntry ? (sessionQuery.data?.sessions ?? []).filter(session => session.id !== companionSessionId) : [];
  const [, setPendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const showSessionBrowser = launcherOpen && group === SESSION_GROUP && !!sessionEntry && workspaceId !== null;
  const roomSpaceId = activeWorkspace?.kind === 'shared' && entries.some(entry => entry.id === 'rooms') ? activeWorkspace.id : null;
  const rooms = useRooms(roomSpaceId);
  const unreadRooms = (rooms.data ?? []).reduce((count, room) => count + (room.muted ? 0 : room.unreadCount), 0);
  const roomDescription = unreadRooms > 0 ? `${unreadRooms} unread room messages` : undefined;
  const allowedInMode = (entry: Destination) => !adding || entry.id === 'sessions' && entry.href === '/chat'
    || desktop?.canOpen(entry.href) || desktop?.canPlace(entry.href);
  const currentGroup = groups.find(item => item.title === group);
  const settings = groups.find(item => item.title === SETTINGS_GROUP);
  const administration = groups.find(item => item.title === ADMIN_GROUP);
  const settingSection = desktopSettingsGroups.find(item => group === `settings:${item.id}`);
  const browseGroups = groups.filter(item => item !== settings && item !== administration && item.entries.some(allowedInMode));
  const windowCount = desktop ? desktop.panes.length + desktop.hidden.length + Number(location.pathname !== '/' || !!location.search) : 0;
  const workspaceKey = user && activeWorkspace
    ? JSON.stringify([user.id, activeWorkspace.kind, activeWorkspace.id])
    : null;
  const preferences = useLauncherPreferences(state =>
    (workspaceKey && state.workspaces[workspaceKey]) || defaultLauncherPreferences);
  const rememberDestination = useLauncherPreferences(state => state.rememberDestination);
  const togglePin = useLauncherPreferences(state => state.togglePin);
  const toggleRecent = useLauncherPreferences(state => state.toggleRecent);
  const pinned = preferences.pins.flatMap(id => entries.find(entry => entry.id === id) ?? []);
  const homePins = pinned.filter(entry => entry.id !== 'sessions' && allowedInMode(entry));
  const unavailablePins = catalogReady ? preferences.pins.filter(id => !pinned.some(entry => entry.id === id)) : [];
  const recent = preferences.recent.flatMap(item => {
    if (companionSessionId && windowLocation(item.href)?.identity === sessionHref(companionSessionId)) return [];
    const entry = destinationForLocation(entries, item.href);
    const isDuplicate = pinned.some(pin => pin.id === item.id && pin.href === item.href);
    if (entry?.id !== item.id || isDuplicate) return [];
    const destination = { ...entry, href: item.href };
    return allowedInMode(destination) ? [destination] : [];
  });
  const href = location.pathname + location.search + location.hash;
  const hereId = destinationForLocation(entries, href)?.id;
  const onItsWay = useLinkOnItsWay(state => state.waiting);
  const trackedLocation = useRef<{ workspace: string; href: string; inherited: boolean } | null>(null);
  useEffect(() => {
    // Read now: the gate may have stopped this address after the last render.
    if (!workspaceKey || onItsWay || useLinkOnItsWay.getState().waiting) return;
    const previous = trackedLocation.current;
    const inherited = !!previous && previous.href === href && (previous.workspace !== workspaceKey || previous.inherited);
    trackedLocation.current = { workspace: workspaceKey, href, inherited };
    const companionChat = companionSessionId && windowLocation(href)?.identity === sessionHref(companionSessionId);
    if (hereId && !inherited && !companionChat) rememberDestination(workspaceKey, { id: hereId, href });
  }, [companionSessionId, hereId, href, onItsWay, rememberDestination, workspaceKey]);
  const results = query.trim() ? entries.filter(entry => allowedInMode(entry) && matches(entry, query)) : [];
  const visible = query.trim() ? results : settingSection
    ? settings?.entries.filter(entry => entry.section === settingSection.name && allowedInMode(entry))
    : group !== SETTINGS_GROUP ? currentGroup?.entries.filter(allowedInMode) : undefined;
  const canCreate = !!activeWorkspace && activeWorkspace.kind !== 'remote' && access.canWrite;
  const actions = canCreate ? creationActions.filter(action => (!adding || action.id === 'new-session') && available(action)) : [];
  const matchingActions = query.trim() ? actions.filter(action => matches(action, query)) : [];
  const matchingSessions = query.trim() ? sessions.filter(session =>
    matches({ id: session.id, href: '', title: session.title, aliases: session.projectName }, query)) : [];
  // Adding a window stays in this workspace.
  const matchingWorkspaces = query.trim() && !adding && !disabled
    ? [...workspaces, ...spaces, ...remoteSpaces.map(space => ({ id: space.id, name: space.spaceName }))]
      .filter(item => item.id !== workspaceId && matches({ id: item.id, href: '', title: item.name, aliases: 'workspace project space' }, query)) : [];
  const paneSession = [...(desktop?.panes ?? []), ...(desktop?.hidden ?? [])].find(pane => pane.id === desktop?.selected);
  const activeSessionId = windowLocation(paneSession?.href ?? href)?.url.searchParams.get('session') ?? null;
  const backGroup = settingSection ? SETTINGS_GROUP : currentGroup && group !== ADMIN_GROUP && group !== SETTINGS_GROUP ? BROWSE_GROUP : '';
  const browseTitle = settingSection?.name ?? currentGroup?.title ?? {
    [SESSION_GROUP]: 'Sessions', [BROWSE_GROUP]: 'Browse all', [WINDOWS_GROUP]: 'Windows', [SHORTCUTS_GROUP]: 'Pinned shortcuts',
  }[group];
  const priorView = useRef(new Map<string, { scrollTop: number; focus: string | null }>());
  const returnFocus = useRef(false);

  function close() {
    dialog.current?.close();
  }

  function show(initialGroup = '', addWindow = false) {
    priorView.current.clear();
    returnFocus.current = false;
    setAdding(addWindow);
    setQuery('');
    setGroup(initialGroup);
    setRowActions(null);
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
    setQuery('');
    setRowActions(null);
    setGroup(title);
  }

  function rememberView(event: MouseEvent<HTMLDialogElement>) {
    if (!(event.target instanceof Element)) return;
    const trigger = event.target.closest<HTMLElement>('[data-launcher-group]');
    if (trigger) priorView.current.set(group, {
      scrollTop: scroll.current?.scrollTop ?? 0,
      focus: trigger.dataset.launcherGroup ?? null,
    });
  }

  useLayoutEffect(() => {
    if (!launcherOpen) return;
    const restored = returnFocus.current ? priorView.current.get(group) : undefined;
    returnFocus.current = false;
    if (scroll.current) scroll.current.scrollTop = restored?.scrollTop ?? 0;
    const focus = [...(dialog.current?.querySelectorAll<HTMLButtonElement>('[data-launcher-group]') ?? [])]
      .find(button => button.dataset.launcherGroup === restored?.focus);
    (focus ?? search.current ?? backButton.current)?.focus({ preventScroll: true });
  }, [group, launcherOpen]);

  /** `entry`: what the recent list keeps of it. */
  function openSession(next: string, entry = next) {
    close();
    const companionChat = companionSessionId && windowLocation(next)?.identity === sessionHref(companionSessionId);
    const onOpen = () => {
      if (sessionEntry && next !== newSessionHref && !companionChat) remember({ ...sessionEntry, href: entry });
    };
    if (adding && desktop?.canPlace(next)) desktop.place(next, onOpen);
    else if (desktop) desktop.openSession(next, onOpen);
    else {
      onOpen();
      navigate(next);
    }
  }

  function openWorkspace(id: string) {
    close();
    switchWorkspace(id);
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

  function remember(entry: Destination) {
    if (workspaceKey) rememberDestination(workspaceKey, { id: entry.id, href: entry.href });
  }

  function openDestination(entry: Destination) {
    const onOpen = () => remember(entry);
    if (adding && desktop?.canPlace(entry.href)) {
      desktop.place(entry.href, onOpen);
      return true;
    }
    if (focusOpenPane(entry)) {
      onOpen();
      return true;
    }
    if (adding && desktop?.canOpen(entry.href)) {
      desktop.open(entry.href, onOpen);
      return true;
    }
    if (desktop?.layout !== 'floating' || desktop.capacity <= 1) return false;
    if (desktop.openCurrent(entry.href)) {
      onOpen();
      return true;
    }
    if (!desktop.canOpen(entry.href)) return false;
    desktop.open(entry.href, onOpen);
    return true;
  }

  function openLink(event: MouseEvent<HTMLAnchorElement>, entry: Destination) {
    if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    if (entry.id === 'sessions') {
      event.preventDefault();
      if (entry.href === '/chat') selectGroup(SESSION_GROUP);
      else openSession(entry.href);
      return;
    }
    if (openDestination(entry)) event.preventDefault();
    else remember(entry);
    close();
  }

  function groupButton(title: string, value: string, Icon: typeof Settings, label?: string) {
    return <button key={value} type="button" className={row} data-launcher-group={value}
      aria-label={label} onClick={() => selectGroup(value)}>
      <Icon className="launcher-symbol" size={17} aria-hidden />
      <span className="min-w-0 flex-1 truncate">{title}</span>
      <ChevronRight className="launcher-chevron" size={15} aria-hidden />
    </button>;
  }

  function placeDestination(entry: Destination) {
    close();
    desktop?.place(entry.href, () => remember(entry));
  }

  function destinationLink(entry: Destination) {
    const isPinned = preferences.pins.includes(entry.id);
    const full = !isPinned && preferences.pins.length >= MAX_LAUNCHER_PINS;
    const label = `${isPinned ? 'Unpin' : 'Pin'} ${entry.title}`;
    const Icon = destinationIcons[entry.id as keyof typeof destinationIcons] ?? (entry.section ? groupIcons[entry.section] : undefined);
    const canSplit = !adding && entry.href !== '/chat' && desktop && desktop.capacity > 1 && desktop.canOpen(entry.href);
    const canPlace = entry.href !== '/chat' && desktop?.canPlace(entry.href);
    const expanded = rowActions === entry.href;
    return <div key={entry.id} className="launcher-destination">
      <Link href={entry.href} onClick={event => openLink(event, entry)} className={`${row} min-w-0 flex-1`}
        aria-description={entry.id === 'rooms' ? roomDescription : entry.section}>
        {Icon && <Icon size={17} className="launcher-symbol" aria-hidden />}
        <span className="min-w-0 flex-1 truncate">{entry.title}</span>
        {entry.id === 'rooms' && unreadRooms > 0 && <span aria-hidden data-testid="nav-unread-rooms"
          className="rounded-full bg-primary px-2 py-0.5 text-xs font-medium text-on-primary">{unreadRooms}</span>}
      </Link>
      {canSplit && <PaneControl className="launcher-icon"
        aria-label={`Open ${entry.title} beside`} onClick={() => { close(); desktop?.open(entry.href, () => remember(entry)); }}>
        <Columns2 size={16} aria-hidden />
      </PaneControl>}
      {(workspaceKey || canPlace) && <PaneControl className="launcher-icon" aria-label={`More actions for ${entry.title}`}
        aria-expanded={expanded} onClick={() => setRowActions(expanded ? null : entry.href)}>
        <Ellipsis size={17} aria-hidden />
      </PaneControl>}
      {expanded && <div className="launcher-row-actions">
        {canPlace && <button type="button" className="launcher-action" onClick={() => placeDestination(entry)}>
          <PanelsTopLeft size={15} aria-hidden />Place…
        </button>}
        {workspaceKey && <button type="button" className="launcher-action disabled:opacity-40"
          aria-label={label} title={full ? 'Unpin a shortcut before adding another' : label} disabled={full}
          onClick={() => togglePin(workspaceKey, entry.id)}>
          {isPinned ? <PinOff size={15} aria-hidden /> : <Pin size={15} aria-hidden />}{isPinned ? 'Unpin' : 'Pin'}
        </button>}
      </div>}
    </div>;
  }

  function windowRows(panes: NonNullable<typeof desktop>['panes']) {
    return panes.map(pane => <button key={pane.id} type="button" className={row} onClick={event => {
      event.currentTarget.closest('dialog')?.close();
      desktop?.focus(pane.id);
    }}>
      <PanelsTopLeft size={16} className="launcher-symbol" aria-hidden />
      <span className="min-w-0 flex-1 truncate">{desktop?.title(pane.href)}</span>
    </button>);
  }

  function unavailableRows() {
    return workspaceKey && unavailablePins.map((id, index) => (
      <div key={id} className="launcher-destination px-2 text-on-surface-variant">
        <span className="min-w-0 flex-1">Unavailable shortcut</span>
        <PaneControl className="launcher-icon" aria-label={`Remove unavailable shortcut ${index + 1}`}
          onClick={() => togglePin(workspaceKey, id)}><PinOff size={16} aria-hidden /></PaneControl>
      </div>
    ));
  }

  return <>
    <nav aria-label="Workspace dock" className="workspace-dock">
      <PaneControl className="workspace-launch-button" onClick={() => show()} aria-label="Open Octipus launcher"
        aria-haspopup="dialog" aria-keyshortcuts="Control+k Meta+k" tooltip="Octipus launcher · Ctrl K">
        <img src="/companion-mark.svg" width="32" height="32" alt="" />
      </PaneControl>
      <span className="workspace-dock-divider" aria-hidden />
      <Link href="/" aria-label={homeLabel} title={homeLabel} aria-current={location.pathname === '/' ? 'page' : undefined}><House size={18} aria-hidden /></Link>
      <PaneControl onClick={() => show('', true)} aria-label="Add a window" aria-haspopup="dialog"><Plus size={19} aria-hidden /></PaneControl>
      {sessionEntry && <Link href={sessionEntry.href} onClick={event => {
        if (event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
        event.preventDefault();
        show(SESSION_GROUP);
      }} aria-label="Sessions" title="Sessions" aria-haspopup="dialog"><MessageSquare size={18} aria-hidden /></Link>}
      {!!unreadRooms && <PaneControl className="relative" onClick={() => {
        const entry = entries.find(item => item.id === 'rooms');
        if (entry && !openDestination(entry)) navigate(entry.href);
      }} aria-label={roomDescription ?? 'Room messages'}>
        <Mail size={18} aria-hidden />
        <span aria-hidden className="workspace-run-badge">{unreadRooms > 99 ? '99+' : unreadRooms}</span>
      </PaneControl>}
      <BackgroundWork />
      {desktop && <PaneLayoutPicker />}
      {desktop && <PaneControl className="workspace-window-switcher" onClick={() => show(WINDOWS_GROUP)} aria-label={`${windowCount} · Open windows`} tooltip="Open windows"
        aria-haspopup="dialog"><Layers size={18} aria-hidden />
        <span aria-hidden>{windowCount}</span>
      </PaneControl>}
    </nav>

    <dialog ref={dialog} aria-labelledby="workspace-launcher-title" className="workspace-launcher" onClickCapture={rememberView}
      onClose={() => {
        if (!dialog.current?.open) {
          setLauncherOpen(false);
          setAdding(false);
        }
      }}
      onClick={event => { if (event.target === event.currentTarget) close(); }}>
      <div className="workspace-launcher-panel">
        <h2 id="workspace-launcher-title" className="sr-only">Octipus launcher</h2>
        <div className="launcher-top">
          <div className="launcher-heading">
            {!!group && <PaneControl ref={backButton} className="launcher-icon" aria-label="Back to launcher"
              tooltip={backGroup ? `Back to ${backGroup === BROWSE_GROUP ? 'Browse all' : backGroup}` : 'Back to launcher'}
              onClick={() => { returnFocus.current = true; selectGroup(backGroup); }}>
              <ArrowLeft size={17} aria-hidden />
            </PaneControl>}
            <div className="min-w-0 flex-1">
              {browseTitle || adding ? <p className="truncate font-semibold">{browseTitle ?? 'Add a window'}</p> : null}
              {activeWorkspace && <p className={browseTitle || adding ? 'truncate text-xs text-on-surface-variant' : 'truncate font-semibold'}>
                {activeWorkspace.name} · {activeWorkspace.kind === 'remote' ? `Remote · ${activeWorkspace.hostBadge}` : activeWorkspace.kind === 'shared' ? 'Shared' : 'Personal'}
              </p>}
              {!activeWorkspace && !browseTitle && !adding && <p className="font-semibold">Octipus</p>}
            </div>
            <PaneControl className="launcher-icon" aria-label="Close launcher" onClick={close}><X size={17} aria-hidden /></PaneControl>
          </div>
          {!showSessionBrowser && group !== WINDOWS_GROUP && <form className="launcher-search"
            onSubmit={event => {
              event.preventDefault();
              const first = results[0];
              const matchedSession = matchingSessions[0];
              const typed = query.trim().toLowerCase();
              const workspace = matchingWorkspaces.find(item => item.name.toLowerCase() === typed)
                ?? (!first && !matchedSession && !matchingActions.length ? matchingWorkspaces[0] : undefined);
              const action = matchingActions.find(item => item.title.toLowerCase() === typed)
                ?? (!first && !matchedSession && !workspace ? matchingActions[0] : undefined);
              if (action) { runCreation(action); return; }
              if (workspace && first?.title.toLowerCase() !== typed && matchedSession?.title.toLowerCase() !== typed) {
                openWorkspace(workspace.id);
                return;
              }
              if (matchedSession && (!first || matchedSession.title.toLowerCase() === typed)) {
                openSession(sessionHref(matchedSession.id));
                return;
              }
              if (!first) return;
              if (first.id === 'sessions') { selectGroup(SESSION_GROUP); return; }
              close();
              if (!openDestination(first)) {
                remember(first);
                navigate(first.href);
              }
            }}>
            <Search size={16} className="shrink-0 text-on-surface-variant" aria-hidden />
            <input ref={search} type="search" aria-label="Search destinations" placeholder="Search pages, settings and work…"
              value={query} onChange={event => {
                setQuery(event.target.value);
                setRowActions(null);
                if (scroll.current) scroll.current.scrollTop = 0;
              }} />
          </form>}
          {!group && !query.trim() && actions.length > 0 && <div className="launcher-quick-actions">
            {actions.map(creationButton)}
          </div>}
        </div>
        <div ref={scroll} className="workspace-launcher-scroll" data-sessions={showSessionBrowser || undefined}>
          {showSessionBrowser ? (
            sessionQuery.isPending ? <p role="status" className="launcher-empty">Loading sessions…</p>
              : sessionQuery.isError ? <p role="alert" className="launcher-empty">Could not load sessions. <button type="button" className="underline" onClick={() => void sessionQuery.refetch()}>Try again</button></p>
              : <LauncherSessionBrowser key={workspaceId} workspaceId={workspaceId} personal={activeWorkspace?.kind === 'personal'}
                  sessions={sessions} retentionDays={sessionQuery.data?.retentionDays} canWrite={canCreate} activeSessionId={activeSessionId}
                  onSelect={(id, messageId) => openSession(sessionHref(id, messageId), sessionHref(id))} onCreate={() => openSession(newSessionHref)}
                  onDeleted={sessionDeleted} />
          ) : visible ? (
            visible.length || matchingActions.length || matchingSessions.length || matchingWorkspaces.length ? <>
              {matchingActions.length > 0 && <div className="launcher-quick-actions pb-2">{matchingActions.map(creationButton)}</div>}
              {visible.map(destinationLink)}
              {matchingWorkspaces.length > 0 && <section aria-label="Matching workspaces" className="launcher-section">
                <h3>Workspaces</h3>
                {matchingWorkspaces.map(item => <button key={item.id} type="button" className={row} onClick={() => openWorkspace(item.id)}>
                  <Briefcase size={16} className="launcher-symbol" aria-hidden />
                  <span className="min-w-0 flex-1 truncate">{item.name}</span>
                </button>)}
              </section>}
              {matchingSessions.length > 0 && <section aria-label="Matching sessions" className="launcher-section">
                <h3>Sessions</h3>
                {matchingSessions.map(session => {
                  const href = sessionHref(session.id);
                  return <div key={session.id} className="launcher-destination">
                    <button type="button" className={row} onClick={() => openSession(href)}>
                      <MessageSquare size={16} className="launcher-symbol" aria-hidden />
                      <span className="min-w-0 flex-1 truncate">{session.title}</span>
                    </button>
                    {sessionEntry && desktop?.canPlace(href) && <PaneControl className="launcher-icon" aria-label={`Place ${session.title}`}
                      onClick={() => placeDestination({ ...sessionEntry, href })}><PanelsTopLeft size={16} aria-hidden /></PaneControl>}
                  </div>;
                })}
              </section>}
            </> : <p role="status" className="launcher-empty">No destinations match.</p>
          ) : group === BROWSE_GROUP ? (
            <section aria-label="Destination groups">
              {browseGroups.map(item => groupButton(item.title, item.title, groupIcons[item.title] ?? Blocks))}
            </section>
          ) : group === SETTINGS_GROUP ? (
            <section aria-label="Settings groups">
              {desktopSettingsGroups.filter(section => settings?.entries.some(entry => entry.section === section.name && allowedInMode(entry)))
                .map(section => groupButton(section.name, `settings:${section.id}`, groupIcons[section.name] ?? Settings))}
              {settings?.entries.filter(entry => !entry.section && allowedInMode(entry)).map(destinationLink)}
            </section>
          ) : group === SHORTCUTS_GROUP ? (
            <section aria-label="Pinned destinations">
              {pinned.filter(allowedInMode).map(destinationLink)}
              {!adding && unavailableRows()}
            </section>
          ) : group === WINDOWS_GROUP ? (
            <>
              {(location.pathname !== '/' || !!location.search) && <button type="button" className={row} onClick={() => { close(); desktop?.focus('main'); }}>
                <PanelsTopLeft size={16} className="launcher-symbol" aria-hidden />
                <span className="min-w-0 flex-1 truncate">{desktop?.title(href)}</span>
              </button>}
              {desktop && windowRows(desktop.panes)}
              {!!desktop?.hidden.length && <section aria-label="Off-screen panes" className="launcher-section">
                <h3>Off screen</h3>{windowRows(desktop.hidden)}
              </section>}
              {!!desktop && desktop.capacity > 1 && <button type="button" className={row}
                onClick={() => { close(); desktop.arrange(); }}>
                <Grid2X2 size={17} className="launcher-symbol" aria-hidden />Arrange windows
              </button>}
              <button type="button" className={row} onClick={() => show('', true)}>
                <Plus size={17} className="launcher-symbol" aria-hidden />Add a window
              </button>
            </>
          ) : (
            <>
              {sessionEntry && groupButton('Sessions', SESSION_GROUP, MessageSquare, 'Browse sessions')}
              {homePins.length > 0 && <section aria-label="Pinned destinations">
                {homePins.slice(0, 3).map(destinationLink)}
              </section>}
              {groupButton('Browse all', BROWSE_GROUP, Grid2X2)}
              {!adding && (pinned.length > homePins.slice(0, 3).length || unavailablePins.length > 0)
                ? groupButton('Manage shortcuts', SHORTCUTS_GROUP, Pin) : null}
              {!!desktop?.hidden.length && <section aria-label="Off-screen panes" className="launcher-section">
                <h3>Off screen</h3>{windowRows(desktop.hidden)}
              </section>}
              {workspaceKey && (recent.length > 0 || !preferences.showRecent) && <section aria-label="Recent destinations" className="launcher-section">
                <div className="launcher-section-heading">
                  <h3>Recent</h3>
                  <button type="button" className="launcher-text-action" onClick={() => toggleRecent(workspaceKey)}>
                    {preferences.showRecent ? 'Hide recents' : 'Show recents'}
                  </button>
                </div>
                {preferences.showRecent && recent.map(destinationLink)}
              </section>}
            </>
          )}
        </div>
        <footer className="launcher-footer">
          {settings?.entries.some(allowedInMode) && <button type="button" data-launcher-group={SETTINGS_GROUP} onClick={() => selectGroup(SETTINGS_GROUP)}>
            <Settings size={16} aria-hidden />Settings
          </button>}
          {!adding && <Link href="/onboarding" onClick={close}>
            <CircleHelp size={16} aria-hidden />Getting started
          </Link>}
          {administration?.entries.some(allowedInMode) && <button type="button" data-launcher-group={ADMIN_GROUP} onClick={() => selectGroup(ADMIN_GROUP)}
            aria-label="Administration" title="Administration"><Shield size={16} aria-hidden />Admin</button>}
        </footer>
      </div>
    </dialog>
  </>;
}
