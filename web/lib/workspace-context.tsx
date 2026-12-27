'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import { api, ApiError, WORKSPACE_DENIED_EVENT, type WorkspaceDeniedDetail } from './api';
import { useAuth } from './auth-context';
import { dropChatDrafts } from './chat-drafts';
import { lastWorkspace, rememberWorkspace } from './last-workspace';
import { dropNoteDrafts, endDraftMoves, moveNoteDrafts } from './note-drafts';
import type { RemoteSpace } from './remote-spaces';
import { deletionAnswerSchema, isDeleted, type DeletionProgress, type WorkspaceDeletion } from '../../src/shared/workspace-deletion';

export interface Workspace {
  id: string;
  userId: string;
  slug: string;
  name: string;
  isDefault: boolean;
  createdAt: string;
  updatedAt: string;
}

export type SpaceRole = 'owner' | 'editor' | 'commenter' | 'viewer' | 'guest';

/** A shared space the caller is a member of (`GET /api/spaces`, `SpaceSummary` on the server). */
export interface Space {
  id: string;
  name: string;
  slug: string;
  /** The caller's role. */
  role: SpaceRole;
  memberCount: number;
  archivedAt: string | null;
  createdBy: string | null;
  createdAt: string;
  /** Who pays for the agent (`workspaces.agent_funding`, coworking spec §9.1). */
  funding: AgentFundingMode;
  /** The owner who pays for sponsored work, or null. */
  sponsorUserId: string | null;
  /** The sponsor's own model rows sponsored turns may run on. */
  sponsorModels: string[];
}

export type AgentFundingMode = 'own' | 'unattended' | 'sponsored';

/**
 * The selected workspace: one of the caller's own, a space, or a space on
 * another install (federation §8.3) — `id` is then the pointer row here,
 * never sent as `X-Octipus-Workspace`; its data comes through
 * `/api/remote-spaces/:id/...`.
 */
export type ActiveWorkspace =
  | ({ kind: 'personal' } & Workspace)
  | ({ kind: 'shared' } & Space)
  | ({ kind: 'remote'; name: string } & RemoteSpace);

/**
 * What the caller may do in the selected workspace (docs/SPACES.md → Roles).
 * In a personal workspace everything; in a space by role, and nothing but
 * reading while it is archived. The server enforces the same; this only
 * keeps the pages from offering what it would refuse.
 */
export interface WorkspaceAccess {
  /** The caller's role in the selected space; null in a personal workspace. */
  role: SpaceRole | null;
  archived: boolean;
  /** Create and edit notes, tasks, documents and files; upload. */
  canWrite: boolean;
  /** Comment on tasks. */
  canComment: boolean;
}

const PERSONAL_ACCESS: WorkspaceAccess = { role: null, archived: false, canWrite: true, canComment: true };

export function accessFor(space: Pick<Space, 'role' | 'archivedAt'>): WorkspaceAccess {
  const archived = space.archivedAt !== null;
  const writer = space.role === 'owner' || space.role === 'editor';
  return {
    role: space.role,
    archived,
    canWrite: writer && !archived,
    canComment: (writer || space.role === 'commenter' || space.role === 'guest') && !archived,
  };
}

export interface Org {
  id: string;
  slug: string;
  name: string;
  role?: string;
}

export interface WorkspaceNotice {
  /** `lost`: an access that ended, or a deletion that did not work. `moved`: a link opened another workspace. `deleted`: by the user. */
  kind: 'lost' | 'moved' | 'deleted';
  text: string;
  /** Shown on this page only. */
  page?: string;
}

/** The workspace is still there after its deletion was asked for. */
export class WorkspaceKept extends Error {
  constructor(name: string, agreed: boolean, readonly now: WorkspaceDeletion) {
    super(agreed
      ? `${name} was not deleted: some of its work did not stop in time, or the server was restarted. Part of the work may be stopped. Try again in a moment.`
      : `The server did not confirm the deletion, and ${name} is still there. Look at the list again and try once more.`);
    this.name = 'WorkspaceKept';
  }
}

/** While a deletion runs, it is asked for this often. */
const FOLLOW_MS = 1000;

/** What the server answers about the deletion of a workspace, however long it takes to reach it. */
async function deletionNow(id: string, token: string | null) {
  for (;;) {
    try {
      return deletionAnswerSchema.parse(await api.get<unknown>(`/me/workspaces/${id}/deletion`));
    } catch (err) {
      // Another workspace is selected by now, or nobody answered: that says nothing about the deletion.
      const again = !(err instanceof ApiError) || err.status >= 500 || err.status === 429 || err.body.code === 'read_scope_changed';
      if (!again || api.getToken() !== token) throw err;
      console.warn('Asking how far a deletion is failed', err);
    }
    await new Promise(resolve => setTimeout(resolve, 2 * FOLLOW_MS));
  }
}

interface WorkspaceContextValue {
  /** The caller's own workspaces. */
  workspaces: Workspace[];
  /** The shared spaces the caller is a member of. */
  spaces: Space[];
  /** The spaces the caller joined on other installs (federation §8.3). */
  remoteSpaces: RemoteSpace[];
  orgs: Org[];
  activeWorkspace: ActiveWorkspace | null;
  /**
   * The personal workspace in effect: the selected one, or the default while
   * a space is selected. Personal-only pages (secrets) use it, since the
   * server runs their routes in the default personal workspace.
   */
  personalWorkspace: Workspace | null;
  access: WorkspaceAccess;
  isLoading: boolean;
  /** True when the multi-user feature flag is off — pickers should hide. */
  disabled: boolean;
  /** What the user should be told about the selection ("You no longer have access to …"). */
  notice: WorkspaceNotice | null;
  dismissNotice: () => void;
  switchWorkspace: (id: string) => void;
  /**
   * Switch to the workspace a link is in and say so; `what` is what the link
   * opens. False, and nothing changes, when the user cannot open it or left
   * the link (`left`). Throws when the lists cannot be read.
   */
  openWorkspace: (id: string, what: string, left: AbortSignal) => Promise<boolean>;
  refresh: () => Promise<void>;
  createWorkspace: (input: { slug: string; name: string; isDefault?: boolean }) => Promise<Workspace>;
  /**
   * Delete one of the user's own workspaces as agreed to with `digest` (none:
   * that happened before), with everything in it, and go on in the default
   * one once it is gone. Throws the server's refusal, or `WorkspaceKept`. When
   * the user `left`, it says so itself how it ended.
   */
  deleteWorkspace: (workspace: { id: string; name: string }, digest: string | null, left: AbortSignal) => Promise<void>;
  /** Create a shared space (the caller becomes its owner) and switch to it. */
  createSpace: (name: string) => Promise<Space>;
}

/** That the user deleted a workspace, told where it was still selected. */
const deletionNotice = (name: string, done: boolean): WorkspaceNotice =>
  ({ kind: 'deleted', text: done ? `${name} was deleted.` : `${name} is being deleted.` });

const STORAGE_KEY = 'octipus.activeWorkspace';

/**
 * Select `id` at the next workspace load, before the provider has read the
 * list: registering with an invite link (S6) joins a space and lands in it.
 */
export function rememberWorkspaceSelection(id: string): void {
  localStorage.setItem(STORAGE_KEY, id);
}

const WorkspaceContext = createContext<WorkspaceContextValue>({
  workspaces: [],
  spaces: [],
  remoteSpaces: [],
  orgs: [],
  activeWorkspace: null,
  personalWorkspace: null,
  access: PERSONAL_ACCESS,
  isLoading: true,
  disabled: false,
  notice: null,
  dismissNotice: () => {},
  switchWorkspace: () => {},
  openWorkspace: async () => false,
  refresh: async () => {},
  createWorkspace: async () => {
    throw new Error('WorkspaceProvider missing');
  },
  deleteWorkspace: async () => {
    throw new Error('WorkspaceProvider missing');
  },
  createSpace: async () => {
    throw new Error('WorkspaceProvider missing');
  },
});

export function useWorkspace() {
  return useContext(WorkspaceContext);
}

/**
 * The active workspace's id, for query keys of workspace-scoped data
 * (`['notes', workspaceId]`): data read under one workspace is never served
 * from the cache under another.
 */
export function useWorkspaceId(): string | null {
  return useContext(WorkspaceContext).activeWorkspace?.id ?? null;
}

/**
 * The workspace of this server that requests act in: the selected one, or the
 * default while a space on another install is selected.
 */
export function useLocalWorkspaceId(): string | null {
  const { activeWorkspace, personalWorkspace } = useContext(WorkspaceContext);
  return (activeWorkspace?.kind === 'remote' ? personalWorkspace : activeWorkspace)?.id ?? null;
}

/** What the caller may do in the selected workspace. */
export function useWorkspaceAccess(): WorkspaceAccess {
  return useContext(WorkspaceContext).access;
}

export function WorkspaceProvider({ children }: { children: ReactNode }) {
  const { user, isAuthenticated, isLoading: authLoading } = useAuth();
  const userId = user?.id;
  const { pathname } = useLocation();
  const queryClient = useQueryClient();
  const [workspaces, setWorkspaces] = useState<Workspace[]>([]);
  const [spaces, setSpaces] = useState<Space[]>([]);
  const [remoteSpaces, setRemoteSpaces] = useState<RemoteSpace[]>([]);
  const [orgs, setOrgs] = useState<Org[]>([]);
  const [activeId, setActiveId] = useState<string | null>(null);
  const [isLoading, setIsLoading] = useState(true);
  /** The lists were asked for since signing in. */
  const [listed, setListed] = useState(false);
  const [disabled, setDisabled] = useState(false);
  const [notice, setNotice] = useState<WorkspaceNotice | null>(null);
  /** The workspace being deleted: that it is refused meanwhile is no news. */
  const leavingRef = useRef<string | null>(null);
  /** The selection as of the last change, for callbacks that outlive a render. */
  const activeIdRef = useRef<string | null>(null);
  /**
   * The latest `refresh` call. Only its answers are applied: a read started
   * earlier (the one signing in fires) can answer after a later one (the one
   * joining a space fires), and applying its older list would drop the
   * just-joined space and switch away from it.
   */
  const refreshSeq = useRef(0);
  const listedFor = useRef<string | undefined>(undefined);
  /** The lists as last read, for the same callbacks. */
  const listsRef = useRef({ spaces, workspaces });
  useEffect(() => {
    listsRef.current = { spaces, workspaces };
  }, [spaces, workspaces]);
  /** Pointer rows known now: a selection of one never goes out as the workspace header. */
  const remoteIdsRef = useRef<Set<string>>(new Set());

  const select = useCallback((id: string | null) => {
    // The header follows at once, before any request of the new render.
    api.setWorkspaceId(id, id && remoteIdsRef.current.has(id) ? 'remote' : 'local');
    activeIdRef.current = id;
    if (id) endDraftMoves(id);
    setActiveId(id);
    if (typeof window !== 'undefined') {
      if (id) localStorage.setItem(STORAGE_KEY, id);
      else localStorage.removeItem(STORAGE_KEY);
    }
  }, []);

  /** What was not saved in a workspace the user deleted goes with it. */
  const dropDrafts = useCallback((id: string) => {
    dropNoteDrafts(id);
    if (userId) dropChatDrafts(userId, id);
  }, [userId]);

  /**
   * Read the lists again; `prefer` is selected when it is one of them and
   * nobody `left`. False when another read or selection overtook this one.
   */
  const load = useCallback(async (prefer?: string, left?: AbortSignal): Promise<boolean> => {
    const seq = ++refreshSeq.current;
    // Nothing of the previous account stays, also when nobody signed out.
    if (!isAuthenticated || listedFor.current !== userId) {
      listedFor.current = userId;
      endDraftMoves();
      api.setWorkspaceId(null);
      activeIdRef.current = null;
      setWorkspaces([]);
      setSpaces([]);
      setRemoteSpaces([]);
      setOrgs([]);
      setActiveId(null);
      setListed(false);
      if (!isAuthenticated) {
        setIsLoading(false);
        return true;
      }
    }
    // Looking for one more workspace keeps the page that is shown.
    if (!prefer) setIsLoading(true);
    try {
      // `/me/workspaces` and `GET /spaces` answer whatever the workspace
      // header names (a removed member's client recovers through them).
      const [wsRes, orgRes, spaceRes, remoteRes] = await Promise.all([
        api.get<{ workspaces: Workspace[]; deletions?: DeletionProgress[] }>('/me/workspaces').catch((err) => {
          if (String(err?.message || '').includes('404')) {
            setDisabled(true);
            return { workspaces: [], deletions: [] };
          }
          throw err;
        }),
        api.get<{ orgs: Org[] }>('/me/orgs').catch(() => ({ orgs: [] })),
        api.get<{ spaces: Space[] }>('/spaces'),
        // Spaces on other installs: none when this install does not visit.
        api.get<{ remoteSpaces: RemoteSpace[] }>('/remote-spaces').catch((err) => {
          console.warn('Could not read the spaces on other installs', err);
          return { remoteSpaces: [] as RemoteSpace[] };
        }),
      ]);
      if (seq !== refreshSeq.current) return false;
      api.setDefaultWorkspaceId(wsRes.workspaces.find(workspace => workspace.isDefault)?.id ?? null);
      setWorkspaces(wsRes.workspaces);
      setSpaces(spaceRes.spaces);
      listsRef.current = { spaces: spaceRes.spaces, workspaces: wsRes.workspaces };
      // An install that predates federation (or a proxy) can answer without
      // the list: treat that as no spaces elsewhere rather than crashing.
      const remoteList = Array.isArray(remoteRes?.remoteSpaces) ? remoteRes.remoteSpaces : [];
      setRemoteSpaces(remoteList);
      remoteIdsRef.current = new Set(remoteList.map((r) => r.id));
      setOrgs(orgRes.orgs);
      const deletions = wsRes.deletions ?? [];
      for (const gone of deletions) if (isDeleted(gone)) dropDrafts(gone.workspaceId);

      // The selection survives a refresh while it still exists: one of the
      // caller's workspaces, or a space they are still a member of.
      const firstLoad = activeIdRef.current === null;
      const stored = activeIdRef.current ?? (typeof window !== 'undefined' ? localStorage.getItem(STORAGE_KEY) : null);
      const find = (id: string | null | undefined) =>
        wsRes.workspaces.find((w) => w.id === id) ??
        spaceRes.spaces.find((sp) => sp.id === id) ??
        remoteList.find((r) => r.id === id);
      const next =
        (prefer && !left?.aborted ? find(prefer) : undefined) ??
        find(stored) ??
        wsRes.workspaces.find((w) => w.isDefault) ??
        wsRes.workspaces[0] ??
        null;
      // The workspace selected last time is gone (deleted, or the user was
      // removed while away): say so, as during the session (below).
      if (firstLoad && stored && !find(stored)) {
        // Another account's selection says nothing, and its drafts stay its own.
        const last = userId ? lastWorkspace(userId) : null;
        const deletion = deletions.find((d) => d.workspaceId === stored);
        if (deletion) {
          setNotice(deletionNotice(last?.id === stored ? last.name : deletion.name || 'Your workspace', isDeleted(deletion)));
        } else if (last?.id === stored) {
          if (next) moveNoteDrafts(stored, next.id);
          setNotice({ kind: 'lost', text: `You no longer have access to ${last.name}` });
        }
      }
      const changed = activeIdRef.current !== null && next?.id !== activeIdRef.current;
      select(next?.id ?? null);
      if (changed) queryClient.clear();
      return true;
    } catch (error) {
      // Signing in or joining a space invalidates outstanding list reads.
      // Their cancellation must not become an unhandled bootstrap rejection.
      if (seq !== refreshSeq.current || (error instanceof ApiError && error.body.code === 'read_scope_changed')) return false;
      throw error;
    } finally {
      if (seq === refreshSeq.current) {
        setIsLoading(false);
        setListed(true);
      }
    }
  }, [isAuthenticated, userId, queryClient, select, dropDrafts]);
  const refresh = useCallback(async () => { await load(); }, [load]);

  useEffect(() => {
    if (authLoading) return;
    // Defer to a timer so the fetch's setState runs in the timer callback, not
    // synchronously in the effect body (react-hooks/set-state-in-effect).
    const t = setTimeout(refresh, 0);
    return () => clearTimeout(t);
  }, [authLoading, refresh]);

  /**
   * Switch synchronously: the API client's workspace header changes before
   * anything re-renders, then every cached query is dropped — so no request
   * leaves with the old header and no page shows the old workspace's data.
   */
  const switchWorkspace = useCallback((id: string) => {
    if (id === activeIdRef.current) return;
    select(id);
    queryClient.clear();
    setNotice(null);
  }, [queryClient, select]);

  const openWorkspace = useCallback(async (id: string, what: string, left: AbortSignal) => {
    const find = () => {
      const { spaces: known, workspaces: own } = listsRef.current;
      return own.find((w) => w.id === id) ?? known.find((sp) => sp.id === id);
    };
    // Made or joined elsewhere since the lists were read.
    while (!left.aborted && !find() && !await load(id, left));
    if (left.aborted || !find()) return false;
    switchWorkspace(id);
    setNotice({ kind: 'moved', page: window.location.pathname, text: `Switched to ${find()?.name ?? 'its workspace'} to open this ${what}.` });
    return true;
  }, [load, switchWorkspace]);

  const createWorkspace = useCallback(
    async (input: { slug: string; name: string; isDefault?: boolean }) => {
      const ws = await api.post<Workspace>('/me/workspaces', input);
      setWorkspaces((prev) => [...prev, ws]);
      switchWorkspace(ws.id);
      return ws;
    },
    [switchWorkspace],
  );

  const deleteWorkspace = useCallback(async ({ id, name }: { id: string; name: string }, digest: string | null, left: AbortSignal) => {
    const next = listsRef.current.workspaces.find((w) => w.isDefault);
    if (!next) throw new Error('Your default workspace is not known yet. Reload the page and try again.');
    const token = api.getToken();
    const leave = () => {
      if (activeIdRef.current === id) switchWorkspace(next.id);
      setNotice(deletionNotice(name, false));
    };
    left.addEventListener('abort', leave);
    leavingRef.current = id;
    try {
      let agreed = digest === null;
      if (digest !== null) {
        try {
          await api.delete(`/me/workspaces/${id}`, { digest, name }, { once: true });
          agreed = true;
        } catch (err) {
          if (err instanceof ApiError && err.status < 500) throw err;
          // Without an answer it may be deleted all the same, or not have begun.
          console.warn('The answer to a deletion got lost', err);
          await new Promise(resolve => setTimeout(resolve, 2 * FOLLOW_MS));
        }
      }
      let answer = await deletionNow(id, token);
      while ('state' in answer && !isDeleted(answer)) {
        agreed = true;
        await new Promise(resolve => setTimeout(resolve, FOLLOW_MS));
        answer = await deletionNow(id, token);
      }
      if (!('state' in answer)) throw new WorkspaceKept(name, agreed, answer);
      dropDrafts(id);
      if (activeIdRef.current === id) switchWorkspace(next.id);
      setNotice({ kind: 'deleted', text: answer.state === 'done' && !answer.left.length ? `Deleted ${name}.` : `Deleted ${name}. Remaining files are being removed.` });
    } catch (err) {
      // Reads were refused meanwhile, and work may have been stopped.
      void queryClient.invalidateQueries();
      if (!left.aborted) throw err;
      // Signed out, or another account is here: it is not told.
      if (api.getToken() !== token) return;
      setNotice({ kind: 'lost', text: err instanceof WorkspaceKept ? err.message : `${name} was not deleted: ${err instanceof Error ? err.message : 'unknown error'}` });
      refresh().catch((e) => console.warn('Could not re-read the workspaces', e));
      return;
    } finally {
      left.removeEventListener('abort', leave);
      if (leavingRef.current === id) leavingRef.current = null;
    }
    const others = listsRef.current.workspaces.filter((w) => w.id !== id);
    listsRef.current = { ...listsRef.current, workspaces: others };
    setWorkspaces(others);
    refresh().catch((err) => console.warn('Could not re-read the workspaces', err));
  }, [dropDrafts, queryClient, refresh, switchWorkspace]);

  const createSpace = useCallback(
    async (name: string) => {
      const space = await api.post<Space>('/spaces', { name });
      setSpaces((prev) => [...prev, space]);
      switchWorkspace(space.id);
      return space;
    },
    [switchWorkspace],
  );

  const activePersonal = workspaces.find((w) => w.id === activeId) ?? null;
  const listedSpace = activePersonal ? null : (spaces.find((sp) => sp.id === activeId) ?? null);
  const activeRemote = activePersonal || listedSpace ? null : (remoteSpaces.find((r) => r.id === activeId) ?? null);

  // The caller's role in the selected space, read again on every switch and
  // when the window regains focus, so a role change shows without a reload.
  // A removed member's read answers 404 `workspace_denied`; the listener
  // below handles that.
  const spaceQuery = useQuery({
    queryKey: ['space', listedSpace?.id ?? null, 'detail'],
    queryFn: () => api.get<Space>(`/spaces/${listedSpace!.id}`),
    enabled: !!listedSpace,
    staleTime: 0,
    refetchOnWindowFocus: true,
    retry: false,
  });
  const activeSpace = listedSpace && spaceQuery.data?.id === listedSpace.id ? spaceQuery.data : listedSpace;

  const activeWorkspace: ActiveWorkspace | null = activePersonal
    ? { kind: 'personal', ...activePersonal }
    : activeSpace
      ? { kind: 'shared', ...activeSpace }
      : activeRemote
        ? { kind: 'remote', ...activeRemote, name: activeRemote.spaceName }
        : null;
  const { id: ownId, name: ownName } = activePersonal ?? activeSpace ?? { id: '', name: '' };
  useEffect(() => {
    // Right after another account signed in, the lists are still the old ones.
    if (userId && ownId && listedFor.current === userId) rememberWorkspace(userId, { id: ownId, name: ownName });
  }, [userId, ownId, ownName]);

  const personalWorkspace = activePersonal ?? workspaces.find((w) => w.isDefault) ?? workspaces[0] ?? null;
  const access = activeSpace
    ? accessFor(activeSpace)
    : activeRemote
      ? accessFor({ role: activeRemote.role, archivedAt: null })
      : PERSONAL_ACCESS;

  // A workspace that is gone (deleted, handed on), or a space the caller is no
  // longer a member of: the server answers 404 `workspace_denied` to any
  // request naming it (lib/api.ts raises the event). Back to the default
  // workspace, saying why, and the space list re-read.
  useEffect(() => {
    const onDenied = (e: Event) => {
      const { workspaceId, deletion } = (e as CustomEvent<WorkspaceDeniedDetail>).detail;
      if (workspaceId !== activeIdRef.current || workspaceId === leavingRef.current) return;
      const { spaces: known, workspaces: own } = listsRef.current;
      const lost = known.find((sp) => sp.id === workspaceId) ?? own.find((w) => w.id === workspaceId);
      // Deleted in another tab or on another device.
      setNotice(deletion ? deletionNotice(lost?.name ?? 'Your workspace', deletion === 'deleted')
        : { kind: 'lost', text: `You no longer have access to ${lost?.name ?? 'that workspace'}` });
      setSpaces((prev) => prev.filter((sp) => sp.id !== workspaceId));
      const left = own.filter((w) => w.id !== workspaceId);
      listsRef.current = { spaces: known.filter((sp) => sp.id !== workspaceId), workspaces: left };
      setWorkspaces(left);
      const fallback = left.find((w) => w.isDefault) ?? left[0] ?? null;
      // As long as it can come back, its drafts wait for it.
      if (deletion === 'deleted') dropDrafts(workspaceId);
      else if (fallback && !deletion) moveNoteDrafts(workspaceId, fallback.id);
      select(fallback?.id ?? null);
      queryClient.clear();
      api.get<{ spaces: Space[] }>('/spaces')
        .then((res) => setSpaces(res.spaces))
        .catch((err) => console.warn('Could not re-read the space list', err));
    };
    window.addEventListener(WORKSPACE_DENIED_EVENT, onDenied);
    return () => window.removeEventListener(WORKSPACE_DENIED_EVENT, onDenied);
  }, [queryClient, select, dropDrafts]);

  const dismissNotice = useCallback(() => setNotice(null), []);

  return (
    <WorkspaceContext.Provider
      value={{
        workspaces,
        spaces,
        remoteSpaces,
        orgs,
        activeWorkspace,
        personalWorkspace,
        access,
        isLoading: isLoading || (isAuthenticated && !listed),
        disabled,
        // About the page a link opened, so it goes with that page.
        notice: notice?.page && notice.page !== pathname ? null : notice,
        dismissNotice,
        switchWorkspace,
        openWorkspace,
        refresh,
        createWorkspace,
        deleteWorkspace,
        createSpace,
      }}
    >
      {children}
    </WorkspaceContext.Provider>
  );
}
