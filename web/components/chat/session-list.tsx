'use client';

import { AlarmClock, AlarmClockOff, CircleCheck, Code2, GitPullRequest, Globe, Hash, MessageSquare, MoreHorizontal, Pencil, Pin, PinOff, Plus, RotateCcw, Search, Smartphone, Trash2 } from 'lucide-react';
import { type ReactNode, useEffect, useRef, useState } from 'react';
import { cn } from '@/lib/utils';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { pullRequestLabel, type SessionPullRequest } from './session-pull-requests';

export interface SessionInfo {
  id: string;
  title: string;
  updatedAt: string;
  messageCount: number;
  tokenCount: number;
  status: string;
  devMode?: boolean;
  projectName?: string;
  channelType?: string;
  protectionLevel?: number;
  previousCompanion?: boolean;
  /** Kept by the user — never auto-deleted by the retention sweep. */
  pinned?: boolean;
  /** Set aside until then. */
  snoozedUntil?: string | null;
  /** When the user was done with it; a new message clears it. */
  settledAt?: string | null;
}

/** What the menu sends to set a session aside, or to bring it back. */
export type SessionLifecycle = { snoozedUntil: string | null } | { settled: boolean };

const SESSION_FILTERS = {
  all: 'All sessions',
  working: 'Working',
  needsYou: 'Needs you',
  blocked: 'Blocked',
  paused: 'Paused',
  queued: 'Queued',
  failed: 'Failed',
  saved: 'Saved',
} as const;

type SessionFilter = keyof typeof SESSION_FILTERS;
export type SessionListStatus = Exclude<SessionFilter, 'all' | 'saved'>;

interface SessionListProps {
  sessions: SessionInfo[];
  activeSessionId: string | null;
  statuses?: ReadonlyMap<string, SessionListStatus>;
  onSelect: (id: string) => void;
  onCreate?: () => void;
  onDelete?: (id: string) => void;
  onRename?: (id: string, title: string) => void;
  onTogglePin?: (id: string, pinned: boolean) => void;
  onLifecycle?: (id: string, change: SessionLifecycle) => void;
  /** The linked pull requests, by session. */
  pullRequests?: ReadonlyMap<string, SessionPullRequest[]>;
  /** Open a session's pull requests, to read, link and unlink them. */
  onPullRequests?: (id: string) => void;
  /** Idle days before an unkept session is auto-deleted (0 = never). */
  retentionDays?: number;
  /** What a search finds beyond the names; `listed` are the sessions shown for it already. */
  matches?: (query: string, listed: ReadonlySet<string>) => ReactNode;
}

function getTimeGroup(dateStr: string): string {
  const date = new Date(dateStr);
  const now = new Date();

  const startOfToday = new Date(now.getFullYear(), now.getMonth(), now.getDate());
  const startOfYesterday = new Date(startOfToday);
  startOfYesterday.setDate(startOfYesterday.getDate() - 1);
  const startOfWeek = new Date(startOfToday);
  startOfWeek.setDate(startOfWeek.getDate() - startOfWeek.getDay());

  if (date >= startOfToday) return 'Today';
  if (date >= startOfYesterday) return 'Yesterday';
  if (date >= startOfWeek) return 'This Week';
  return 'Older';
}

function timeAgo(dateStr: string): string {
  const date = new Date(dateStr);
  const now = new Date();
  const diffMs = now.getTime() - date.getTime();
  const diffSec = Math.floor(diffMs / 1000);
  const diffMin = Math.floor(diffSec / 60);
  const diffHour = Math.floor(diffMin / 60);
  const diffDay = Math.floor(diffHour / 24);
  const diffWeek = Math.floor(diffDay / 7);

  if (diffSec < 60) return 'now';
  if (diffMin < 60) return `${diffMin}m`;
  if (diffHour < 24) return `${diffHour}h`;
  if (diffDay < 7) return `${diffDay}d`;
  if (diffWeek < 52) return `${diffWeek}w`;
  return `${Math.floor(diffDay / 365)}y`;
}

const KEPT_GROUP = 'Kept';
const SNOOZED_GROUP = 'Snoozed';
const SETTLED_GROUP = 'Settled';
const GROUP_ORDER = [KEPT_GROUP, 'Today', 'Yesterday', 'This Week', 'Older', SNOOZED_GROUP, SETTLED_GROUP];
/** Folded until opened, searched or filtered. */
const FOLDED = new Set([SNOOZED_GROUP, SETTLED_GROUP]);
/** An unkept session with nothing going on settles by itself after this long. */
const SETTLES_AFTER_MS = 7 * 24 * 60 * 60 * 1000;

const isSnoozed = (session: SessionInfo) => !!session.snoozedUntil && Date.parse(session.snoozedUntil) > Date.now();

function groupOf(session: SessionInfo, status: SessionListStatus | undefined): string {
  // What asks you something is never out of sight.
  const asks = status === 'needsYou';
  if (isSnoozed(session) && !asks) return SNOOZED_GROUP;
  if (session.pinned) return KEPT_GROUP;
  if (session.settledAt && !asks) return SETTLED_GROUP;
  if (!status && Date.now() - Date.parse(session.updatedAt) > SETTLES_AFTER_MS) return SETTLED_GROUP;
  return getTimeGroup(session.updatedAt);
}

/** 8:00 local, so many days from now. */
function morning(days: number): string {
  const at = new Date();
  at.setDate(at.getDate() + days);
  at.setHours(8, 0, 0, 0);
  return at.toISOString();
}

export function SessionList({
  sessions,
  activeSessionId,
  statuses,
  onSelect,
  onCreate,
  onDelete,
  onRename,
  onTogglePin,
  onLifecycle,
  pullRequests,
  onPullRequests,
  retentionDays,
  matches,
}: SessionListProps) {
  const [opened, setOpened] = useState<ReadonlySet<string>>(new Set());
  const density = useWorkspaceLayout(state => state.sessionDensity);
  const compact = density === 'compact';
  const [filter, setFilter] = useState<SessionFilter>('all');
  const [search, setSearch] = useState('');
  const [menuOpenId, setMenuOpenId] = useState<string | null>(null);
  const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
  const [renamingId, setRenamingId] = useState<string | null>(null);
  const [renameValue, setRenameValue] = useState('');
  const searchInputRef = useRef<HTMLInputElement>(null);
  const renameInputRef = useRef<HTMLInputElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  // Close menu on outside click
  useEffect(() => {
    function handleClickOutside(e: MouseEvent) {
      if (menuRef.current && !menuRef.current.contains(e.target as Node)) {
        setMenuOpenId(null);
        setConfirmDeleteId(null);
      }
    }
    document.addEventListener('mousedown', handleClickOutside);
    return () => document.removeEventListener('mousedown', handleClickOutside);
  }, []);

  useEffect(() => { searchInputRef.current?.focus(); }, []);

  // Focus rename input when entering rename mode
  useEffect(() => {
    if (renamingId && renameInputRef.current) {
      renameInputRef.current.focus();
      renameInputRef.current.select();
    }
  }, [renamingId]);

  const query = search.trim().toLowerCase();
  const filtered = sessions.filter(session => {
    const matchesText = session.title.toLowerCase().includes(query)
      || [session.projectName, session.channelType].some(value => value?.toLowerCase().includes(query));
    return matchesText && (filter === 'all'
      || (filter === 'saved' ? session.pinned : statuses?.get(session.id) === filter));
  });

  const grouped: Record<string, SessionInfo[]> = {};
  for (const session of filtered) (grouped[groupOf(session, statuses?.get(session.id))] ??= []).push(session);
  const searching = filter !== 'all' || query !== '';
  const isOpen = (group: string) => !FOLDED.has(group) || searching || opened.has(group)
    || grouped[group].some((session) => session.id === activeSessionId);
  const toggle = (group: string) => setOpened((previous) => {
    const next = new Set(previous);
    if (!next.delete(group)) next.add(group);
    return next;
  });
  const setAside = (id: string, change: SessionLifecycle) => {
    onLifecycle?.(id, change);
    setMenuOpenId(null);
  };
  const action = 'flex w-full items-center gap-2 px-2.5 py-1 text-[12px] text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer';

  const handleStartRename = (session: SessionInfo) => {
    setRenamingId(session.id);
    setRenameValue(session.title);
    setMenuOpenId(null);
  };

  const handleFinishRename = () => {
    if (renamingId && renameValue.trim()) {
      onRename?.(renamingId, renameValue.trim());
    }
    setRenamingId(null);
    setRenameValue('');
  };

  const handleDeleteClick = (id: string) => {
    if (confirmDeleteId === id) {
      onDelete?.(id);
      setConfirmDeleteId(null);
      setMenuOpenId(null);
    } else {
      setConfirmDeleteId(id);
    }
  };

  return (
    <div className="flex h-full flex-col bg-surface-container-lowest font-sans">
      <div className="flex items-center justify-between border-b border-outline-variant/60 px-3 py-2">
        <h2 className="text-sm font-semibold">Sessions</h2>
        <div className="flex items-center gap-1">
          {onCreate && <button type="button"
            onClick={onCreate}
            className="inline-flex items-center gap-1 rounded-xs px-2 py-0.5 text-[11px] border border-primary/60 bg-primary-container/40 text-primary hover:bg-primary-container transition-colors cursor-pointer"
          >
            <Plus className="h-3 w-3" />
            New session
          </button>}
        </div>
      </div>

      <div className="px-2 py-2 border-b border-outline-variant/60">
        <div className="relative">
          <Search className="absolute left-2 top-1/2 h-3 w-3 -translate-y-1/2 text-on-surface-variant" />
          <input
            type="search" ref={searchInputRef}
            aria-label="Search sessions"
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="search…"
            className="w-full rounded-xs py-1 pl-7 pr-2 text-[12px] bg-surface-container-low border border-outline-variant/60 text-on-surface placeholder:text-on-surface-variant focus:outline-none focus:border-primary transition-colors"
          />
        </div>
        <select aria-label="Filter sessions" value={filter}
          onChange={event => setFilter(event.target.value as SessionFilter)}
          className="mt-2 w-full rounded-md border border-outline-variant/60 bg-surface-container-low px-2 py-1 text-xs">
          {Object.entries(SESSION_FILTERS).map(([value, name]) => <option key={value} value={value}>{name}</option>)}
        </select>
      </div>

      {retentionDays != null && retentionDays > 0 && (
        <div className="px-3 py-1 border-b border-outline-variant/60 text-[10px] text-on-surface-variant">
          idle sessions are deleted after {retentionDays}d · <Pin className="inline h-2.5 w-2.5" /> keep to save
        </div>
      )}

      {/* Session list */}
      <div className="flex-1 overflow-y-auto px-2 pb-2">
        {Object.keys(grouped).length === 0 && (
          <div className="px-3 py-8 text-center text-xs text-on-surface-variant">
            {(filter !== 'all' || query) ? 'No session names match your search or filter.' : 'No sessions found'}
          </div>
        )}

        {GROUP_ORDER.filter((g) => grouped[g]).map((group) => (
          <div key={group} className="mt-1 first:mt-0">
            {FOLDED.has(group) ? (
              <button type="button" aria-expanded={isOpen(group)} onClick={() => toggle(group)}
                className="flex w-full items-center gap-1.5 rounded-xs px-2 py-1 text-[10px] uppercase tracking-wider text-on-surface-variant hover:bg-surface-container-low cursor-pointer">
                {group} <span className="tabular-nums">{grouped[group].length}</span>
              </button>
            ) : (
              <div className="px-2 py-1 text-[10px] uppercase tracking-wider text-on-surface-variant flex items-center gap-1.5">
                {group}
              </div>
            )}

            <div>
              {isOpen(group) && grouped[group].map((session) => {
                const isActive = session.id === activeSessionId;
                const isRenaming = renamingId === session.id;
                const status = statuses?.get(session.id);
                const linked = pullRequests?.get(session.id);
                const pull = linked?.length ? pullRequestLabel(linked) : null;

                return (
                  <div
                    key={session.id}
                    data-session-density={density}
                    className={cn(
                      'group relative rounded-lg px-2 cursor-pointer transition-colors border-l-2',
                      compact ? 'my-0.5 py-1' : 'my-1 py-2.5',
                      isActive
                        ? 'border-l-primary bg-primary-container/30'
                        : 'border-l-transparent hover:border-l-outline-variant hover:bg-surface-container-low'
                    )}
                  >
                    <div className="flex items-start justify-between gap-2">
                      {isRenaming ? (
                        <div className="min-w-0 flex-1">
                          <input
                            ref={renameInputRef}
                            type="text"
                            value={renameValue}
                            onChange={(e) => setRenameValue(e.target.value)}
                            onBlur={handleFinishRename}
                            onKeyDown={(e) => {
                              if (e.key === 'Enter') handleFinishRename();
                              if (e.key === 'Escape') {
                                setRenamingId(null);
                                setRenameValue('');
                              }
                            }}
                            onClick={(e) => e.stopPropagation()}
                            className="w-full rounded-xs px-1.5 py-0.5 text-[13px] bg-surface-container-low border border-primary text-on-surface focus:outline-none"
                          />
                        </div>
                      ) : (
                        <button
                          type="button"
                          data-session-id={session.id}
                          aria-current={isActive ? 'page' : undefined}
                          onClick={() => onSelect(session.id)}
                          className="min-w-0 flex-1 rounded-xs text-left focus-visible:outline-2 focus-visible:outline-primary focus-visible:outline-offset-2"
                        >
                          <span className="sr-only">Open conversation </span>
                          <p
                            className={cn(
                              'truncate text-[13px]',
                              isActive ? 'text-on-surface' : 'text-on-surface-variant'
                            )}
                          >
                            {session.title}
                          </p>

                          <div className={cn("flex flex-wrap items-center gap-x-2 gap-y-0.5 text-[10px] text-on-surface-variant", !compact && "mt-0.5")}>
                          {status && <span className={status === 'failed' || status === 'blocked' || status === 'needsYou' ? 'font-medium text-warning' : 'font-medium text-primary'}>
                            {SESSION_FILTERS[status]}
                          </span>}
                          {!compact && session.channelType && session.channelType !== 'webchat' && session.channelType !== 'api' && (
                            <span className="inline-flex items-center gap-0.5 text-primary" title={session.channelType}>
                              {session.channelType === 'telegram' ? <Smartphone className="h-2.5 w-2.5" /> :
                               session.channelType === 'slack' || session.channelType === 'discord' || session.channelType === 'mattermost' ? <Hash className="h-2.5 w-2.5" /> :
                               <Globe className="h-2.5 w-2.5" />}
                              {session.channelType}
                            </span>
                          )}
                          {!compact && session.devMode && (
                            <span className="inline-flex items-center gap-0.5 text-tertiary" title={session.projectName}>
                              <Code2 className="h-2.5 w-2.5" />
                              {session.projectName || 'dev'}
                            </span>
                          )}
                          {!compact && <span className="inline-flex items-center gap-0.5 tabular-nums">
                            <MessageSquare className="h-2.5 w-2.5" />
                            {session.messageCount}
                          </span>}
                          <span>· {timeAgo(session.updatedAt)}</span>
                          {pull && (
                            <span className={cn('inline-flex items-center gap-0.5', pull.problem && 'font-medium text-warning')} title={pull.problem ?? undefined}>
                              <GitPullRequest className="h-2.5 w-2.5" />
                              {pull.text}
                            </span>
                          )}
                          {group === SNOOZED_GROUP && session.snoozedUntil && (
                            <span>· until {new Date(session.snoozedUntil).toLocaleString(undefined, { weekday: 'short', hour: 'numeric', minute: '2-digit' })}</span>
                          )}
                          {session.pinned && (
                            <span className="inline-flex items-center text-primary" title="Kept — never auto-deleted">
                              <Pin className="h-2.5 w-2.5" />
                            </span>
                          )}
                          </div>
                        </button>
                      )}

                      {!isRenaming && (onRename || onTogglePin || onLifecycle || onPullRequests || onDelete) && (
                        <button
                          onClick={(e) => {
                            e.stopPropagation();
                            setMenuOpenId(menuOpenId === session.id ? null : session.id);
                            setConfirmDeleteId(null);
                          }}
                          aria-label="Session actions"
                          className={cn(
                            'mt-0.5 rounded-xs p-0.5 text-on-surface-variant transition-opacity hover:bg-surface-container hover:text-on-surface',
                            menuOpenId === session.id ? 'opacity-100' : 'opacity-0 group-hover:opacity-100 focus:opacity-100'
                          )}
                        >
                          <MoreHorizontal className="h-3 w-3" />
                        </button>
                      )}
                    </div>

                    {/* Dropdown menu */}
                    {menuOpenId === session.id && (
                      <div
                        ref={menuRef}
                        className="absolute right-2 top-8 z-10 min-w-[120px] rounded-xs py-1 bg-surface-container border border-outline-variant shadow-xl"
                      >
                        {onRename && <button type="button"
                          onClick={(e) => {
                            e.stopPropagation();
                            handleStartRename(session);
                          }}
                          className="flex w-full items-center gap-2 px-2.5 py-1 text-[12px] text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer"
                        >
                          <Pencil className="h-3 w-3" />
                          rename
                        </button>}
                        {onTogglePin && (
                          <button
                            onClick={(e) => {
                              e.stopPropagation();
                              onTogglePin(session.id, !session.pinned);
                              setMenuOpenId(null);
                            }}
                            title={session.pinned ? 'Allow automatic deletion again' : 'Never delete this session automatically'}
                            className="flex w-full items-center gap-2 px-2.5 py-1 text-[12px] text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer"
                          >
                            {session.pinned ? <PinOff className="h-3 w-3" /> : <Pin className="h-3 w-3" />}
                            {session.pinned ? 'unkeep' : 'keep'}
                          </button>
                        )}
                        {onLifecycle && (isSnoozed(session) ? (
                          <button type="button" className={action} onClick={(e) => { e.stopPropagation(); setAside(session.id, { snoozedUntil: null }); }}>
                            <AlarmClockOff className="h-3 w-3" />
                            wake
                          </button>
                        ) : (
                          <>
                            <button type="button" className={action} onClick={(e) => { e.stopPropagation(); setAside(session.id, { snoozedUntil: morning(1) }); }}>
                              <AlarmClock className="h-3 w-3" />
                              snooze until tomorrow
                            </button>
                            <button type="button" className={action} onClick={(e) => { e.stopPropagation(); setAside(session.id, { snoozedUntil: morning(7) }); }}>
                              <AlarmClock className="h-3 w-3" />
                              snooze a week
                            </button>
                          </>
                        ))}
                        {/* A kept session stays where it is, so it is not settled. */}
                        {onLifecycle && !session.pinned && (group === SETTLED_GROUP ? (
                          <button type="button" className={action} onClick={(e) => { e.stopPropagation(); setAside(session.id, { settled: false }); }}>
                            <RotateCcw className="h-3 w-3" />
                            reopen
                          </button>
                        ) : (
                          <button type="button" className={action} title="Done with it; a new message brings it back" onClick={(e) => { e.stopPropagation(); setAside(session.id, { settled: true }); }}>
                            <CircleCheck className="h-3 w-3" />
                            settle
                          </button>
                        ))}
                        {onPullRequests && <button type="button" className={action}
                          onClick={(e) => { e.stopPropagation(); onPullRequests(session.id); setMenuOpenId(null); }}>
                          <GitPullRequest className="h-3 w-3" />
                          pull requests
                        </button>}
                        {onDelete && <button type="button"
                          onClick={(e) => {
                            e.stopPropagation();
                            handleDeleteClick(session.id);
                          }}
                          className={cn(
                            'flex w-full items-center gap-2 px-2.5 py-1 text-[12px] cursor-pointer hover:bg-error-container/40',
                            confirmDeleteId === session.id ? 'text-error' : 'text-on-surface-variant hover:text-error',
                          )}
                        >
                          <Trash2 className="h-3 w-3" />
                          {confirmDeleteId === session.id ? '! confirm?' : 'delete'}
                        </button>}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>
          </div>
        ))}
        {query && matches?.(search.trim(), new Set(filtered.map(session => session.id)))}
      </div>
    </div>
  );
}
