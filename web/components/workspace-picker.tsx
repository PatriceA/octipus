'use client';

import { Archive, Briefcase, Check, ChevronDown, Globe, Link2, Pencil, Plus, Search, Send, Settings, SlidersHorizontal, Trash2, Users, UsersRound, type LucideIcon } from 'lucide-react';
import { useRouter } from 'next/navigation';
import { useEffect, useLayoutEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type ReactNode } from 'react';
import { useWorkspaceOverview } from '@/hooks/useWorkspaceOverview';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { byRecentUse, useRecentWorkspaces } from '@/lib/recent-workspaces';
import { overlayOpen } from '@/lib/shortcut-guard';
import { cn } from '@/lib/utils';
import { type SpaceRole, useWorkspace } from '@/lib/workspace-context';
import { moveNoteDrafts } from '@/lib/note-drafts';
import { DeleteWorkspaceDialog, PendingDeletions } from './workspace-delete';

/** A member's role in a space, as a small badge (owner stands out). */
export function RoleBadge({ role }: { role: SpaceRole }) {
  return (
    <span
      data-testid="role-badge"
      className={cn(
        'px-1 py-px rounded-xs border text-[10px] leading-none lowercase shrink-0',
        role === 'owner' ? 'border-primary/50 text-primary' : 'border-outline-variant/60 text-on-surface-variant',
      )}
    >
      {role}
    </span>
  );
}

const sectionHead = 'flex items-center gap-1.5 text-[10px] uppercase tracking-wider text-on-surface-variant px-3 pt-2 pb-1 border-b border-outline-variant/40 bg-surface-container-low';
const listAction = 'w-full flex items-center gap-2 px-3 py-2 sm:py-1.5 text-[12px] text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high cursor-pointer transition-colors';

interface Counts { needsYou: number | null; working: number | null }

/** One workspace in the list; `action` stays reachable by keyboard and touch. */
function Row({ name, note, icon: Icon, active, counts, badge, action, onSelect }: {
  name: string; note: ReactNode; icon: LucideIcon; active: boolean; counts?: Counts;
  badge?: ReactNode; action?: ReactNode; onSelect: () => void;
}) {
  return (
    <li className={cn(
      'flex items-center gap-1 pl-2 pr-2 border-l-2 border-transparent hover:bg-surface-container-high hover:border-primary transition-colors',
      active && 'border-primary bg-primary-container/30',
    )}>
      <button type="button" data-workspace-option aria-current={active || undefined} onClick={onSelect}
        className="flex items-center gap-2 min-w-0 flex-1 py-2 sm:py-1.5 cursor-pointer text-left">
        <Icon aria-hidden className="w-3.5 h-3.5 text-on-surface-variant shrink-0" />
        <span className="min-w-0 flex-1">
          <span className="block text-[13px] text-on-surface truncate">{name}</span>
          <span className="flex items-center gap-1 text-[11px] text-on-surface-variant truncate">{note}</span>
        </span>
        {!!counts?.working && <span className="shrink-0 text-[11px] text-on-surface-variant">{counts.working} working</span>}
        {!!counts?.needsYou && <span className="shrink-0 rounded-full border border-warning/50 bg-warning-container/40 px-1.5 py-px text-[11px] font-semibold text-on-surface">
          {counts.needsYou} {counts.needsYou === 1 ? 'needs' : 'need'} you
        </span>}
        {badge}
        {active && <Check aria-hidden className="w-3.5 h-3.5 text-primary shrink-0" />}
      </button>
      {action}
    </li>
  );
}

export function WorkspacePicker() {
  const router = useRouter();
  const { user, isAuthenticated } = useAuth();
  const { workspaces, spaces, remoteSpaces, activeWorkspace, switchWorkspace, dismissNotice, disabled, isLoading, createWorkspace, createSpace, refresh } =
    useWorkspace();
  const [isOpen, setIsOpen] = useState(false);
  const [showCreate, setShowCreate] = useState(false);
  // "New shared space": just a name; the creator becomes its owner.
  const [showCreateSpace, setShowCreateSpace] = useState(false);
  const [draftSpaceName, setDraftSpaceName] = useState('');
  const [draftSlug, setDraftSlug] = useState('');
  const [draftName, setDraftName] = useState('');
  const [createError, setCreateError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);
  // Transfer-ownership state: which workspace is being transferred, who
  // it goes to, and the last error if any.
  const [transferTarget, setTransferTarget] = useState<{ id: string; slug: string; name: string } | null>(null);
  const [transferUsername, setTransferUsername] = useState('');
  const [transferError, setTransferError] = useState<string | null>(null);
  const [transferring, setTransferring] = useState(false);
  // Renaming the selected workspace.
  const [renameName, setRenameName] = useState<string | null>(null);
  const [renameError, setRenameError] = useState<string | null>(null);
  const [deleting, setDeleting] = useState<{ id: string; name: string } | null>(null);
  const [filter, setFilter] = useState('');
  const ref = useRef<HTMLDivElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const search = useRef<HTMLInputElement>(null);

  const available = isAuthenticated && !disabled;
  const overview = useWorkspaceOverview(available);
  const userId = user?.id;
  const recent = useRecentWorkspaces(state => userId ? state.users[userId] : undefined);
  const remember = useRecentWorkspaces(state => state.remember);
  const activeId = activeWorkspace?.id;
  useEffect(() => {
    if (userId && activeId) remember(userId, activeId);
  }, [userId, activeId, remember]);

  const { refresh: refreshCounts } = overview;
  function open() {
    setFilter('');
    setIsOpen(true);
    refreshCounts();
  }
  function closeForms() {
    setShowCreate(false);
    setShowCreateSpace(false);
    setTransferTarget(null);
    setTransferError(null);
    setRenameName(null);
    setRenameError(null);
    setCreateError(null);
  }
  function close() {
    setIsOpen(false);
    closeForms();
    button.current?.focus();
  }

  const listShown = isOpen && !transferTarget && !showCreate && !showCreateSpace && renameName === null;
  // A touch screen would cover the list with its keyboard, unless a real one opened it.
  const byShortcut = useRef(false);
  useLayoutEffect(() => {
    if (!listShown) return;
    if (byShortcut.current || !window.matchMedia('(pointer: coarse)').matches) search.current?.focus();
    else ref.current?.querySelector<HTMLElement>('[role="dialog"]')?.focus();
  }, [listShown]);

  // Bars above the header move the button down. A new function each time, so
  // that it is measured again when one comes or goes.
  const belowButton = (panel: HTMLDivElement | null) => {
    if (panel && button.current) panel.style.setProperty('--below', `${button.current.getBoundingClientRect().bottom}px`);
  };
  const byKey = useRef(() => {});
  useEffect(() => { byKey.current = () => {
    if (!available || (!isOpen && overlayOpen())) return;
    byShortcut.current = true;
    closeForms();
    if (!isOpen) open();
    search.current?.focus();
  }; });
  useEffect(() => {
    // Ctrl or Cmd + Shift + O. With a modifier it types nothing, so it also works from a text field.
    function onKey(event: KeyboardEvent) {
      if (event.defaultPrevented || event.repeat || event.isComposing || event.altKey || !event.shiftKey
        || (!event.ctrlKey && !event.metaKey) || event.key.toLowerCase() !== 'o') return;
      event.preventDefault();
      byKey.current();
    }
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);

  function onListKey(event: ReactKeyboardEvent) {
    if (event.nativeEvent.isComposing) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      close();
      return;
    }
    if (!listShown || !['ArrowDown', 'ArrowUp'].includes(event.key)) return;
    const options = [...(ref.current?.querySelectorAll<HTMLElement>('[data-workspace-option]') ?? [])];
    if (!options.length) return;
    event.preventDefault();
    const at = options.indexOf(document.activeElement as HTMLElement);
    if (event.key === 'ArrowUp' && at <= 0) search.current?.focus();
    else options[event.key === 'ArrowUp' ? at - 1 : Math.min(at + 1, options.length - 1)].focus();
  }

  useEffect(() => {
    function onClick(e: MouseEvent) {
      if (ref.current && !ref.current.contains(e.target as Node)) {
        setIsOpen(false);
        closeForms();
      }
    }
    document.addEventListener('mousedown', onClick);
    return () => document.removeEventListener('mousedown', onClick);
  }, []);

  const handleTransfer = async () => {
    if (!transferTarget || !transferUsername.trim()) return;
    setTransferring(true);
    setTransferError(null);
    try {
      await api.post(`/me/workspaces/${transferTarget.id}/transfer`, {
        recipientUsername: transferUsername.trim(),
      });
      // It is not the user's any more: nothing may name it from here on.
      const others = workspaces.filter((w) => w.id !== transferTarget.id);
      const next = others.find((w) => w.isDefault) ?? others[0];
      if (next) {
        moveNoteDrafts(transferTarget.id, next.id);
        switchWorkspace(next.id);
      }
      // A read on its way during the transfer may have been refused.
      dismissNotice();
      await refresh();
      setTransferTarget(null);
      setTransferUsername('');
    } catch (err) {
      setTransferError(err instanceof Error ? err.message : 'Transfer failed');
    } finally {
      setTransferring(false);
    }
  };

  const handleRename = async () => {
    const name = renameName?.trim();
    if (!name || activeWorkspace?.kind !== 'personal') return;
    setSubmitting(true);
    setRenameError(null);
    try {
      await api.patch(`/me/workspaces/${activeWorkspace.id}`, { name });
      await refresh();
      setRenameName(null);
    } catch (err) {
      setRenameError(err instanceof Error ? err.message : 'Failed to rename');
    } finally {
      setSubmitting(false);
    }
  };

  if (!available) return null;

  const words = filter.trim().toLowerCase();
  const pick = <T extends { id: string; name: string }>(items: T[], also: (item: T) => string = () => '') =>
    byRecentUse(items, recent).filter(item => `${item.name} ${also(item)}`.toLowerCase().includes(words));
  const shownWorkspaces = pick(workspaces, w => w.slug);
  const shownSpaces = pick(spaces);
  const shownRemote = pick(remoteSpaces.map(r => ({ ...r, name: r.spaceName })), r => r.hostBadge);
  const first = shownWorkspaces[0] ?? shownSpaces[0] ?? shownRemote[0];
  const counts = new Map(overview.data?.workspaces.map(w => [w.id, w]));
  const elsewhere = overview.data?.workspaces.reduce((sum, w) => sum + (w.id === activeId ? 0 : w.needsYou ?? 0), 0) ?? 0;
  const select = (id: string) => { switchWorkspace(id); close(); };

  // For the default workspace show the slug — it corresponds to the main
  // workspace path and is more informative than the generic "Default"
  // label. Non-default workspaces show their friendly name.
  const label = isLoading
    ? 'Loading…'
    : activeWorkspace
      ? activeWorkspace.kind === 'personal' && activeWorkspace.isDefault
        ? activeWorkspace.slug
        : activeWorkspace.name
      : 'No workspace';

  const handleCreateSpace = async () => {
    if (!draftSpaceName.trim()) return;
    setSubmitting(true);
    setCreateError(null);
    try {
      await createSpace(draftSpaceName.trim());
      setShowCreateSpace(false);
      setIsOpen(false);
      setDraftSpaceName('');
    } catch (err) {
      setCreateError(err instanceof Error ? err.message : 'Failed to create');
    } finally {
      setSubmitting(false);
    }
  };

  const handleCreate = async () => {
    if (!draftSlug.trim() || !draftName.trim()) return;
    setSubmitting(true);
    setCreateError(null);
    try {
      await createWorkspace({ slug: draftSlug.trim(), name: draftName.trim() });
      setShowCreate(false);
      setIsOpen(false);
      setDraftSlug('');
      setDraftName('');
    } catch (err) {
      setCreateError(err instanceof Error ? err.message : 'Failed to create');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="relative font-mono" ref={ref}>
      <button
        ref={button}
        type="button"
        onClick={() => { byShortcut.current = false; if (isOpen) close(); else open(); }}
        aria-haspopup="dialog"
        aria-expanded={isOpen}
        aria-keyshortcuts="Control+Shift+O Meta+Shift+O"
        className="relative flex items-center gap-1.5 px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[12px] text-on-surface hover:bg-surface-container hover:border-outline transition-colors cursor-pointer"
      >
        {/* The visible workspace stays part of the name: a label replacing it breaks voice control (WCAG 2.5.3). */}
        <span className="sr-only">Switch workspace: </span>
        {activeWorkspace?.kind === 'shared'
          ? <UsersRound className="w-3.5 h-3.5 shrink-0 text-on-surface-variant" />
          : activeWorkspace?.kind === 'remote'
            ? <Globe className="w-3.5 h-3.5 shrink-0 text-on-surface-variant" />
            : <Briefcase className="w-3.5 h-3.5 shrink-0 text-on-surface-variant" />}
        <span className="min-w-0 max-w-[140px] truncate">{label}</span>
        {activeWorkspace?.kind === 'remote' && <span className="text-[10px] text-outline-variant" data-testid="picker-host-badge">{activeWorkspace.hostBadge}</span>}
        {(activeWorkspace?.kind === 'shared' || activeWorkspace?.kind === 'remote') && <RoleBadge role={activeWorkspace.role} />}
        {elsewhere > 0 && <span data-testid="needs-you-elsewhere" title={`${elsewhere} waiting for you in other workspaces`}
          className="min-w-4 shrink-0 rounded-full bg-primary px-1 text-center text-[10px] font-bold leading-4 text-on-primary">
          <span aria-hidden>{elsewhere > 99 ? '99+' : elsewhere}</span>
          <span className="sr-only">, {elsewhere} waiting for you in other workspaces</span>
        </span>}
        <ChevronDown aria-hidden className="w-3 h-3 shrink-0 text-on-surface-variant" />
      </button>

      {isOpen && (
        <div role="dialog" aria-label="Workspaces" tabIndex={-1} onKeyDown={onListKey} ref={belowButton}
          className="fixed inset-x-2 top-[calc(var(--below)+0.25rem)] z-50 flex max-h-[calc(100dvh-var(--below)-0.75rem)] flex-col overflow-hidden rounded-xs border border-outline-variant bg-surface-container shadow-xl focus:outline-none sm:absolute sm:inset-x-auto sm:right-0 sm:top-full sm:mt-1 sm:w-80">
          {renameName !== null ? (
            <form className="p-3 space-y-2.5" onSubmit={(e) => { e.preventDefault(); void handleRename(); }}>
              <label htmlFor="rename-workspace" className="block text-[12px] text-on-surface">rename workspace</label>
              <input
                id="rename-workspace"
                type="text"
                value={renameName}
                onChange={(e) => setRenameName(e.target.value)}
                maxLength={120}
                autoFocus
                className="w-full px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[13px] text-on-surface focus:outline-none focus:border-primary"
              />
              {renameError && <p role="alert" className="text-[11px] text-error">! {renameError}</p>}
              <div className="flex items-center gap-2 justify-end pt-1">
                <button type="button" onClick={() => { setRenameName(null); setRenameError(null); }}
                  className="px-2 py-1 text-[12px] text-on-surface-variant hover:text-on-surface cursor-pointer">cancel</button>
                <button type="submit" disabled={submitting || !renameName.trim()}
                  className="px-2.5 py-1 text-[12px] bg-primary text-on-primary rounded-xs hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer">
                  {submitting ? 'renaming…' : '❯ rename'}
                </button>
              </div>
            </form>
          ) : transferTarget ? (
            <div className="p-3 space-y-2.5">
              <div className="text-[12px] text-on-surface flex items-center gap-1.5">
                <span className="text-primary font-bold">&gt;</span> transfer workspace
              </div>
              <p className="text-[11px] text-on-surface-variant leading-snug">
                hand <span className="text-primary">{transferTarget.slug}</span> to another
                user. sessions / documents / hooks / workspace-scoped secrets move with it.
              </p>
              <div className="space-y-1">
                <label className="text-[10px] uppercase tracking-wider text-outline-variant">
                  recipient username
                </label>
                <input
                  type="text"
                  value={transferUsername}
                  onChange={(e) => setTransferUsername(e.target.value)}
                  placeholder="alice"
                  autoFocus
                  className="w-full px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[13px] text-on-surface placeholder-outline-variant focus:outline-none focus:border-primary"
                />
              </div>
              {transferError && <p className="text-[11px] text-error">! {transferError}</p>}
              <div className="flex items-center gap-2 justify-end pt-1">
                <button
                  onClick={() => { setTransferTarget(null); setTransferError(null); setTransferUsername(''); }}
                  className="px-2 py-1 text-[12px] text-on-surface-variant hover:text-on-surface cursor-pointer"
                >
                  cancel
                </button>
                <button
                  onClick={handleTransfer}
                  disabled={transferring || !transferUsername.trim()}
                  className="px-2.5 py-1 text-[12px] bg-primary text-on-primary rounded-xs hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                  {transferring ? 'transferring…' : '❯ transfer'}
                </button>
              </div>
            </div>
          ) : showCreateSpace ? (
            <div className="p-3 space-y-2.5">
              <div className="text-[12px] text-on-surface flex items-center gap-1.5">
                <span className="text-primary font-bold">&gt;</span> new shared space
              </div>
              <p className="text-[11px] text-on-surface-variant leading-snug">
                notes, tasks, documents and files shared with the people you invite. you are its owner.
              </p>
              <div className="space-y-1">
                <label htmlFor="new-space-name" className="text-[10px] uppercase tracking-wider text-outline-variant">name</label>
                <input
                  id="new-space-name"
                  type="text"
                  value={draftSpaceName}
                  onChange={(e) => setDraftSpaceName(e.target.value)}
                  onKeyDown={(e) => e.key === 'Enter' && handleCreateSpace()}
                  placeholder="Launch"
                  maxLength={120}
                  autoFocus
                  className="w-full px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[13px] text-on-surface placeholder-outline-variant focus:outline-none focus:border-primary"
                />
              </div>
              {createError && <p className="text-[11px] text-error">! {createError}</p>}
              <div className="flex items-center gap-2 justify-end pt-1">
                <button
                  onClick={() => { setShowCreateSpace(false); setCreateError(null); }}
                  className="px-2 py-1 text-[12px] text-on-surface-variant hover:text-on-surface cursor-pointer"
                >
                  cancel
                </button>
                <button
                  onClick={handleCreateSpace}
                  disabled={submitting || !draftSpaceName.trim()}
                  className="px-2.5 py-1 text-[12px] bg-primary text-on-primary rounded-xs hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                  {submitting ? 'creating…' : '❯ create space'}
                </button>
              </div>
            </div>
          ) : !showCreate ? (
            <>
              <form className="flex items-center gap-2 border-b border-outline-variant/40 px-3 py-2" onSubmit={(e) => {
                e.preventDefault();
                if (words && first) select(first.id);
              }}>
                <Search aria-hidden className="w-3.5 h-3.5 shrink-0 text-on-surface-variant" />
                <input ref={search} type="search" value={filter} onChange={(e) => setFilter(e.target.value)}
                  aria-label="Find a workspace" placeholder="Find a workspace"
                  className="min-w-0 flex-1 bg-transparent text-[13px] text-on-surface placeholder-on-surface-variant focus:outline-none" />
                <kbd className="hidden sm:block text-[10px] text-on-surface-variant">Ctrl/⌘ ⇧ O</kbd>
              </form>
              <div className="min-h-0 flex-1 overflow-y-auto" data-testid="workspace-list">
                {(overview.isError || !!overview.data?.warnings.length) && <p role="status" className="px-3 py-1.5 text-[11px] text-on-surface-variant">
                  {overview.isError ? 'What needs you could not be loaded.' : 'Some counts could not be confirmed.'}{' '}
                  <button type="button" className="text-primary underline cursor-pointer" onClick={refreshCounts}>Retry</button>
                </p>}
                {!first && <p role="status" className="px-3 py-5 text-[12px] text-on-surface-variant text-center">
                  {words ? 'No workspace matches.' : '-- no workspaces --'}
                </p>}
                {shownWorkspaces.length > 0 && <>
                  <h3 className={sectionHead}>my workspaces<span className="ml-auto">{shownWorkspaces.length}</span></h3>
                  <ul data-testid="my-workspaces">
                    {shownWorkspaces.map((w) => <Row key={w.id} name={w.name} icon={Briefcase} active={w.id === activeId} counts={counts.get(w.id)}
                      note={<>{w.slug}{w.isDefault && ' [default]'}</>} onSelect={() => select(w.id)} />)}
                  </ul>
                </>}
                {/* Shared spaces: no transfer (a space has owners, not one
                    owner); each row's gear opens the space's settings. */}
                {(shownSpaces.length > 0 || !words) && <>
                  <h3 className={sectionHead}>shared spaces<span className="ml-auto">{shownSpaces.length}</span></h3>
                  <ul data-testid="shared-spaces">
                    {shownSpaces.length === 0 && <li className="px-3 py-3 text-[12px] text-on-surface-variant text-center">-- no shared spaces --</li>}
                    {shownSpaces.map((sp) => <Row key={sp.id} name={sp.name} icon={UsersRound} active={sp.id === activeId} counts={counts.get(sp.id)}
                      note={<>
                        {sp.memberCount} {sp.memberCount === 1 ? 'member' : 'members'}
                        {sp.archivedAt && <span className="inline-flex items-center gap-0.5"><Archive aria-hidden className="w-2.5 h-2.5" /> archived</span>}
                      </>}
                      badge={<RoleBadge role={sp.role} />}
                      onSelect={() => select(sp.id)}
                      action={<button type="button" title="Space settings" aria-label={`Settings for ${sp.name}`}
                        onClick={() => { router.push(`/spaces/${sp.id}/settings`); setIsOpen(false); }}
                        className="p-2 sm:p-1 rounded-xs text-on-surface-variant hover:text-primary cursor-pointer"><Settings aria-hidden className="w-3 h-3" /></button>} />)}
                  </ul>
                </>}
                {/* Spaces on other installs (federation §8.3): hosted elsewhere,
                    reached through this install; each with its host's badge. */}
                {shownRemote.length > 0 && <>
                  <h3 className={sectionHead}>on other installs<span className="ml-auto">{shownRemote.length}</span></h3>
                  <ul data-testid="remote-spaces">
                    {shownRemote.map((rs) => <Row key={rs.id} name={rs.name} icon={Globe} active={rs.id === activeId}
                      note={<span title={`hosted by ${rs.hostFingerprint}`}>hosted by {rs.hostBadge}{rs.link === 'down' && ' · not connected'}</span>}
                      badge={<RoleBadge role={rs.role} />}
                      onSelect={() => select(rs.id)}
                      action={<button type="button" title="This space on another install" aria-label={`About ${rs.name}`}
                        onClick={() => { switchWorkspace(rs.id); router.push('/spaces/remote'); setIsOpen(false); }}
                        className="p-2 sm:p-1 rounded-xs text-on-surface-variant hover:text-primary cursor-pointer"><Settings aria-hidden className="w-3 h-3" /></button>} />)}
                  </ul>
                </>}
                <PendingDeletions />
              </div>
              <div className="border-t border-outline-variant/40 py-0.5">
                {activeWorkspace?.kind === 'personal' && <>
                  <button type="button" onClick={() => { router.push('/workspace-setup'); close(); }} className={listAction}>
                    <SlidersHorizontal aria-hidden className="w-3.5 h-3.5 shrink-0" />
                    <span className="truncate">set up {activeWorkspace.name}…</span>
                  </button>
                  <button type="button" onClick={() => { setRenameName(activeWorkspace.name); setRenameError(null); }} className={listAction}>
                    <Pencil aria-hidden className="w-3.5 h-3.5 shrink-0" />
                    <span className="truncate">rename {activeWorkspace.name}…</span>
                  </button>
                  <button type="button" title="Transfer ownership" onClick={() => {
                    setTransferTarget({ id: activeWorkspace.id, slug: activeWorkspace.slug, name: activeWorkspace.name });
                    setTransferError(null);
                    setTransferUsername('');
                  }} className={listAction}>
                    <Send aria-hidden className="w-3.5 h-3.5 shrink-0" />
                    <span className="truncate">transfer {activeWorkspace.name}…</span>
                  </button>
                  {!activeWorkspace.isDefault && <button type="button" onClick={() => {
                    setDeleting({ id: activeWorkspace.id, name: activeWorkspace.name });
                    close();
                  }} className={cn(listAction, 'text-error hover:text-error')}>
                    <Trash2 aria-hidden className="w-3.5 h-3.5 shrink-0" />
                    <span className="truncate">delete {activeWorkspace.name}…</span>
                  </button>}
                </>}
                <button
                  onClick={() => { router.push('/spaces/join-remote'); setIsOpen(false); }}
                  className={listAction}
                  data-testid="join-remote-open"
                >
                  <Link2 className="w-3.5 h-3.5" />
                  join a space on another install…
                </button>
                <button
                  onClick={() => { setShowCreateSpace(true); setCreateError(null); }}
                  className={listAction}
                >
                  <UsersRound className="w-3.5 h-3.5" />
                  new shared space…
                </button>
                <button
                  onClick={() => setShowCreate(true)}
                  className={listAction}
                >
                  <Plus className="w-3.5 h-3.5" />
                  create workspace…
                </button>
                {user?.isAdmin && (
                  <button
                    onClick={() => { router.push('/admin/orgs'); setIsOpen(false); }}
                    className={listAction}
                  >
                    <Users className="w-3.5 h-3.5" />
                    manage orgs…
                  </button>
                )}
              </div>
            </>
          ) : (
            <div className="p-3 space-y-2.5">
              <div className="text-[12px] text-on-surface flex items-center gap-1.5">
                <span className="text-primary font-bold">&gt;</span> new workspace
              </div>
              <div className="space-y-1">
                <label className="text-[10px] uppercase tracking-wider text-outline-variant">slug</label>
                <input
                  type="text"
                  value={draftSlug}
                  onChange={(e) => setDraftSlug(e.target.value.toLowerCase().replace(/[^a-z0-9-]/g, ''))}
                  placeholder="my-project"
                  className="w-full px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[13px] text-on-surface placeholder-outline-variant focus:outline-none focus:border-primary"
                />
              </div>
              <div className="space-y-1">
                <label className="text-[10px] uppercase tracking-wider text-outline-variant">name</label>
                <input
                  type="text"
                  value={draftName}
                  onChange={(e) => setDraftName(e.target.value)}
                  placeholder="My Project"
                  className="w-full px-2 py-1 bg-surface-container-low border border-outline-variant/60 rounded-xs text-[13px] text-on-surface placeholder-outline-variant focus:outline-none focus:border-primary"
                />
              </div>
              {createError && <p className="text-[11px] text-error">! {createError}</p>}
              <div className="flex items-center gap-2 justify-end pt-1">
                <button
                  onClick={() => { setShowCreate(false); setCreateError(null); }}
                  className="px-2 py-1 text-[12px] text-on-surface-variant hover:text-on-surface cursor-pointer"
                >
                  cancel
                </button>
                <button
                  onClick={handleCreate}
                  disabled={submitting || !draftSlug || !draftName}
                  className="px-2.5 py-1 text-[12px] bg-primary text-on-primary rounded-xs hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed cursor-pointer"
                >
                  {submitting ? 'creating…' : '❯ create'}
                </button>
              </div>
            </div>
          )}
        </div>
      )}
      {deleting && <DeleteWorkspaceDialog key={deleting.id} workspace={deleting} onClose={() => setDeleting(null)} />}
    </div>
  );
}
