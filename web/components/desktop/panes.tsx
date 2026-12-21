import { ArrowUpRight, Columns2, Maximize, Minimize, X } from 'lucide-react';
import { Component, createContext, lazy, Suspense, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { NavigationType, UNSAFE_LocationContext, useLocation, useNavigate } from 'react-router-dom';
import { PaneNavigation } from '@/compat/next/pane-navigation';
import { useAuth } from '@/lib/auth-context';
import { usePageOn } from '@/lib/modules';
import { useWorkspace } from '@/lib/workspace-context';
import { overlayOpen } from '@/lib/shortcut-guard';
import { usePaneStore, type Pane } from './pane-store';

const pages = {
  '/today': { title: 'Today', View: lazy(() => import('@/app/today/page')) },
  '/tasks': { title: 'To-dos', View: lazy(() => import('@/app/tasks/page')) },
  '/notes': { title: 'Notes', View: lazy(() => import('@/app/notes/page')) },
  '/my-work': { title: 'Assigned to me', View: lazy(() => import('@/app/my-work/page')) },
  '/notifications': { title: 'Activity', View: lazy(() => import('@/app/notifications/page')) },
  '/agents': { title: 'Mission control', View: lazy(() => import('@/app/agents/page')) },
} as const;

type PanePath = keyof typeof pages;
const noPanes: Pane[] = [];
const pathOf = (href: string) => href.split(/[?#]/, 1)[0];
const panePath = (href: string): PanePath | undefined => {
  const path = pathOf(href);
  return Object.hasOwn(pages, path) ? path as PanePath : undefined;
};

interface DesktopPanes {
  panes: Pane[];
  hidden: Pane[];
  canOpen: (href: string) => boolean;
  open: (href: string) => void;
  focus: (id: string) => void;
  close: (id: string) => void;
  activeFocus: boolean;
  setFocus: (focus: string | null) => void;
  capacity: number;
  setDimensions: (size: { width: number; height: number }) => void;
}
const Context = createContext<DesktopPanes | null>(null);

export const useDesktopPanes = () => useContext(Context);

export function DesktopPanesProvider({ children }: { children: ReactNode }) {
  const location = useLocation();
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const key = activeWorkspace && user ? `${user.id}/${activeWorkspace.id}` : null;
  const stored = usePaneStore(state => key ? state.desks[key] ?? noPanes : noPanes);
  const setPanes = usePaneStore(state => state.setPanes);
  const pageOn = usePageOn();
  const [dimensions, setDimensions] = useState({ width: 0, height: 0 });
  const [focus, setFocus] = useState<string | null>(null);
  const [selected, setSelected] = useState<string | null>(null);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && !event.defaultPrevented && !overlayOpen()) setFocus(null);
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

  const available = (href: string) => {
    const path = panePath(href);
    return !!key && !!path && path !== location.pathname && pageOn(path)
      && (activeWorkspace?.kind !== 'remote' || path === '/notes' || path === '/tasks' || path === '/notifications');
  };
  const panes = stored.filter(pane => available(pane.href));
  const cols = dimensions.width < 700 ? 1 : Math.max(2, Math.floor(dimensions.width / 570));
  const rows = Math.max(1, Math.floor(dimensions.height / 510));
  const capacity = dimensions.width < 700 ? 1 : Math.min(6, cols * rows);

  const update = (next: Pane[]) => { if (key) setPanes(key, next); };
  function open(href: string) {
    if (!available(href)) return;
    const path = panePath(href)!;
    const previous = panes.find(pane => pathOf(pane.href) === path);
    if (previous) {
      update(stored.map(pane => pane.id === previous.id ? { ...pane, href } : pane));
      showPane(previous.id);
      return;
    }
    const pane = { id: crypto.randomUUID(), href };
    const replace = panes[panes.length - 1];
    if (replace && capacity > 1 && panes.length >= capacity - 1) {
      if (!window.confirm(`Replace ${pages[panePath(replace.href)!].title} with ${pages[path].title}?`)) return;
      update(stored.map(item => item.id === replace.id ? pane : item));
    } else {
      update([...stored.filter(item => pathOf(item.href) !== path), pane]);
    }
    showPane(pane.id);
  }

  function showPane(id: string) {
    setSelected(id);
    setFocus(capacity === 1 ? id : null);
  }

  const ordered = selected ? [...panes.filter(pane => pane.id === selected), ...panes.filter(pane => pane.id !== selected)] : panes;
  const validFocus = focus === 'main' || panes.some(pane => pane.id === focus) ? focus : null;
  const shown = validFocus ? panes.filter(pane => pane.id === validFocus) : ordered.slice(0, capacity - 1);
  const hidden = panes.filter(pane => !shown.some(item => item.id === pane.id));
  const value = {
    panes: shown,
    hidden,
    canOpen: available,
    open,
    focus: showPane,
    close: (id: string) => { update(stored.filter(pane => pane.id !== id)); if (focus === id) setFocus(null); },
    activeFocus: !!validFocus && validFocus !== 'main',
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
  const showing = desktop.panes.length + Number(!desktop.activeFocus);
  const pathname = panePath(location.pathname);
  const primaryTitle = pathname ? pages[pathname].title : location.pathname === '/' ? 'Desktop' : location.pathname === '/chat' ? 'Sessions' : 'Current page';
  return <div ref={containerRef} className="desktop-pane-grid" data-count={showing}>
    <div hidden={desktop.activeFocus} className="desktop-pane">
      {showing > 1 && <div className="desktop-pane-bar">
        <span>{primaryTitle}</span>
        <button type="button" aria-label="Focus current page" onClick={() => desktop.setFocus('main')}><Maximize size={15} aria-hidden /></button>
      </div>}
      {desktop.hidden.length > 0 && showing === 1 && <div className="desktop-pane-bar">
        <span>Off screen</span>
        {desktop.hidden.map(pane => <button key={pane.id} type="button" onClick={() => desktop.focus(pane.id)}>
          {pages[panePath(pane.href)!].title}
        </button>)}
        {desktop.capacity > 1 && <button type="button" aria-label="Restore split view" onClick={() => desktop.setFocus(null)}><Columns2 size={15} aria-hidden /></button>}
      </div>}
      {children}
    </div>
    {[...desktop.panes, ...desktop.hidden].map(pane => <Tile key={pane.id} pane={pane} hidden={!desktop.panes.includes(pane)} />)}
  </div>;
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

function Tile({ pane, hidden }: { pane: Pane; hidden: boolean }) {
  const desktop = useDesktopPanes()!;
  const navigate = useNavigate();
  const [trail, setTrail] = useState({ entries: [pane.href], at: 0, initial: pane.href });
  if (trail.initial !== pane.href) setTrail({ entries: [pane.href], at: 0, initial: pane.href });
  const current = trail.entries[trail.at];
  const path = panePath(current)!;
  const { title, View } = pages[path];
  const url = new URL(current, window.location.origin);
  const move = useCallback((href: string, replace: boolean) => {
    // Side panes keep same-page edits and selections in place. Other
    // destinations use the app's normal address bar and history.
    if (panePath(href) !== path) { navigate(href, { replace }); return; }
    setTrail(previous => {
      if (previous.entries[previous.at] === href) return previous;
      const at = replace ? previous.at : previous.at + 1;
      return { ...previous, entries: [...previous.entries.slice(0, at), href], at };
    });
  }, [navigate, path]);
  const router = useMemo(() => ({
    push: (href: string) => move(href, false),
    replace: (href: string) => move(href, true),
    back: () => setTrail(value => ({ ...value, at: Math.max(0, value.at - 1) })),
    forward: () => setTrail(value => ({ ...value, at: Math.min(value.entries.length - 1, value.at + 1) })),
    refresh: () => {},
    prefetch: () => {},
  }), [move]);

  return <section hidden={hidden} className="desktop-pane" aria-label={`${title} pane`}>
    <div className="desktop-pane-bar">
      <span>{title}</span>
      <button type="button" aria-label={`Open ${title} as full page`} onClick={() => navigate(current)}><ArrowUpRight size={15} aria-hidden /></button>
      <button type="button" aria-label={desktop.activeFocus ? 'Restore split view' : `Focus ${title}`}
        onClick={() => desktop.setFocus(desktop.activeFocus ? null : pane.id)}>
        {desktop.activeFocus ? <Minimize size={15} aria-hidden /> : <Maximize size={15} aria-hidden />}
      </button>
      <button type="button" aria-label={`Close ${title} pane`} onClick={() => desktop.close(pane.id)}><X size={15} aria-hidden /></button>
    </div>
    <div className="desktop-pane-content">
      <UNSAFE_LocationContext.Provider value={{ location: {
        pathname: url.pathname, search: url.search, hash: url.hash, state: null, key: pane.id,
      }, navigationType: NavigationType.Pop }}>
        <PaneNavigation.Provider value={router}>
          <PaneErrorBoundary>
            <Suspense fallback={<div className="p-3 text-sm">Loading {title}…</div>}><View /></Suspense>
          </PaneErrorBoundary>
        </PaneNavigation.Provider>
      </UNSAFE_LocationContext.Provider>
    </div>
  </section>;
}
