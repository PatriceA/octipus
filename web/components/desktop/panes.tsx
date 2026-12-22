import { ArrowLeft, ArrowRight, ArrowUpRight, Maximize, Minimize, X } from 'lucide-react';
import { Component, createContext, Suspense, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { NavigationType, UNSAFE_LocationContext, UNSAFE_RouteContext, useLocation, useNavigate } from 'react-router-dom';
import { PaneNavigation } from '@/compat/next/pane-navigation';
import { useSessionValue } from '@/components/chat/use-session-value';
import { ModuleGate } from '@/components/module-gate';
import { useAuth } from '@/lib/auth-context';
import { randomId } from '@/lib/random-id';
import { useWorkspace } from '@/lib/workspace-context';
import { overlayOpen } from '@/lib/shortcut-guard';
import { cn } from '@/lib/utils';
import { ChatWindowHeader, ChatWindowVisibility } from './chat-window-header';
import { destinationForLocation } from './destinations';
import { DesktopPageContext } from './page-context';
import { PaneControl } from './pane-control';
import { usePaneStore, type Pane, type PaneBounds, type PaneLayout } from './pane-store';
import { useDestinationGroups } from './use-destinations';
import { useLauncherSessions } from './launcher-sessions';
import { isFullBleedPage, windowLocation } from './window-pages';
import { initialPageBounds, newWindowBounds, useWindowPlacement } from './window-placement';

const noPanes: Pane[] = [];

interface DesktopPanes {
  panes: Pane[];
  hidden: Pane[];
  allPanes: Pane[];
  canOpen: (href: string) => boolean;
  title: (href: string) => string;
  open: (href: string) => void;
  openSession: (href: string) => void;
  openCurrent: (href: string, replace?: boolean) => boolean;
  openFullPage: (href: string) => void;
  focus: (id: string) => void;
  close: (id: string) => void;
  activeFocus: boolean;
  focused: boolean;
  floating: boolean;
  selected: string | null;
  setSelected: (id: string) => void;
  depth: (id: string) => number;
  layout: PaneLayout;
  setLayout: (layout: PaneLayout) => void;
  setBounds: (id: string, bounds: PaneBounds) => void;
  pageBounds: PaneBounds;
  setPageBounds: (bounds: PaneBounds) => void;
  closePage: () => void;
  setHref: (id: string, href: string) => void;
  setFocus: (focus: string | null) => void;
  capacity: number;
  columns: number;
  setDimensions: (size: { width: number; height: number }) => void;
}
const Context = createContext<DesktopPanes | null>(null);

export const useDesktopPanes = () => useContext(Context);

export function DesktopPanesProvider({ children }: { children: ReactNode }) {
  const location = useLocation();
  const navigate = useNavigate();
  const [pendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const key = activeWorkspace && user ? `${user.id}/${activeWorkspace.id}` : null;
  const stored = usePaneStore(state => key ? state.desks[key] ?? noPanes : noPanes);
  const setPanes = usePaneStore(state => state.setPanes);
  const layout = usePaneStore(state => (key ? state.layouts[key] : undefined) ?? 'tiles');
  const saveLayout = usePaneStore(state => state.setLayout);
  const pageBounds = usePaneStore(state => (key ? state.pageBounds[key] : undefined) ?? initialPageBounds);
  const savePageBounds = usePaneStore(state => state.setPageBounds);
  const { groups, available: destinationAvailable } = useDestinationGroups();
  const entries = groups.flatMap(group => group.entries);
  const primaryHref = location.pathname + location.search + location.hash;
  const primaryIsDesk = location.pathname === '/' && !location.search;
  const chatOpen = location.pathname === '/chat' || stored.some(pane => windowLocation(pane.href)?.url.pathname === '/chat');
  const chatAvailable = entries.some(entry => entry.id === 'sessions');
  const sessions = useLauncherSessions(activeWorkspace?.id ?? null, chatAvailable && chatOpen);
  const primaryIdentity = windowLocation(primaryHref)?.identity;
  const primaryKey = primaryIdentity ?? primaryHref;
  const [dimensions, setDimensions] = useState({ width: 0, height: 0 });
  const [focusedWindow, setFocusedWindow] = useState<{ pane: string | null; desk: string | null; location: string } | null>(null);
  const focus = focusedWindow?.location === primaryKey && focusedWindow.desk === key ? focusedWindow.pane : null;
  const setFocus = (pane: string | null) => setFocusedWindow({ pane, desk: key, location: primaryKey });
  const [stack, setStack] = useState<{ desk: string | null; ids: string[] } | null>(null);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !event.defaultPrevented && !overlayOpen()) {
        setFocusedWindow({ pane: null, desk: key, location: primaryKey });
      }
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [key, primaryKey]);

  const available = (href: string) => {
    const target = windowLocation(href);
    if (!key || !target || target.identity === primaryIdentity || !destinationForLocation(entries, target.catalogHref)) return false;
    return destinationAvailable({ id: '', title: '', href: target.url.pathname });
  };
  const title = (href: string) => {
    const target = windowLocation(href);
    if (target?.url.pathname === '/chat') {
      const sessionId = target.url.searchParams.get('session');
      return sessions.data?.sessions.find(session => session.id === sessionId)?.title
        ?? (target.url.searchParams.has('new') ? 'New session' : 'Session');
    }
    const entry = destinationForLocation(entries, href);
    const parent = entry?.parent ? entries.find(candidate => candidate.id === entry.parent) : undefined;
    if (entry && parent && entry.href.split('?')[0] === parent.href.split('?')[0]) return parent.title;
    return entry && parent ? entry.title.replace(`${parent.title} · `, '') : entry?.title
      ?? (href === '/' ? 'Desktop' : 'Current page');
  };
  const panes = stored.filter(pane => available(pane.href));
  const ids = stack?.desk === key ? stack.ids : [];
  const selected = ids.at(-1) ?? null;
  const setSelected = (id: string) => setStack(previous => {
    if (previous?.desk === key && previous.ids.at(-1) === id) return previous;
    const active = previous?.desk === key ? previous.ids.filter(item => item !== id && (item === 'main' || panes.some(pane => pane.id === item))) : [];
    return { desk: key, ids: [...active, id] };
  });
  const columns = Math.max(2, Math.min(3, Math.floor(dimensions.width / 460)));
  const rows = Math.max(1, Math.floor(dimensions.height / 420));
  const capacity = dimensions.width < 700 ? 1 : Math.min(6, columns * rows);

  const validFocus = focus === 'main' || panes.some(pane => pane.id === focus) ? focus : null;
  const floating = layout === 'floating' && capacity > 1 && !validFocus;
  const sideSlots = primaryIsDesk ? capacity : capacity - 1;
  const slots = panes.slice(0, sideSlots).map(pane => pane.id);
  if (sideSlots > 0 && selected && !slots.includes(selected) && panes.some(pane => pane.id === selected)) slots[sideSlots - 1] = selected;
  const shown = validFocus ? panes.filter(pane => pane.id === validFocus)
    : floating ? panes : panes.filter(pane => slots.includes(pane.id));
  const hidden = panes.filter(pane => !shown.some(item => item.id === pane.id));

  const update = (next: Pane[] | ((previous: Pane[]) => Pane[])) => { if (key) setPanes(key, next); };
  function open(href: string) {
    if (!available(href)) return;
    const identity = windowLocation(href)?.identity;
    const previous = panes.find(pane => windowLocation(pane.href)?.identity === identity);
    if (previous) {
      update(panes => panes.map(pane => pane.id === previous.id ? { ...pane, href } : pane));
      showPane(previous.id);
      return;
    }
    const bounds = newWindowBounds([primaryIsDesk ? undefined : pageBounds, ...panes.map(pane => pane.bounds)]);
    const pane = { id: randomId(), href, bounds };
    update(panes => [...panes.filter(item => windowLocation(item.href)?.identity !== identity), pane]);
    showPane(pane.id);
  }

  function openSession(href: string) {
    const target = windowLocation(href);
    if (!chatAvailable || target?.url.pathname !== '/chat') return;
    const creating = target.url.searchParams.get('new') === '1';
    const next = creating && pendingDraft ? `/chat?session=${encodeURIComponent(pendingDraft)}` : href;
    const identity = windowLocation(next)?.identity;
    const intentional = !!target.url.hash || [...target.url.searchParams.keys()].some(key => key !== 'session' && !(key === 'new' && pendingDraft));
    if (identity === primaryIdentity) {
      setFocus(null);
      setSelected('main');
      if (intentional && next !== primaryHref) navigate(next);
      return;
    }
    const existing = !intentional && panes.find(pane => windowLocation(pane.href)?.identity === identity);
    if (existing) showPane(existing.id);
    else open(next);
  }

  function showPane(id: string) {
    setSelected(id);
    setFocus(capacity === 1 ? id : null);
  }

  const value = {
    panes: shown,
    hidden,
    allPanes: panes,
    canOpen: available,
    title,
    open,
    openSession,
    openCurrent: (href: string, replace?: boolean) => {
      if (!primaryIdentity || windowLocation(href)?.identity !== primaryIdentity) return false;
      setFocus(null);
      setSelected('main');
      if (href !== primaryHref) navigate(href, { replace });
      return true;
    },
    openFullPage: (href: string) => {
      setFocusedWindow({ pane: 'main', desk: key, location: windowLocation(href)?.identity ?? href });
      navigate(href);
    },
    focus: showPane,
    close: (id: string) => { update(panes => panes.filter(pane => pane.id !== id)); if (focus === id) setFocus(null); },
    activeFocus: !!validFocus && validFocus !== 'main',
    focused: !!validFocus,
    floating,
    selected,
    setSelected,
    depth: (id: string) => 2 + ids.indexOf(id),
    layout,
    setLayout: (next: PaneLayout) => { if (key) saveLayout(key, next); setFocus(null); },
    setBounds: (id: string, bounds: PaneBounds) => update(panes => panes.map(pane => pane.id === id ? { ...pane, bounds } : pane)),
    pageBounds,
    setPageBounds: (bounds: PaneBounds) => { if (key) savePageBounds(key, bounds); },
    closePage: () => {
      if (primaryIdentity) update(panes => panes.filter(pane => windowLocation(pane.href)?.identity !== primaryIdentity));
      setFocus(null);
      navigate('/');
    },
    setHref: (id: string, href: string) => update(previous => previous.map(pane => pane.id === id ? { ...pane, href } : pane)),
    setFocus,
    capacity,
    columns,
    setDimensions,
  };

  return <Context.Provider value={value}>{children}</Context.Provider>;
}

export function DesktopPaneGrid({ children }: { children: ReactNode }) {
  const desktop = useDesktopPanes()!;
  const location = useLocation();
  const containerRef = useRef<HTMLDivElement>(null);
  const [chatHeader, setChatHeader] = useState<HTMLDivElement | null>(null);
  const { setDimensions } = desktop;
  useEffect(() => {
    const node = containerRef.current;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) => setDimensions({
      width: entry.contentRect.width,
      height: entry.contentRect.height,
    }));
    observer.observe(node);
    return () => observer.disconnect();
  }, [setDimensions]);
  const primaryIsDesk = location.pathname === '/' && !location.search;
  const primaryVisible = !desktop.activeFocus && (!primaryIsDesk || desktop.panes.length === 0);
  const showing = desktop.panes.length + Number(primaryVisible);
  const floating = desktop.floating && (!primaryIsDesk || desktop.panes.length > 0);
  const primaryTitle = desktop.title(location.pathname + location.search + location.hash);
  const primaryChat = location.pathname === '/chat';
  const primaryFloating = floating && !primaryIsDesk;
  const { element: primaryRef, frame: primaryFrame, controls: primaryControls } = useWindowPlacement<HTMLDivElement>(
    primaryTitle, desktop.pageBounds, primaryFloating && primaryVisible, desktop.setPageBounds,
  );
  return <div ref={containerRef} className="desktop-pane-grid" data-count={showing}
    data-columns={Math.min(showing, desktop.columns)} data-floating={floating || undefined}>
    <div ref={primaryRef} hidden={!primaryVisible} className="desktop-pane" data-desktop-pane="primary"
      data-floating={primaryFloating || undefined} data-active={desktop.selected === 'main' || undefined}
      style={primaryFrame && { ...primaryFrame, zIndex: desktop.depth('main') }}
      onPointerDown={primaryFloating ? () => desktop.setSelected('main') : undefined}
      onFocus={primaryFloating ? () => desktop.setSelected('main') : undefined}>
      {(primaryFloating || showing > 1 || desktop.focused && !primaryIsDesk) && <div className="desktop-pane-bar">
        {primaryChat
          ? <div ref={setChatHeader} className="desktop-pane-chat-header" role="group" aria-label="Conversation header"><span>{primaryTitle}</span></div>
          : <span className="truncate" title={primaryTitle}>{primaryTitle}</span>}
        {primaryControls}
        <PaneControl aria-label={desktop.focused ? 'Restore split view' : 'Focus current page'}
          tooltip={desktop.focused ? 'Restore workspace layout' : 'Maximize current page'}
          onClick={() => desktop.setFocus(desktop.focused ? null : 'main')}>
          {desktop.focused ? <Minimize size={15} aria-hidden /> : <Maximize size={15} aria-hidden />}
        </PaneControl>
        <PaneControl aria-label={`Close ${primaryTitle} pane`} onClick={desktop.closePage}><X size={15} aria-hidden /></PaneControl>
      </div>}
      {desktop.hidden.length > 0 && <div className="desktop-pane-bar">
        <span>Off screen</span>
        {desktop.hidden.map(pane => <button key={pane.id} type="button" onClick={() => desktop.focus(pane.id)}>
          {desktop.title(pane.href)}
        </button>)}
      </div>}
      {!primaryChat && <DesktopPageContext />}
      <ChatWindowVisibility.Provider value={primaryVisible}>
        <ChatWindowHeader.Provider value={primaryChat ? chatHeader : null}>{children}</ChatWindowHeader.Provider>
      </ChatWindowVisibility.Provider>
    </div>
    {desktop.allPanes.map(pane => <Tile key={pane.id} pane={pane} floating={floating}
      hidden={!desktop.panes.includes(pane)} primaryIsDesk={primaryIsDesk} />)}
  </div>;
}

export function PaneLayoutPicker() {
  const desktop = useDesktopPanes()!;
  if (desktop.capacity <= 1) return null;
  return <select className="rounded border border-outline-variant bg-surface-container px-2 py-1" aria-label="Pane layout"
    value={desktop.layout} onChange={event => desktop.setLayout(event.target.value === 'floating' ? 'floating' : 'tiles')}>
    <option value="tiles">Tiles</option>
    <option value="floating">Free placement</option>
  </select>;
}

class PaneErrorBoundary extends Component<{ children: ReactNode }, { failed: boolean }> {
  state = { failed: false };
  static getDerivedStateFromError() { return { failed: true }; }

  render() {
    return this.state.failed
      ? <p role="alert" className="p-3 text-sm">This pane could not load. Close and reopen it to try again.</p>
      : this.props.children;
  }
}

function Tile({ pane, hidden, floating, primaryIsDesk }: {
  pane: Pane; hidden: boolean; floating: boolean; primaryIsDesk: boolean;
}) {
  const desktop = useDesktopPanes()!;
  const navigate = useNavigate();
  const [chatHeader, setChatHeader] = useState<HTMLDivElement | null>(null);
  const [trail, setTrail] = useState({ entries: [pane.href], at: 0, initial: pane.href });
  if (trail.initial !== pane.href) setTrail({ entries: [pane.href], at: 0, initial: pane.href });
  const current = trail.entries[trail.at];
  const { url, View, matches, identity } = windowLocation(current)!;
  const title = desktop.title(current);
  const chat = url.pathname === '/chat';
  const { element: windowRef, frame, controls } = useWindowPlacement<HTMLElement>(
    title, pane.bounds ?? initialPageBounds, floating && !hidden, bounds => desktop.setBounds(pane.id, bounds),
  );

  function show(next: typeof trail) {
    const href = next.entries[next.at];
    if (!desktop.canOpen(href)) return;
    const open = [...desktop.panes, ...desktop.hidden].find(item =>
      item.id !== pane.id && windowLocation(item.href)?.identity === windowLocation(href)?.identity);
    if (open) {
      if (open.href !== href) desktop.setHref(open.id, href);
      desktop.focus(open.id);
      return;
    }
    setTrail({ ...next, initial: href });
    desktop.setHref(pane.id, href);
  }

  function move(href: string, replace: boolean) {
    const next = new URL(href, url);
    if (next.origin !== url.origin) { window.location.assign(href); return; }
    const destination = next.pathname + next.search + next.hash;
    if (destination === current) return;
    if (desktop.openCurrent(destination, replace)) return;
    if (!desktop.canOpen(destination)) { desktop.setFocus(null); navigate(destination, { replace }); return; }
    const at = replace ? trail.at : trail.at + 1;
    show({ ...trail, at, entries: [...trail.entries.slice(0, at), destination] });
  }

  const router = {
    push: (href: string) => move(href, false),
    replace: (href: string) => move(href, true),
    back: () => show({ ...trail, at: Math.max(0, trail.at - 1) }),
    forward: () => show({ ...trail, at: Math.min(trail.entries.length - 1, trail.at + 1) }),
    refresh: () => {},
    prefetch: () => {},
  };

  return <section ref={windowRef} hidden={hidden} className="desktop-pane" data-desktop-pane="side" aria-label={`${title} pane`}
    data-floating={floating || undefined} data-active={desktop.selected === pane.id || undefined}
    onPointerDown={() => { if (floating) desktop.setSelected(pane.id); }}
    onFocus={() => { if (floating) desktop.setSelected(pane.id); }}
    style={frame && { ...frame, zIndex: desktop.depth(pane.id) }}>
    <div className="desktop-pane-bar">
      {chat
        ? <div ref={setChatHeader} className="desktop-pane-chat-header" role="group" aria-label="Conversation header"><span>{title}</span></div>
        : <span className="truncate" title={title}>{title}</span>}
      {trail.entries.length > 1 && <>
        <PaneControl aria-label={`Go back in ${title} pane`} disabled={trail.at === 0} onClick={router.back}><ArrowLeft size={15} aria-hidden /></PaneControl>
        <PaneControl aria-label={`Go forward in ${title} pane`} disabled={trail.at === trail.entries.length - 1} onClick={router.forward}><ArrowRight size={15} aria-hidden /></PaneControl>
      </>}
      {controls}
      <PaneControl aria-label={`Open ${title} as full page`} onClick={() => desktop.openFullPage(current)}>
        <ArrowUpRight size={15} aria-hidden />
      </PaneControl>
      {(desktop.capacity > 1 || !primaryIsDesk) && <PaneControl
        aria-label={desktop.activeFocus ? desktop.capacity > 1 ? 'Restore split view' : 'Show current page' : `Focus ${title}`}
        tooltip={desktop.activeFocus ? desktop.capacity > 1 ? 'Restore workspace layout' : 'Show current page' : `Maximize ${title}`}
        onClick={() => desktop.setFocus(desktop.activeFocus ? null : pane.id)}>
        {desktop.activeFocus ? <Minimize size={15} aria-hidden /> : <Maximize size={15} aria-hidden />}
      </PaneControl>}
      <PaneControl aria-label={`Close ${title} pane`} onClick={() => desktop.close(pane.id)}><X size={15} aria-hidden /></PaneControl>
    </div>
    <UNSAFE_LocationContext.Provider value={{ location: {
        pathname: url.pathname, search: url.search, hash: url.hash, state: null, key: pane.id,
      }, navigationType: NavigationType.Pop }}>
      <UNSAFE_RouteContext.Provider value={{ outlet: null, matches, isDataRoute: false }}>
        <PaneNavigation.Provider value={router}>
          {!chat && <DesktopPageContext />}
          <div className={cn('desktop-pane-content', !isFullBleedPage(url.pathname) && 'p-3 sm:p-4')}>
            <PaneErrorBoundary key={url.pathname === '/chat' ? '/chat' : identity}>
              <ModuleGate pathname={url.pathname}>
                <ChatWindowVisibility.Provider value={!hidden}>
                  <ChatWindowHeader.Provider value={chat ? chatHeader : null}>
                    <Suspense fallback={<div className="p-3 text-sm">Loading {title}…</div>}><View /></Suspense>
                  </ChatWindowHeader.Provider>
                </ChatWindowVisibility.Provider>
              </ModuleGate>
            </PaneErrorBoundary>
          </div>
        </PaneNavigation.Provider>
      </UNSAFE_RouteContext.Provider>
    </UNSAFE_LocationContext.Provider>
  </section>;
}
