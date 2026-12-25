'use client';

import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { useEffect, useLayoutEffect, useState, type ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import { sessionWorkspaceSchema } from '../../src/shared/workspace-overview';
import { api, ApiError } from '@/lib/api';
import { useLinkOnItsWay } from '@/lib/link-on-its-way';
import { useWorkspace, useWorkspaceId } from '@/lib/workspace-context';
import { inWorkspace, withoutWorkspace } from '@/lib/workspace-links';

/** Which page the gate let through last. */
interface Passed { path: string; session: string | null }
/** A chat and its workspace; not `sure` when only the link says so. */
interface Place { session: string; workspace: string; sure: boolean }

/**
 * Where a session is and what it is. `gone`: not there for this user. `old`:
 * a server that cannot say. `away`: no answer.
 */
async function findSession(session: string, left: AbortSignal) {
  for (;;) {
    try {
      return sessionWorkspaceSchema.parse(await api.get(`/me/sessions/${encodeURIComponent(session)}/workspace`));
    } catch (error) {
      if (left.aborted) return 'away';
      if (error instanceof ApiError) {
        // The selection changed while the question was on its way.
        if (error.body.code === 'read_scope_changed') continue;
        if (error.status === 404) return error.body.error === 'Session not found' ? 'gone' : 'old';
      }
      console.warn('Could not ask which workspace a session is in', error);
      return 'away';
    }
  }
}

const SLOW_MS = 5_000;

function Message({ title, children, testId }: { title: string; children: ReactNode; testId: string }) {
  return <main className="flex flex-1 items-center justify-center p-6" aria-label="Page content">
    <div role="alert" className="max-w-md space-y-3 text-center" data-testid={testId}>
      <h1 className="text-lg font-semibold text-on-surface">{title}</h1>
      {children}
    </div>
  </main>;
}

function Opening({ elsewhere }: { elsewhere: ReactNode }) {
  const [slow, setSlow] = useState(false);
  useEffect(() => {
    const timer = setTimeout(() => setSlow(true), SLOW_MS);
    return () => clearTimeout(timer);
  }, []);
  return <main className="flex flex-1 items-center justify-center p-6" aria-label="Page content">
    <div className="space-y-3 text-center">
      <p role="status" className="text-sm text-on-surface-variant">{slow ? 'Still opening. The server takes longer than usual.' : 'Opening…'}</p>
      {slow && <div className="flex justify-center">{elsewhere}</div>}
    </div>
  </main>;
}

/**
 * Opens a link in the workspace it belongs to. A link that names another
 * workspace, or a session nobody placed yet, waits here: the page only
 * appears once its workspace is selected, so it never reads, shows or sends
 * anything in the wrong one.
 */
export function WorkspaceGate({ children }: { children: ReactNode }) {
  const router = useRouter();
  const path = usePathname();
  const params = useSearchParams();
  const { search, hash } = useLocation();
  const { activeWorkspace, isLoading, disabled, openWorkspace } = useWorkspace();
  const active = useWorkspaceId();
  const [passed, setPassed] = useState<Passed>({ path: '', session: null });
  /** Where each session was shown, for the browser's Back after a switch. */
  const [placed, setPlaced] = useState<Record<string, string>>({});
  /** The chat of a link that names its workspace, once the server was asked. */
  const [place, setPlace] = useState<Place | null>(null);
  /** A link that did not open: not allowed, or nobody could say. */
  const [stopped, setStopped] = useState<{ href: string; why: 'refused' | 'unknown' } | null>(null);

  const href = `${path}${search}${hash}`;
  const named = params.get('workspace');
  const session = path === '/chat' ? params.get('session') : null;
  const before = passed.path === path && passed.session === session;
  // A room has a page of its own, also when its link names the workspace.
  const known = session && place?.session === session && place.workspace === named ? place : null;
  const ask = !!session && !disabled && !known;
  const sure = !session || !!known?.sure;
  // The chat page moves between sessions of the selected workspace by itself.
  const inPage = passed.path === '/chat' && (!session || !placed[session] || placed[session] === active);
  const home = named !== null && !ask && (disabled || (!!active && named === active));
  // Without the parameter only: the page reads and rewrites its own address.
  const open = named === null && (disabled || before || !session || inPage);

  if ((open || home) && !before) {
    setPassed({ path, session });
    if (session && active && placed[session] !== active) setPlaced({ ...placed, [session]: active });
  }
  if (stopped && stopped.href !== href) setStopped(null);
  const stop = stopped?.href === href ? stopped.why : null;

  // Before the effects of the rest of the page, which ask for it.
  useLayoutEffect(() => {
    useLinkOnItsWay.setState({ waiting: !open });
    return () => useLinkOnItsWay.setState({ waiting: false });
  }, [open]);

  useEffect(() => {
    if (open) return;
    const plain = withoutWorkspace(href);
    if (home) { router.replace(plain); return; }
    if (isLoading || stop) return;
    const left = new AbortController();
    const enter = () => {
      setPassed({ path, session });
      if (plain !== href) router.replace(plain);
    };
    const follow = async () => {
      if (!ask) {
        if (!named) { enter(); return; }
        // Once it is selected, this runs again and finds the link at home.
        const opened = await openWorkspace(named, session ? 'session' : 'page', left.signal);
        if (!opened && !left.signal.aborted) setStopped({ href, why: sure ? 'refused' : 'unknown' });
        return;
      }
      const found = await findSession(session!, left.signal);
      if (left.signal.aborted) return;
      if (typeof found === 'object') {
        const { workspace, sessionKind } = found;
        if (sessionKind === 'room') { router.replace(inWorkspace(`/rooms?room=${encodeURIComponent(session!)}`, workspace.id)); return; }
        setPlace({ session: session!, workspace: workspace.id, sure: true });
        if (workspace.id === active) enter();
        else router.replace(inWorkspace(plain, workspace.id));
      } else if (found === 'gone') setStopped({ href, why: 'refused' });
      // The link says where it is. That must do.
      else if (named) setPlace({ session: session!, workspace: named, sure: found === 'old' });
      // The address of a session has always meant the selected workspace, and
      // the page reports a server that is away. A link that said that it may
      // be elsewhere does not open in the wrong one.
      else if (named === null || found === 'old') enter();
      else setStopped({ href, why: 'unknown' });
    };
    follow().catch(error => {
      if (left.signal.aborted) return;
      console.warn('Could not open the workspace of a link', error);
      setStopped({ href, why: 'unknown' });
    });
    return () => left.abort();
  }, [open, home, ask, isLoading, stop, href, path, session, named, active, sure, openWorkspace, router]);

  if (open) return <>{children}</>;
  const elsewhere = <button type="button" className="desk-secondary" onClick={() => router.replace(session ? '/chat' : '/')}>{session ? 'Open your sessions' : 'Go to the start page'}</button>;
  if (stop === 'unknown') return <Message title="This link could not be opened" testId="link-unknown">
    <p className="text-sm text-on-surface-variant">{session ? 'The server did not say which workspace the session is in.' : 'The server did not say which workspaces you have.'}</p>
    <div className="flex flex-wrap justify-center gap-2">
      <button type="button" className="desk-secondary" onClick={() => { setPlace(null); setStopped(null); }}>Try again</button>
      {elsewhere}
    </div>
  </Message>;
  if (stop) return <Message title={`You cannot open this ${session ? 'session' : 'page'}`} testId="link-refused">
    <p className="text-sm text-on-surface-variant">It was deleted, or it is in a workspace you have no access to. You are still in {activeWorkspace?.name ?? 'your own workspace'}.</p>
    <div className="flex justify-center">{elsewhere}</div>
  </Message>;
  return <Opening key={href} elsewhere={elsewhere} />;
}
