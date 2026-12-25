import { ArrowLeft, ArrowRight, ArrowUpRight, Maximize, Minimize, X } from 'lucide-react';
import { Component, createContext, Suspense, useContext, useEffect, useState, type ReactNode } from 'react';
import { NavigationType, UNSAFE_LocationContext, UNSAFE_RouteContext, useLocation, useNavigate } from 'react-router-dom';
import { PaneNavigation } from '@/compat/next/pane-navigation';
import { useSessionValue } from '@/components/chat/use-session-value';
import { ModuleGate } from '@/components/module-gate';
import { useHomeView } from '@/hooks/useHomeView';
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
import {
  fullWindow, useWindowPlacement, windowCapacity, windowPatterns, WindowPlacementPicker, WindowPlacementPreview,
  type WindowPattern, type WindowPreview,
} from './window-placement';
import './window-placement.css';

const noPanes: Pane[] = [];
interface WindowCandidate { id: string; href?: string; onOpen?: () => void }
interface WindowSelection { pattern: WindowPattern; slot: number }

interface DesktopPanes {
  panes: Pane[];
  hidden: Pane[];
  allPanes: Pane[];
  canOpen: (href: string) => boolean;
  canPlace: (href: string) => boolean;
  place: (href: string, onOpen?: () => void) => void;
  arrange: () => void;
  title: (href: string) => string;
  open: (href: string, onOpen?: () => void) => void;
  openSession: (href: string, onOpen?: () => void) => void;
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
  placement: (id: string) => Parameters<typeof useWindowPlacement>[3];
  bounds: (id: string) => PaneBounds;
  picker: (desk: HTMLElement) => ReactNode;
  preview: WindowPreview[];
  closePage: () => void;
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
  const pageBounds = usePaneStore(state => key ? state.pageBounds[key] : undefined);
  const arrangement = usePaneStore(state => key ? state.arrangements[key] : undefined);
  const snapArrangement = usePaneStore(state => state.snapArrangement);
  const savePageBounds = usePaneStore(state => state.setPageBounds);
  const { groups, available: destinationAvailable } = useDestinationGroups();
  const entries = groups.flatMap(group => group.entries);
  const primaryHref = location.pathname + location.search + location.hash;
  const { onDesktop: primaryIsDesk, onProjectHome } = useHomeView();
  const chatOpen = location.pathname === '/chat' || stored.some(pane => windowLocation(pane.href)?.url.pathname === '/chat');
  const chatAvailable = entries.some(entry => entry.id === 'sessions');
  const sessions = useLauncherSessions(activeWorkspace?.id ?? null, chatAvailable && chatOpen);
  const primaryIdentity = windowLocation(primaryHref)?.identity;
  const primaryKey = primaryIdentity ?? primaryHref;
  const [dimensions, setDimensions] = useState({ width: 0, height: 0 });
  const [pendingPlacement, setPendingPlacement] = useState<(WindowCandidate & { desk: string | null; location: string }) | null>(null);
  const [preview, setPreview] = useState<{
    desk: string | null; location: string; dimensions: typeof dimensions; windows: WindowPreview[];
  } | null>(null);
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
    if (onProjectHome && href === primaryHref) return 'Project home';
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
  const capacity = windowCapacity(dimensions);
  const contents = [...(primaryIsDesk ? [] : ['main']), ...panes.map(pane => pane.id)];
  const order = [
    ...(arrangement?.ids.filter(id => contents.includes(id)) ?? []),
    ...contents.filter(id => !arrangement?.ids.includes(id)),
  ];

  function visibleWindows(id: string | null) {
    const visible = order.slice(0, capacity);
    // Keep the address-bar page available on desktop. A compact viewport can
    // show it through the window switcher while an auxiliary page is selected.
    const retainMain = !primaryIsDesk && capacity > 1 && !visible.includes('main');
    if (retainMain) visible[visible.length - 1] = 'main';
    if (id && !visible.includes(id)) {
      if (visible.length < capacity) visible.push(id);
      else {
        const last = visible.length - 1;
        visible[capacity > 1 && visible[last] === 'main' ? last - 1 : last] = id;
      }
    }
    return visible;
  }

  const active = selected && order.includes(selected) ? selected : null;
  const visible = visibleWindows(active ?? (capacity === 1 && !primaryIsDesk ? 'main' : null));
  const validFocus = focus === 'main' || panes.some(pane => pane.id === focus) ? focus
    : capacity === 1 && active !== 'main' ? active : null;
  const floating = layout === 'floating' && capacity > 1 && !validFocus;
  const shown = panes.filter(pane => validFocus ? pane.id === validFocus : visible.includes(pane.id));
  const hidden = panes.filter(pane => !shown.includes(pane));
  const visibleStack = ids.filter(id => id === 'main' || shown.some(pane => pane.id === id));
  const patternsFor = (count: number) => windowPatterns(count, dimensions.width, dimensions.height);
  const patterns = patternsFor(visible.length);
  const layoutPattern = patterns.find(pattern => pattern.id === arrangement?.pattern) ?? patterns[0];
  const mainTitle = title(primaryHref);
  const windowTitle = (id: string, candidate?: WindowCandidate) => {
    const href = candidate?.id === id && candidate.href || panes.find(pane => pane.id === id)?.href;
    return href ? title(href) : mainTitle;
  };
  const update = (next: Pane[] | ((previous: Pane[]) => Pane[])) => { if (key) setPanes(key, next); };

  function showPane(id: string) {
    setSelected(id);
    setFocus(null);
  }

  function storeCandidate({ id, href }: WindowCandidate) {
    if (!href) return;
    const identity = windowLocation(href)?.identity;
    update(previous => previous.some(pane => pane.id === id)
      ? previous.map(pane => pane.id === id ? { ...pane, href } : pane)
      : [...previous.filter(pane => windowLocation(pane.href)?.identity !== identity), { id, href }]);
  }

  function candidateFor(href: string, onOpen?: () => void) {
    if (!available(href)) return;
    const identity = windowLocation(href)?.identity;
    const previous = panes.find(pane => windowLocation(pane.href)?.identity === identity);
    return { id: previous?.id ?? randomId(), href, onOpen };
  }

  function selectCandidate(candidate: WindowCandidate) {
    storeCandidate(candidate);
    showPane(candidate.id);
    candidate.onOpen?.();
  }

  function requestPlacement(candidate: WindowCandidate) {
    if (capacity <= 1 || !order.length) {
      selectCandidate(candidate);
      return;
    }
    setPreview(null);
    setPendingPlacement({ ...candidate, desk: key, location: location.key });
  }

  function open(href: string, onOpen?: () => void) {
    const candidate = candidateFor(href, onOpen);
    if (!candidate) return;
    if (capacity > 1 && !order.includes(candidate.id) && (order.length >= capacity
      || floating && (pageBounds && !primaryIsDesk || panes.some(pane => pane.bounds)))) {
      requestPlacement(candidate);
    } else {
      selectCandidate(candidate);
    }
  }

  function normalizeSession(href: string) {
    const target = windowLocation(href);
    const creating = target?.url.pathname === '/chat' && target.url.searchParams.get('new') === '1';
    if (!creating || !pendingDraft) return href;
    // The empty conversation is reused; a link's prompt or skill goes with it.
    const params = new URLSearchParams(target.url.searchParams);
    params.delete('new');
    params.set('session', pendingDraft);
    return `/chat?${params}`;
  }

  function openSession(href: string, onOpen?: () => void) {
    const target = windowLocation(href);
    if (!chatAvailable || target?.url.pathname !== '/chat') return;
    const next = normalizeSession(href);
    const identity = windowLocation(next)?.identity;
    const intentional = !!target.url.hash || [...target.url.searchParams.keys()].some(key => key !== 'session' && !(key === 'new' && pendingDraft));
    if (identity === primaryIdentity) {
      showPane('main');
      if (intentional && next !== primaryHref) navigate(next);
      onOpen?.();
      return;
    }
    const existing = !intentional && panes.find(pane => windowLocation(pane.href)?.identity === identity);
    if (existing) {
      showPane(existing.id);
      onOpen?.();
    } else open(next, onOpen);
  }

  const canPlace = (href: string) => capacity > 1
    && (available(normalizeSession(href)) || !!primaryIdentity && windowLocation(normalizeSession(href))?.identity === primaryIdentity);

  function place(href: string, onOpen?: () => void) {
    const next = normalizeSession(href);
    if (primaryIdentity && windowLocation(next)?.identity === primaryIdentity) {
      requestPlacement({ id: 'main', onOpen: () => {
        if (next !== primaryHref) navigate(next);
        onOpen?.();
      } });
      return;
    }
    const candidate = candidateFor(next, onOpen);
    if (candidate) requestPlacement(candidate);
  }

  function arrange() {
    const id = validFocus && order.includes(validFocus) ? validFocus : active ?? visible[0];
    if (id) requestPlacement({ id });
  }

  function bounds(id: string) {
    if (validFocus) return fullWindow;
    const storedBounds = id === 'main' ? pageBounds : panes.find(pane => pane.id === id)?.bounds;
    return (floating ? storedBounds : undefined) ?? layoutPattern.slots[visible.indexOf(id)]?.bounds ?? fullWindow;
  }

  function arrangeWindows(candidate: WindowCandidate, choice: WindowSelection) {
    const ids = visibleWindows(candidate.id).filter(id => id !== candidate.id);
    ids.splice(choice.slot, 0, candidate.id);
    return ids;
  }

  function previewArrangement(candidate: WindowCandidate, choice: WindowSelection | null) {
    setPreview(choice ? {
      desk: key,
      location: location.key,
      dimensions,
      windows: arrangeWindows(candidate, choice).map((id, index) => ({
        id, bounds: choice.pattern.slots[index].bounds, title: windowTitle(id, candidate), target: id === candidate.id,
      })),
    } : null);
  }

  function confirmPlacement(candidate: WindowCandidate, choice: WindowSelection) {
    if (!key) return;
    const ids = arrangeWindows(candidate, choice);
    storeCandidate(candidate);
    snapArrangement(key, { pattern: choice.pattern.id, ids: [...ids, ...order.filter(id => !ids.includes(id))] }, ids);
    setPendingPlacement(null);
    setPreview(null);
    showPane(candidate.id);
    candidate.onOpen?.();
  }

  function saveBounds(id: string, bounds: PaneBounds) {
    if (!key) return;
    saveLayout(key, 'floating');
    if (id === 'main') savePageBounds(key, bounds);
    else update(panes => panes.map(pane => pane.id === id ? { ...pane, bounds } : pane));
  }

  const candidate = pendingPlacement?.desk === key && pendingPlacement?.location === location.key && capacity > 1
    && (pendingPlacement.href ? available(pendingPlacement.href) : order.includes(pendingPlacement.id))
    ? pendingPlacement : null;
  const activePreview = preview?.desk === key && preview?.location === location.key && capacity > 1
    && preview.dimensions.width === dimensions.width && preview.dimensions.height === dimensions.height
    && (!pendingPlacement || candidate)
    ? preview : null;
  // Drop invalid work before the discarded context can return (resize or Back).
  if (pendingPlacement && !candidate) setPendingPlacement(null);
  if (preview && !activePreview) setPreview(null);

  function picker(desk: HTMLElement) {
    if (!candidate) return null;
    const slots = visibleWindows(candidate.id);
    const displaced = visible.find(id => !slots.includes(id));
    return <WindowPlacementPicker title={windowTitle(candidate.id, candidate)} patterns={patternsFor(slots.length)}
      desk={desk} displaced={displaced ? windowTitle(displaced) : undefined}
      confirm={choice => confirmPlacement(candidate, choice)}
      preview={choice => previewArrangement(candidate, choice)}
      close={() => { setPendingPlacement(null); setPreview(null); }} />;
  }

  const value = {
    panes: shown,
    hidden,
    allPanes: panes,
    canOpen: available,
    canPlace,
    place,
    arrange,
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
    depth: (id: string) => 2 + visibleStack.indexOf(id),
    layout,
    setLayout: (next: PaneLayout) => { if (key) saveLayout(key, next); setFocus(null); },
    bounds,
    placement: (id: string) => ({
      patterns: patternsFor(visibleWindows(id).length),
      place: () => requestPlacement({ id }),
      save: (bounds: PaneBounds) => saveBounds(id, bounds),
      snap: (choice: WindowSelection) => confirmPlacement({ id }, choice),
      preview: (choice: WindowSelection | null) => previewArrangement({ id }, choice),
    }),
    picker,
    preview: activePreview?.windows ?? [],
    closePage: () => {
      if (primaryIdentity) update(panes => panes.filter(pane => windowLocation(pane.href)?.identity !== primaryIdentity));
      setFocus(null);
      navigate('/');
    },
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
  const [container, setContainer] = useState<HTMLDivElement | null>(null);
  const [chatHeader, setChatHeader] = useState<HTMLDivElement | null>(null);
  const { setDimensions } = desktop;
  useEffect(() => {
    const node = container;
    if (!node) return;
    const observer = new ResizeObserver(([entry]) => setDimensions({
      width: entry.contentRect.width,
      height: entry.contentRect.height,
    }));
    observer.observe(node);
    return () => observer.disconnect();
  }, [container, setDimensions]);
  const { onDesktop: primaryIsDesk, onProjectHome, startsHere } = useHomeView();
  const primaryVisible = !desktop.activeFocus && (!primaryIsDesk || desktop.panes.length === 0);
  const showing = desktop.panes.length + Number(primaryVisible);
  const floating = desktop.floating && (!primaryIsDesk || desktop.panes.length > 0);
  const primaryTitle = desktop.title(location.pathname + location.search + location.hash);
  const primaryChat = location.pathname === '/chat';
  const primaryFloating = floating && !primaryIsDesk;
  const hasWindowControls = !primaryIsDesk && desktop.capacity > 1;
  const primaryPlacement = useWindowPlacement(
    primaryTitle, desktop.bounds('main'), hasWindowControls && primaryVisible && !desktop.focused, desktop.placement('main'),
  );
  return <div ref={setContainer} className="desktop-pane-grid" data-count={showing} data-compact={desktop.capacity === 1 || undefined}>
    <div hidden={!primaryVisible} className="desktop-pane" data-desktop-pane="primary" data-home={primaryIsDesk || undefined}
      data-moving={primaryPlacement.moving || undefined} data-floating={primaryFloating || undefined}
      data-active={desktop.selected === 'main' || undefined}
      style={{ ...primaryPlacement.frame, zIndex: primaryPlacement.moving ? 20 : desktop.depth('main') }}
      onPointerDown={primaryFloating ? () => desktop.setSelected('main') : undefined}
      onFocus={primaryFloating ? () => desktop.setSelected('main') : undefined}>
      {!primaryIsDesk && (hasWindowControls || showing > 1 || desktop.focused) && <div className="desktop-pane-bar">
        {primaryChat
          ? <div ref={setChatHeader} className="desktop-pane-chat-header" role="group" aria-label="Conversation header"><span>{primaryTitle}</span></div>
          : <span className="truncate" title={primaryTitle}>{primaryTitle}</span>}
        {primaryPlacement.controls}
        <PaneControl aria-label={desktop.focused ? 'Restore split view' : 'Focus current page'}
          tooltip={desktop.focused ? 'Restore workspace layout' : 'Maximize current page'}
          onClick={() => desktop.setFocus(desktop.focused ? null : 'main')}>
          {desktop.focused ? <Minimize size={15} aria-hidden /> : <Maximize size={15} aria-hidden />}
        </PaneControl>
        {!(onProjectHome && startsHere) && <PaneControl aria-label={`Close ${primaryTitle} pane`} onClick={desktop.closePage}><X size={15} aria-hidden /></PaneControl>}
      </div>}
      {!primaryChat && <DesktopPageContext />}
      <ChatWindowVisibility.Provider value={primaryVisible}>
        <ChatWindowHeader.Provider value={primaryChat ? chatHeader : null}>{children}</ChatWindowHeader.Provider>
      </ChatWindowVisibility.Provider>
    </div>
    {desktop.allPanes.map(pane => <Tile key={pane.id} pane={pane} floating={floating}
      hidden={!desktop.panes.includes(pane)} primaryIsDesk={primaryIsDesk} />)}
    <WindowPlacementPreview windows={desktop.preview} />
    {container && desktop.picker(container)}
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
  const { frame, controls, moving } = useWindowPlacement(
    title, desktop.bounds(pane.id), desktop.capacity > 1 && !hidden && !desktop.focused, desktop.placement(pane.id),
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
    // `next/link` renders another site as a plain anchor, so only pages come
    // here. Never load what is not one: it could be a `javascript:` address.
    if (next.origin !== url.origin) throw new Error('A pane opens pages of this app only');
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

  return <section hidden={hidden} className="desktop-pane" data-desktop-pane="side" aria-label={`${title} pane`}
    data-floating={floating || undefined} data-moving={moving || undefined} data-active={desktop.selected === pane.id || undefined}
    onPointerDown={() => { if (floating) desktop.setSelected(pane.id); }}
    onFocus={() => { if (floating) desktop.setSelected(pane.id); }}
    style={{ ...frame, zIndex: moving ? 20 : desktop.depth(pane.id) }}>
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
        onClick={() => {
          if (desktop.activeFocus && desktop.capacity === 1) desktop.focus('main');
          else desktop.setFocus(desktop.activeFocus ? null : pane.id);
        }}>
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
