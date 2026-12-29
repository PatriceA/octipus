'use client';

import { Bell, BookOpen, Brain, Bug, Cpu, KeyRound, ListTodo, Loader2, LogOut, MessageSquare, NotebookPen, Search, Settings, User, Webhook, Wrench } from 'lucide-react';
import { useRouter } from 'next/navigation';
import { useCallback, useEffect, useRef, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { api, ApiError } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { cn } from '@/lib/utils';
import Link from 'next/link';
import type { Notification } from '@/lib/types/notifications';
import { watchPageErrors } from '@/lib/problem-report';
import { ReportProblem } from './report-problem';
import { SpacePresence } from './rooms/space-presence';
import { WorkspacePicker } from './workspace-picker';
import { useTheme } from '@/lib/theme';
import { Moon, Sun } from 'lucide-react';
import { useWorkspaceId } from '@/lib/workspace-context';
import { usePageOn } from '@/lib/modules';
import { openQuickAddTodo } from './todos/quick-add-dialog';
import { localDay } from './todos/model';
import { useNeedsYou } from '@/lib/needs-you';
import { NeedsYouList } from './needs-you-list';
import { Portal } from './ui/portal';
import { WorkspaceHelp } from './help/workspace-help';

interface SearchResult {
  id: string;
  type: 'session' | 'hook' | 'model' | 'skill' | 'knowledge' | 'tool';
  title: string;
  subtitle: string;
  href: string;
}

const SEARCH_TYPE_META: Record<SearchResult['type'], { label: string; icon: typeof MessageSquare }> = {
  session: { label: 'sessions', icon: MessageSquare },
  hook: { label: 'hooks', icon: Webhook },
  model: { label: 'models', icon: Cpu },
  skill: { label: 'skills', icon: BookOpen },
  knowledge: { label: 'knowledge', icon: Brain },
  tool: { label: 'tools', icon: Wrench },
};

export function Header() {
  const workspaceId = useWorkspaceId();
  const { dark, setTheme } = useTheme();
  const [themeError, setThemeError] = useState('');
  const [isProfileOpen, setIsProfileOpen] = useState(false);
  const [reporting, setReporting] = useState(false);
  useEffect(watchPageErrors, []);
  const [isNotifOpen, setIsNotifOpen] = useState(false);
  const [notifications, setNotifications] = useState<Notification[]>([]);
  const [unreadCount, setUnreadCount] = useState(0);
  const dropdownRef = useRef<HTMLDivElement>(null);
  const notifRef = useRef<HTMLDivElement>(null);
  const router = useRouter();
  // Single source of truth for identity: the live auth context (backed by
  // /auth/me), NOT a separate localStorage copy. The old localStorage read
  // showed "guest" whenever the session came from a persisted cookie rather
  // than an in-tab login(), since only login() wrote 'assistant-user'.
  const { user, logout: authLogout } = useAuth();
  const [signOutFailed, setSignOutFailed] = useState(false);

  // Search state
  const [searchQuery, setSearchQuery] = useState('');
  const [debouncedQuery, setDebouncedQuery] = useState('');
  const [showResults, setShowResults] = useState(false);
  // The menu's actions (add a to-do) are offered as soon as anything is typed.
  const [actionsOpen, setActionsOpen] = useState(false);
  const pageOn = usePageOn();
  const todosOn = pageOn('/tasks');
  // And one line into today's note, from anywhere (the notes page's capture).
  const notesOn = pageOn('/notes');
  const qc = useQueryClient();
  const [captured, setCaptured] = useState<{ text: string; error?: boolean } | null>(null);
  useEffect(() => {
    if (!captured) return;
    const timer = setTimeout(() => setCaptured(null), captured.error ? 8000 : 3500);
    return () => clearTimeout(timer);
  }, [captured]);
  const captureToToday = async (text: string) => {
    try {
      const res = await api.post<{ id: string }>('/notes/capture', { text, date: localDay(new Date()) });
      void qc.invalidateQueries({ queryKey: ['note', res.id] });
      void qc.invalidateQueries({ queryKey: ['note-daily'] });
      void qc.invalidateQueries({ queryKey: ['notes'] });
      setCaptured({ text: 'Added to today’s note' });
    } catch (err) {
      const archived = err instanceof ApiError && err.body.code === 'archived';
      setCaptured({ text: archived ? 'Not added: today’s note is in the archive (restore it, or start a fresh one, from Today)' : `Not added to today’s note: ${err instanceof Error ? err.message : String(err)}`, error: true });
    }
  };
  const searchRef = useRef<HTMLDivElement>(null);
  const searchInputRef = useRef<HTMLInputElement>(null);
  const debounceRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  const { data: notifData, dataUpdatedAt: notifUpdatedAt, refetch: refetchNotifications } = useQuery({
    queryKey: ['notifications'],
    queryFn: () => api.get<{ notifications: Notification[] }>('/notifications'),
    refetchInterval: 30000,
  });
  const fetchNotifications = useCallback(() => {
    refetchNotifications();
  }, [refetchNotifications]);
  const needsYou = useNeedsYou();
  const waiting = needsYou.data?.items ?? [];
  const badge = [
    waiting.length > 0 && `${waiting.length} ${waiting.length === 1 ? 'needs' : 'need'} you`,
    unreadCount > 0 && `${unreadCount} unread`,
  ].filter(Boolean).join(', ');

  // Seed local notification state from each server fetch. Local state is
  // mutated in place by pushed events and mark-read actions between fetches;
  // a fresh server payload (new dataUpdatedAt) re-seeds it, matching the
  // previous wholesale-replace-on-poll behavior.
  const [seededAt, setSeededAt] = useState(0);
  if (notifData?.notifications && notifUpdatedAt !== seededAt) {
    setSeededAt(notifUpdatedAt);
    setNotifications(notifData.notifications);
    setUnreadCount(notifData.notifications.filter(n => !n.read).length);
  }

  useEffect(() => {
    const handler = (event: CustomEvent) => {
      const notif = event.detail as Notification;
      setNotifications(prev => [notif, ...prev].slice(0, 50));
      setUnreadCount(prev => prev + 1);
    };
    window.addEventListener('notification:new' as any, handler as any);
    return () => window.removeEventListener('notification:new' as any, handler as any);
  }, []);

  useEffect(() => {
    function handleClickOutside(event: MouseEvent) {
      if (dropdownRef.current && !dropdownRef.current.contains(event.target as Node)) {
        setIsProfileOpen(false);
      }
      if (notifRef.current && !notifRef.current.contains(event.target as Node)) {
        setIsNotifOpen(false);
      }
      if (searchRef.current && !searchRef.current.contains(event.target as Node)) {
        setShowResults(false);
        setActionsOpen(false);
      }
    }
    document.addEventListener('mousedown', handleClickOutside);
    return () => document.removeEventListener('mousedown', handleClickOutside);
  }, []);

  // Debounce the raw input into the value actually queried. The timer callback
  // is the only place that updates state, so no setState runs synchronously in
  // the effect body.
  const trimmedQuery = searchQuery.trim();
  useEffect(() => {
    if (debounceRef.current) clearTimeout(debounceRef.current);
    debounceRef.current = setTimeout(() => {
      setDebouncedQuery(trimmedQuery);
    }, 300);
    return () => {
      if (debounceRef.current) clearTimeout(debounceRef.current);
    };
  }, [trimmedQuery]);

  const searchEnabled = debouncedQuery.length >= 2;
  const { data: searchData, isFetching: isSearching } = useQuery({
    queryKey: ['header-search', debouncedQuery, workspaceId],
    queryFn: () =>
      api.get<{ results: SearchResult[] }>(`/search?q=${encodeURIComponent(debouncedQuery)}&limit=10`),
    enabled: searchEnabled,
  });
  const searchResults: SearchResult[] = searchEnabled ? searchData?.results ?? [] : [];

  // Open the results dropdown once a search has produced data; close it when the
  // query is too short to search.
  const [resultsSeenFor, setResultsSeenFor] = useState<string | null>(null);
  if (!searchEnabled && showResults) {
    setShowResults(false);
  } else if (searchEnabled && searchData && resultsSeenFor !== debouncedQuery) {
    setResultsSeenFor(debouncedQuery);
    setShowResults(true);
  }

  useEffect(() => {
    function handleKeyDown(e: KeyboardEvent) {
      if (e.key === 'Escape') {
        setShowResults(false);
        setActionsOpen(false);
        searchInputRef.current?.blur();
      }
    }
    document.addEventListener('keydown', handleKeyDown);
    return () => document.removeEventListener('keydown', handleKeyDown);
  }, []);

  const handleResultClick = (result: SearchResult) => {
    setShowResults(false);
    setSearchQuery('');
    setDebouncedQuery('');
    router.push(result.href);
  };

  const groupedResults = searchResults.reduce<Record<string, SearchResult[]>>((acc, result) => {
    if (!acc[result.type]) acc[result.type] = [];
    acc[result.type].push(result);
    return acc;
  }, {});

  const handleLogin = () => {
    router.push('/login');
    setIsProfileOpen(false);
  };

  const handleLogout = async () => {
    setSignOutFailed(false);
    try {
      await authLogout();
      setIsProfileOpen(false);
    } catch {
      setSignOutFailed(true);
    }
  };

  const markRead = async (id: string) => {
    try {
      await api.post(`/notifications/${id}/read`);
      setNotifications(prev => prev.map(n => n.id === id ? { ...n, read: true } : n));
      setUnreadCount(prev => Math.max(0, prev - 1));
    } catch {}
  };

  const markAllRead = async () => {
    try {
      await api.post('/notifications/read-all');
      setNotifications(prev => prev.map(n => ({ ...n, read: true })));
      setUnreadCount(0);
    } catch {}
  };

  return (
    <header className="workspace-desktop-header relative z-40 flex shrink-0 items-center justify-between gap-2">
      {/* Search within workspace content. */}
      <div className="workspace-search min-w-0" ref={searchRef}>
        <div className="relative">
          <Search aria-hidden="true" className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 w-3.5 h-3.5 text-on-surface-variant" />
          <input
            ref={searchInputRef}
            type="text"
            value={searchQuery}
            onChange={(e) => { setSearchQuery(e.target.value); setActionsOpen(e.target.value.trim().length > 0); }}
            onFocus={() => { if (searchResults.length > 0) setShowResults(true); if (trimmedQuery) setActionsOpen(true); }}
            aria-label="Search workspace content"
            placeholder="Search workspace content"
            className="w-full h-8 pl-7 pr-9 bg-surface-container-low border border-outline-variant/60 rounded-lg text-[13px] text-on-surface placeholder-on-surface-variant/70 focus:outline-none focus:border-primary focus:ring-0 transition-colors"
          />
          {isSearching ? (
            <Loader2 className="absolute right-2 top-1/2 -translate-y-1/2 w-3.5 h-3.5 text-on-surface-variant animate-spin" />
          ) : null}

          {(showResults || (actionsOpen && trimmedQuery && (todosOn || notesOn))) && (
            <div className="absolute top-full mt-1 w-full max-h-96 overflow-y-auto bg-surface-container border border-outline-variant rounded-lg shadow-xl z-50 animate-enter">
              {todosOn && trimmedQuery && (
                <button
                  type="button"
                  data-testid="search-add-todo"
                  onClick={() => {
                    openQuickAddTodo(trimmedQuery);
                    setSearchQuery('');
                    setDebouncedQuery('');
                    setShowResults(false);
                    setActionsOpen(false);
                  }}
                  className="w-full px-3 py-2 hover:bg-surface-container-high cursor-pointer flex items-center gap-2.5 text-left border-b border-outline-variant/30"
                >
                  <ListTodo className="w-3.5 h-3.5 text-primary shrink-0" />
                  <span className="min-w-0 flex-1 truncate text-[13px] text-on-surface">Add to-do “{trimmedQuery}”</span>
                  <span className="text-[11px] text-on-surface-variant">to-dos</span>
                </button>
              )}
              {notesOn && trimmedQuery && (
                <button
                  type="button"
                  data-testid="search-capture-note"
                  onClick={() => {
                    void captureToToday(trimmedQuery);
                    setSearchQuery('');
                    setDebouncedQuery('');
                    setShowResults(false);
                    setActionsOpen(false);
                  }}
                  className="w-full px-3 py-2 hover:bg-surface-container-high cursor-pointer flex items-center gap-2.5 text-left border-b border-outline-variant/30"
                >
                  <NotebookPen className="w-3.5 h-3.5 text-primary shrink-0" />
                  <span className="min-w-0 flex-1 truncate text-[13px] text-on-surface">Add “{trimmedQuery}” to today’s note</span>
                  <span className="text-[11px] text-on-surface-variant">notes</span>
                </button>
              )}
              {!showResults ? null : searchResults.length === 0 && !isSearching ? (
                <div className="px-3 py-6 text-center text-[12px] text-on-surface-variant">
                  -- no matches --
                </div>
              ) : (
                Object.entries(groupedResults).map(([type, items]) => {
                  const meta = SEARCH_TYPE_META[type as SearchResult['type']];
                  if (!meta) return null;
                  const Icon = meta.icon;
                  return (
                    <div key={type}>
                      <div className="flex items-center px-3 py-1.5 border-b border-outline-variant/30 bg-surface-container-low">
                        <span className="section-label text-[10px]">{meta.label}</span>
                        <span className="ml-auto text-[10px] text-outline-variant">{items.length}</span>
                      </div>
                      {items.map((result) => (
                        <button
                          key={result.id}
                          onClick={() => handleResultClick(result)}
                          className="w-full px-3 py-1.5 hover:bg-surface-container-high cursor-pointer transition-colors flex items-center gap-2.5 text-left border-l-2 border-transparent hover:border-primary"
                        >
                          <Icon className="w-3.5 h-3.5 text-on-surface-variant shrink-0" />
                          <div className="min-w-0 flex-1">
                            <p className="text-[13px] text-on-surface truncate">{result.title}</p>
                            <p className="text-[11px] text-on-surface-variant truncate">{result.subtitle}</p>
                          </div>
                        </button>
                      ))}
                    </div>
                  );
                })
              )}
            </div>
          )}
        </div>
      </div>

      {/* Right side — who else is in the space, workspace picker, notifications, profile. */}
      <div className="workspace-account ml-auto flex items-center gap-1">
        <SpacePresence />
        <WorkspacePicker />
        <WorkspaceHelp />
        <button type="button" aria-label={dark ? 'Switch to light mode' : 'Switch to dark mode'} title={dark ? 'Switch to light mode' : 'Switch to dark mode'} className="p-2 rounded-lg text-on-surface-variant hover:bg-surface-container-high cursor-pointer" onClick={() => {
          try { setTheme(dark ? 'light' : 'dark'); setThemeError(''); }
          catch { setThemeError('Could not save appearance preference.'); }
        }}>{dark ? <Sun size={17} /> : <Moon size={17} />}</button>
        {themeError && <span role="alert" className="text-error text-xs">{themeError}</span>}

        <div className="relative" ref={notifRef}>
          <button
            onClick={() => { setIsNotifOpen(!isNotifOpen); if (!isNotifOpen) { fetchNotifications(); void needsYou.refetch(); } }}
            aria-label={`Notifications${badge ? ` (${badge})` : ''}`}
            className="relative p-1.5 text-on-surface-variant hover:text-on-surface hover:bg-surface-container rounded-lg transition-colors cursor-pointer"
          >
            <Bell className="w-4 h-4" />
            {badge && (
              // What waits for you counts before what is only unread.
              <span className={cn('absolute top-0.5 right-0.5 min-w-[15px] h-3.5 text-[9px] font-bold rounded-lg flex items-center justify-center px-1 leading-none',
                waiting.length > 0 ? 'bg-error text-on-error' : 'bg-primary text-on-primary')}>
                {(waiting.length || unreadCount) > 99 ? '99+' : waiting.length || unreadCount}
              </span>
            )}
          </button>

          {isNotifOpen && (
            <div className="absolute right-0 mt-1 w-80 bg-surface-container border border-outline-variant rounded-lg shadow-xl z-50 max-h-96 flex flex-col overflow-hidden animate-enter">
              <div className="flex items-center justify-between px-3 py-2 border-b border-outline-variant/60 bg-surface-container-low">
                <span className="section-label text-[10px]">notifications</span>
                {unreadCount > 0 && (
                  <button
                    onClick={markAllRead}
                    className="text-[11px] text-primary hover:underline cursor-pointer"
                  >
                    mark all read
                  </button>
                )}
              </div>
              <div className="overflow-y-auto flex-1">
                {waiting.length > 0 && (
                  <section aria-label="Needs you" className="border-b border-outline-variant/60">
                    <p className="section-label px-3 pt-2 text-[10px]">needs you</p>
                    <NeedsYouList items={waiting} onOpen={() => setIsNotifOpen(false)} />
                  </section>
                )}
                {notifications.length === 0 ? (
                  <div className="px-3 py-8 text-center text-[12px] text-on-surface-variant">
                    -- no notifications --
                  </div>
                ) : (
                  notifications.slice(0, 20).map(notif => (
                    <button
                      key={notif.id}
                      onClick={() => { if (!notif.read) markRead(notif.id); }}
                      className={cn(
                        'w-full text-left px-3 py-2 border-b border-outline-variant/30 hover:bg-surface-container-high cursor-pointer transition-colors',
                        !notif.read && 'bg-primary-container/30'
                      )}
                    >
                      <div className="flex items-start gap-2">
                        <span
                          aria-hidden
                          className={cn(
                            'mt-1.5 shrink-0 dot',
                            notif.read ? 'dot-idle'
                              // Unread spend budgets: red when agents are paused, amber at the warning.
                              : notif.type === 'spend_budget_paused' ? 'dot-err'
                              : notif.type === 'spend_budget_warning' ? 'dot-warn'
                              : 'dot-ok dot-live text-tertiary'
                          )}
                        />
                        <div className="flex-1 min-w-0">
                          <p className="text-[13px] text-on-surface truncate">{notif.title}</p>
                          {notif.body && (
                            <p className="text-[11px] text-on-surface-variant truncate mt-0.5">{notif.body}</p>
                          )}
                          <p className="text-[10px] text-outline mt-1" suppressHydrationWarning>
                            {new Date(notif.createdAt).toLocaleTimeString()}
                          </p>
                        </div>
                      </div>
                    </button>
                  ))
                )}
              </div>
              <Link
                href="/notifications"
                onClick={() => setIsNotifOpen(false)}
                className="block px-3 py-2 text-[11px] text-primary hover:underline border-t border-outline-variant/60 bg-surface-container-low"
              >
                open inbox →
              </Link>
            </div>
          )}
        </div>

        <div className="h-5 w-px bg-outline-variant/60 mx-1" />

        <div className="relative" ref={dropdownRef}>
          <button
            aria-label={user?.username || 'Guest account'}
            onClick={() => setIsProfileOpen(!isProfileOpen)}
            className="flex items-center gap-2 px-2 py-1.5 text-on-surface-variant hover:text-on-surface rounded-lg hover:bg-surface-container cursor-pointer transition-colors"
          >
            <span
              aria-hidden
              className={cn('dot', user?.isAdmin ? 'dot-warn' : 'dot-ok')}
            />
            <div className="text-left hidden sm:block leading-tight">
              <p className="text-[12px] text-on-surface">{user?.username || 'guest'}</p>
            </div>
          </button>

          {isProfileOpen && (
            <div className="absolute right-0 mt-1 w-52 bg-surface-container border border-outline-variant rounded-lg shadow-xl py-1 z-50 animate-enter">
              {user ? (
                <>
                  <div className="px-3 py-2 border-b border-outline-variant/60 flex items-center gap-2">
                    <span
                      aria-hidden
                      className={cn('dot', user.isAdmin ? 'dot-warn' : 'dot-ok')}
                    />
                    <div className="min-w-0">
                      <p className="text-[13px] text-on-surface truncate">{user.username}</p>
                      <p className="text-[10px] text-on-surface-variant uppercase tracking-wider">
                        {user.isAdmin ? 'administrator' : 'user'}
                      </p>
                    </div>
                  </div>
                  <button
                    onClick={() => { router.push('/secrets'); setIsProfileOpen(false); }}
                    className="w-full flex items-center gap-2 px-3 py-1.5 text-[13px] text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high cursor-pointer transition-colors"
                  >
                    <KeyRound className="w-3.5 h-3.5" />
                    secrets &amp; keys
                  </button>
                  <button
                    onClick={() => { router.push('/settings'); setIsProfileOpen(false); }}
                    className="w-full flex items-center gap-2 px-3 py-1.5 text-[13px] text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high cursor-pointer transition-colors"
                  >
                    <Settings className="w-3.5 h-3.5" />
                    settings
                  </button>
                  <button
                    onClick={() => { setReporting(true); setIsProfileOpen(false); }}
                    className="w-full flex items-center gap-2 px-3 py-1.5 text-[13px] text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high cursor-pointer transition-colors"
                  >
                    <Bug className="w-3.5 h-3.5" />
                    report a problem
                  </button>
                  <div className="border-t border-outline-variant/60 mt-1 pt-1">
                    <button
                      onClick={handleLogout}
                      className="w-full flex items-center gap-2 px-3 py-1.5 text-[13px] text-error hover:bg-error-container cursor-pointer transition-colors"
                    >
                      <LogOut className="w-3.5 h-3.5" />
                      sign out
                    </button>
                    {signOutFailed && (
                      <p role="alert" className="px-3 py-1.5 text-xs text-error">
                        The server did not answer. You are still signed in; try again.
                      </p>
                    )}
                  </div>
                </>
              ) : (
                <>
                  <div className="px-3 py-2 border-b border-outline-variant/60">
                    <p className="text-[12px] text-on-surface-variant">not signed in</p>
                  </div>
                  <button
                    onClick={handleLogin}
                    className="w-full flex items-center gap-2 px-3 py-1.5 text-[13px] text-primary hover:bg-primary-container cursor-pointer transition-colors"
                  >
                    <User className="w-3.5 h-3.5" />
                    sign in
                  </button>
                </>
              )}
            </div>
          )}
        </div>
      </div>
    {reporting && <ReportProblem onClose={() => setReporting(false)} />}
    {captured && (
        <Portal>
          <div className="fixed inset-x-0 bottom-4 z-50 flex justify-center px-4 pointer-events-none">
            <div role={captured.error ? 'alert' : 'status'} className={cn('pointer-events-auto rounded-lg px-4 py-2.5 text-sm shadow-lg', captured.error ? 'bg-error-container text-on-error-container' : 'border border-outline-variant/40 bg-surface-container-high text-on-surface')}>
              {captured.text}
            </div>
          </div>
        </Portal>
      )}
    </header>
  );
}
