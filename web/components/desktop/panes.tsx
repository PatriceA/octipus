import { ArrowLeft, ArrowRight, ArrowUpRight, Columns2, Maximize, Minimize, Move, X } from 'lucide-react';
import { Component, createContext, Suspense, useContext, useEffect, useRef, useState, type PointerEvent, type ReactNode } from 'react';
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
import { usePaneStore, type Pane, type PaneBounds, type PaneLayout } from './pane-store';
import { useDestinationGroups } from './use-destinations';
import { useLauncherSessions } from './launcher-sessions';
import { isFullBleedPage, windowLocation } from './window-pages';

const noPanes: Pane[] = [];

interface DesktopPanes {
  panes: Pane[];
  hidden: Pane[];
  canOpen: (href: string) => boolean;
  title: (href: string) => string;
  open: (href: string) => void;
  openSession: (href: string) => void;
  focus: (id: string) => void;
  close: (id: string) => void;
  activeFocus: boolean;
  focused: boolean;
  selected: string | null;
  setSelected: (id: string) => void;
  layout: PaneLayout;
  setLayout: (layout: PaneLayout) => void;
  setBounds: (id: string, bounds: PaneBounds) => void;
  setHref: (id: string, href: string) => void;
  setFocus: (focus: string | null) => void;
  capacity: number;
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
  const { groups, available: destinationAvailable } = useDestinationGroups();
  const entries = groups.flatMap(group => group.entries);
  const primaryHref = location.pathname + location.search + location.hash;
  const primaryIsDesk = location.pathname === '/' && !location.search;
  const chatOpen = location.pathname === '/chat' || stored.some(pane => windowLocation(pane.href)?.url.pathname === '/chat');
  const chatAvailable = entries.some(entry => entry.id === 'sessions');
  const sessions = useLauncherSessions(activeWorkspace?.id ?? null, chatAvailable && chatOpen);
  const primaryIdentity = windowLocation(primaryHref)?.identity;
  const [dimensions, setDimensions] = useState({ width: 0, height: 0 });
  const [focusedWindow, setFocusedWindow] = useState<{ pane: string; desk: string | null; location: string } | null>(null);
  const focus = focusedWindow?.location === location.key && focusedWindow.desk === key ? focusedWindow.pane : null;
  const setFocus = (pane: string | null) => setFocusedWindow(pane ? { pane, desk: key, location: location.key } : null);
  const [selected, setSelected] = useState<string | null>(null);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !event.defaultPrevented && !overlayOpen()) setFocusedWindow(null);
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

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
  const ordered = selected ? [...panes.filter(pane => pane.id === selected), ...panes.filter(pane => pane.id !== selected)] : panes;
  const cols = Math.max(1, Math.floor(dimensions.width / 570));
  const rows = Math.max(1, Math.floor(dimensions.height / 510));
  const capacity = dimensions.width < 700 ? 1 : Math.max(2, Math.min(6, cols * rows));

  const validFocus = focus === 'main' || panes.some(pane => pane.id === focus) ? focus : null;
  const sideSlots = primaryIsDesk ? capacity : capacity - 1;
  const shown = validFocus ? panes.filter(pane => pane.id === validFocus) : ordered.slice(0, sideSlots);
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
    const pane = { id: randomId(), href, bounds: panes.length % 2 ? snapBounds.left : snapBounds.right };
    const replace = shown.at(-1) ?? ordered[sideSlots - 1];
    if (replace && capacity > 1 && panes.length >= sideSlots) {
      if (!window.confirm(`Replace ${title(replace.href)} with ${title(href)}?`)) return;
      update(panes => panes.map(item => item.id === replace.id ? pane : item));
    } else {
      update(panes => [...panes.filter(item => windowLocation(item.href)?.identity !== identity), pane]);
    }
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
    canOpen: available,
    title,
    open,
    openSession,
    focus: showPane,
    close: (id: string) => { update(panes => panes.filter(pane => pane.id !== id)); if (focus === id) setFocus(null); },
    activeFocus: !!validFocus && validFocus !== 'main',
    focused: !!validFocus,
    selected,
    setSelected,
    layout,
    setLayout: (next: PaneLayout) => { if (key) saveLayout(key, next); },
    setBounds: (id: string, bounds: PaneBounds) => update(panes => panes.map(pane => pane.id === id ? { ...pane, bounds } : pane)),
    setHref: (id: string, href: string) => update(previous => previous.map(pane => pane.id === id ? { ...pane, href } : pane)),
    setFocus,
    capacity,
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
  const floating = showing > 1 && desktop.capacity > 1 && desktop.layout === 'floating' && !desktop.focused;
  const primaryTitle = desktop.title(location.pathname + location.search + location.hash);
  const primaryChat = location.pathname === '/chat';
  return <div ref={containerRef} className="desktop-pane-grid" data-count={showing} data-floating={floating || undefined}>
    <div hidden={!primaryVisible} className="desktop-pane" data-desktop-pane="primary">
      {showing > 1 && <div className="desktop-pane-bar">
        {primaryChat
          ? <div ref={setChatHeader} className="desktop-pane-chat-header" role="group" aria-label="Conversation header"><span>{primaryTitle}</span></div>
          : <span>{primaryTitle}</span>}
        <PaneLayoutPicker />
        <button type="button" aria-label="Focus current page" onClick={() => desktop.setFocus('main')}><Maximize size={15} aria-hidden /></button>
      </div>}
      {desktop.hidden.length > 0 && <div className="desktop-pane-bar">
        <span>Off screen</span>
        {desktop.hidden.map(pane => <button key={pane.id} type="button" onClick={() => desktop.focus(pane.id)}>
          {desktop.title(pane.href)}
        </button>)}
        {desktop.focused && desktop.capacity > 1 && <button type="button" aria-label="Restore split view" onClick={() => desktop.setFocus(null)}><Columns2 size={15} aria-hidden /></button>}
      </div>}
      {!primaryChat && <DesktopPageContext />}
      <ChatWindowVisibility.Provider value={primaryVisible}>
        <ChatWindowHeader.Provider value={primaryChat ? chatHeader : null}>{children}</ChatWindowHeader.Provider>
      </ChatWindowVisibility.Provider>
    </div>
    {[...desktop.panes, ...desktop.hidden].map(pane => <Tile key={pane.id} pane={pane} floating={floating}
      hidden={!desktop.panes.includes(pane)} showLayout={!primaryVisible && showing > 1 && pane.id === desktop.panes[0]?.id}
      primaryIsDesk={primaryIsDesk} />)}
  </div>;
}

function PaneLayoutPicker() {
  const desktop = useDesktopPanes()!;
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

const snapBounds = {
  left: { x: 0.02, y: 0.06, width: 0.48, height: 0.9 },
  right: { x: 0.5, y: 0.06, width: 0.48, height: 0.9 },
  wide: { x: 0.18, y: 0.06, width: 0.64, height: 0.9 },
} satisfies Record<string, PaneBounds>;

function Tile({ pane, hidden, floating, showLayout, primaryIsDesk }: {
  pane: Pane; hidden: boolean; floating: boolean; showLayout: boolean; primaryIsDesk: boolean;
}) {
  const desktop = useDesktopPanes()!;
  const navigate = useNavigate();
  const windowRef = useRef<HTMLElement>(null);
  const [chatHeader, setChatHeader] = useState<HTMLDivElement | null>(null);
  const drag = useRef<{ x: number; y: number; bounds: PaneBounds; width: number; height: number } | null>(null);
  const [moving, setMoving] = useState<PaneBounds | null>(null);
  const bounds = moving ?? pane.bounds ?? snapBounds.right;
  const [trail, setTrail] = useState({ entries: [pane.href], at: 0, initial: pane.href });
  if (trail.initial !== pane.href) setTrail({ entries: [pane.href], at: 0, initial: pane.href });
  const current = trail.entries[trail.at];
  const { url, View, matches, identity } = windowLocation(current)!;
  const title = desktop.title(current);
  const chat = url.pathname === '/chat';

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

  function movedBounds(dx: number, dy: number, from: PaneBounds) {
    return { ...from, x: Math.max(0, Math.min(1 - from.width, from.x + dx)),
      y: Math.max(0, Math.min(1 - from.height, from.y + dy)) };
  }

  function pointerDown(event: PointerEvent<HTMLButtonElement>) {
    if (event.button !== 0) return;
    const rect = windowRef.current?.parentElement?.getBoundingClientRect();
    if (!rect?.width || !rect.height) return;
    drag.current = { x: event.clientX, y: event.clientY, bounds, width: rect.width, height: rect.height };
    event.currentTarget.setPointerCapture(event.pointerId);
  }

  return <section ref={windowRef} hidden={hidden} className="desktop-pane" data-desktop-pane="side" aria-label={`${title} pane`}
    data-floating={floating || undefined} data-active={desktop.selected === pane.id || undefined}
    onPointerDown={() => { if (floating) desktop.setSelected(pane.id); }}
    onFocus={() => { if (floating) desktop.setSelected(pane.id); }}
    style={floating ? { left: `${bounds.x * 100}%`, top: `${bounds.y * 100}%`, width: `${bounds.width * 100}%`, height: `${bounds.height * 100}%` } : undefined}>
    <div className="desktop-pane-bar">
      {chat
        ? <div ref={setChatHeader} className="desktop-pane-chat-header" role="group" aria-label="Conversation header"><span>{title}</span></div>
        : <span className="truncate" title={title}>{title}</span>}
      {showLayout && <PaneLayoutPicker />}
      {trail.entries.length > 1 && <>
        <button type="button" aria-label={`Go back in ${title} pane`} disabled={trail.at === 0} onClick={router.back}><ArrowLeft size={15} aria-hidden /></button>
        <button type="button" aria-label={`Go forward in ${title} pane`} disabled={trail.at === trail.entries.length - 1} onClick={router.forward}><ArrowRight size={15} aria-hidden /></button>
      </>}
      {floating && <>
        <button type="button" className="desktop-pane-move" aria-label={`Move ${title}`}
          onPointerDown={pointerDown}
          onPointerMove={event => {
            const start = drag.current;
            if (start) setMoving(movedBounds((event.clientX - start.x) / start.width, (event.clientY - start.y) / start.height, start.bounds));
          }}
          onPointerUp={event => {
            const start = drag.current;
            if (start) desktop.setBounds(pane.id, movedBounds((event.clientX - start.x) / start.width, (event.clientY - start.y) / start.height, start.bounds));
            drag.current = null;
            setMoving(null);
          }}
          onPointerCancel={() => { drag.current = null; setMoving(null); }}
          onKeyDown={event => {
            const steps: Record<string, [number, number]> = { ArrowLeft: [-0.025, 0], ArrowRight: [0.025, 0], ArrowUp: [0, -0.025], ArrowDown: [0, 0.025] };
            const step = steps[event.key];
            if (step) { event.preventDefault(); desktop.setBounds(pane.id, movedBounds(...step, bounds)); }
          }}><Move size={15} aria-hidden /></button>
        <select aria-label={`Snap ${title}`} className="max-w-24 rounded border border-outline-variant bg-surface-container px-1 py-1"
          value="" onChange={event => {
            const preset = snapBounds[event.target.value as keyof typeof snapBounds];
            if (preset) desktop.setBounds(pane.id, preset);
          }}>
          <option value="">Snap</option><option value="left">Left half</option><option value="right">Right half</option><option value="wide">Wide</option>
        </select>
      </>}
      <button type="button" aria-label={`Open ${title} as full page`} onClick={() => navigate(current)}><ArrowUpRight size={15} aria-hidden /></button>
      {(desktop.capacity > 1 || !primaryIsDesk) && <button type="button"
        aria-label={desktop.activeFocus ? desktop.capacity > 1 ? 'Restore split view' : 'Show current page' : `Focus ${title}`}
        onClick={() => desktop.setFocus(desktop.activeFocus ? null : pane.id)}>
        {desktop.activeFocus ? <Minimize size={15} aria-hidden /> : <Maximize size={15} aria-hidden />}
      </button>}
      <button type="button" aria-label={`Close ${title} pane`} onClick={() => desktop.close(pane.id)}><X size={15} aria-hidden /></button>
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
