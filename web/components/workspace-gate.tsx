'use client';

import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { useEffect, useState, type ReactNode } from 'react';
import { useLocation } from 'react-router-dom';
import { sessionWorkspaceSchema } from '../../src/shared/workspace-overview';
import { api, ApiError } from '@/lib/api';
import { useLocalWorkspaceId, useWorkspace } from '@/lib/workspace-context';
import { inWorkspace, withoutWorkspace } from '@/lib/workspace-links';

/** Which page the gate let through last. */
interface Passed { path: string; session: string | null }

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
  const active = useLocalWorkspaceId();
  const [passed, setPassed] = useState<Passed>({ path: '', session: null });
  /** Where each session was shown, for the browser's Back after a switch. */
  const [placed, setPlaced] = useState<Record<string, string>>({});
  /** A link that did not open: not allowed, or nobody could say. */
  const [stopped, setStopped] = useState<{ href: string; why: 'refused' | 'unknown' } | null>(null);

  const href = `${path}${search}${hash}`;
  const named = params.get('workspace');
  const session = path === '/chat' ? params.get('session') : null;
  const before = passed.path === path && passed.session === session;
  // The chat page moves between sessions of the selected workspace by itself.
  const inPage = passed.path === '/chat' && (!session || !placed[session] || placed[session] === active);
  const home = named !== null && (disabled || (!!active && named === active));
  // Without the parameter only: the page reads and rewrites its own address.
  const open = named === null && (disabled || before || !session || inPage);

  if ((open || home) && !before) {
    setPassed({ path, session });
    if (session && active && placed[session] !== active) setPlaced({ ...placed, [session]: active });
  }
  if (stopped && stopped.href !== href) setStopped(null);
  const stop = stopped?.href === href ? stopped.why : null;

  useEffect(() => {
    if (open) return;
    const plain = withoutWorkspace(href);
    if (home) { router.replace(plain); return; }
    if (isLoading || stop) return;
    let gone = false;
    const what = session ? 'session' : 'page';
    const enter = () => {
      setPassed({ path, session });
      if (plain !== href) router.replace(plain);
    };
    void (async () => {
      // Once it is selected, this runs again and finds the link at home.
      if (named && await openWorkspace(named, what)) return;
      if (gone) return;
      if (!session) {
        if (named) setStopped({ href, why: 'refused' });
        else enter();
        return;
      }
      // Nobody said where the session is, or it is where the user cannot go.
      try {
        const { workspace, sessionKind } = sessionWorkspaceSchema.parse(await api.get(`/me/sessions/${encodeURIComponent(session)}/workspace`));
        if (gone) return;
        const target = sessionKind === 'room' ? `/rooms?room=${encodeURIComponent(session)}` : plain;
        if (workspace.id === named) setStopped({ href, why: 'refused' });
        else router.replace(inWorkspace(target, workspace.id));
      } catch (error) {
        if (gone) return;
        if (error instanceof ApiError && error.status === 404) { setStopped({ href, why: 'refused' }); return; }
        console.warn('Could not ask which workspace a session is in', error);
        // The address of a session has always meant the selected workspace, and
        // the page reports a server that is away. A link that asked for another
        // one, or said that it may be elsewhere, does not open in the wrong one.
        if (named === null) enter();
        else setStopped({ href, why: 'unknown' });
      }
    })();
    return () => { gone = true; };
  }, [open, home, isLoading, stop, href, path, session, named, openWorkspace, router]);

  if (open) return <>{children}</>;
  if (stop === 'unknown') return <main className="flex flex-1 items-center justify-center p-6" aria-label="Page content">
    <div role="alert" className="max-w-md space-y-3 text-center" data-testid="link-unknown">
      <h1 className="text-lg font-semibold text-on-surface">This link could not be opened</h1>
      <p className="text-sm text-on-surface-variant">The server did not say which workspace the session is in.</p>
      <button type="button" className="desk-secondary mx-auto" onClick={() => setStopped(null)}>Try again</button>
    </div>
  </main>;
  if (stop) return <main className="flex flex-1 items-center justify-center p-6" aria-label="Page content">
    <div role="alert" className="max-w-md space-y-3 text-center" data-testid="link-refused">
      <h1 className="text-lg font-semibold text-on-surface">You cannot open this {session ? 'session' : 'page'}</h1>
      <p className="text-sm text-on-surface-variant">It was deleted, or it is in a workspace you have no access to. You are still in {activeWorkspace?.name ?? 'your own workspace'}.</p>
      <button type="button" className="desk-secondary mx-auto" onClick={() => router.replace(session ? '/chat' : '/')}>{session ? 'Open your sessions' : 'Go to the start page'}</button>
    </div>
  </main>;
  return <main className="flex flex-1 items-center justify-center p-6" aria-label="Page content"><p role="status" className="text-sm text-on-surface-variant">Opening…</p></main>;
}
