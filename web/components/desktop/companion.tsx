import { useQuery } from '@tanstack/react-query';
import { X } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState } from 'react';
import { CHAT_MESSAGE_MAX_CHARS } from '../../../src/shared/chat-gateway';
import type { WorkspaceRun } from '../../../src/shared/workspace-desk';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useAuth } from '@/lib/auth-context';
import { api } from '@/lib/api';
import { useGatewayStatus } from '@/lib/gateway-context';
import { useWorkspace } from '@/lib/workspace-context';
import { SessionLink } from './session-link';
import { CompanionAvatar } from '@/components/companion/companion-avatar';
import { type CompanionPosition, useDesktopCompanion } from '@/components/companion/desktop-presence-store';
import type { CompanionAppearance } from '../../../src/shared/companion';
import './companion-presence.css';

export { characters, useDesktopCompanion } from '@/components/companion/desktop-presence-store';

const clamp = (value: number) => Math.max(0, Math.min(1, value));

export function DesktopCompanion() {
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const scope = user && activeWorkspace?.kind === 'personal' ? `${user.id}/${activeWorkspace.id}` : null;
  const shown = useDesktopCompanion(state => state.shown && (!scope || !state.disabledWorkspaces[scope]));
  return shown && scope && activeWorkspace ? <Companion key={activeWorkspace.id} workspaceId={activeWorkspace.id} /> : null;
}

function Companion({ workspaceId }: { workspaceId: string }) {
  const { position, setPosition, motion: animate, updates } = useDesktopCompanion();
  const { data: persona } = useQuery({
    queryKey: ['persona', 'me'],
    queryFn: () => api.get<{ name: string; appearance?: CompanionAppearance }>('/persona'),
  });
  const railRef = useRef<HTMLDivElement>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  const drag = useRef<{ pointer: number; x: number; y: number; start: CompanionPosition; moved: boolean } | null>(null);
  const [offset, setOffset] = useState<CompanionPosition | null>(null);
  const [open, setOpen] = useState(false);
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const settings = useCompanionChat();
  const connection = useGatewayStatus();
  const id = settings.data?.supervisorSessionId;
  // Background Work owns the fetches for this workspace. The companion only reads its cache.
  const snapshot = useQuery<{ sessions: WorkspaceRun[] }>({
    queryKey: ['workspace-live-work', workspaceId],
    enabled: false,
  });
  const conversation = useQuery({
    queryKey: ['desktop-companion-messages', workspaceId, id],
    queryFn: () => api.get<{ messages: { id: string; role: string; content: string }[] }>(
      `/sessions/${encodeURIComponent(id!)}/messages?roles=user,assistant&page=true&limit=12`,
    ),
    enabled: open && !!id,
    refetchInterval: open ? 15000 : false,
    retry: false,
  });
  async function send() {
    const message = text.trim();
    if (!id || !message || busy) return;
    setBusy(true);
    setError('');
    try {
      await api.post('/chat', { sessionId: id, message, outputMode: 'inline' });
      setText(current => current.trim() === message ? '' : current);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      void conversation.refetch();
      setBusy(false);
    }
  }

  const sessions = updates ? snapshot.data?.sessions ?? [] : [];
  const blockers = sessions.filter(session => session.needsInput);
  const working = sessions.filter(session => !session.needsInput && (session.running || session.pipeline?.status === 'running'));
  const motion = blockers.length ? 'waiting' : busy ? 'working' : open ? 'listening' : working.length ? 'working' : 'idle';
  const current = offset ?? position;

  useEffect(() => {
    if (open && !dialog.current?.open) dialog.current?.showModal();
    else if (!open && dialog.current?.open) dialog.current.close();
  }, [open]);

  function relative(dx: number, dy: number, start: CompanionPosition) {
    const rect = railRef.current?.getBoundingClientRect();
    return { x: clamp(start.x + dx / Math.max(1, rect?.width ?? 1)), y: clamp(start.y + dy / Math.max(1, rect?.height ?? 1)) };
  }

  return <>
    <div ref={railRef} className="desktop-companion-rail">
      <button type="button" className="desktop-companion-bubble" style={{ left: `${current.x * 100}%`, top: `${current.y * 100}%` }}
        aria-label="Open Octipus companion" aria-haspopup="dialog" aria-expanded={open} title={persona?.name || 'Octipus companion'}
        aria-description={blockers.length ? `${blockers.length} ${blockers.length === 1 ? 'session needs' : 'sessions need'} attention` : undefined}
        onClick={() => { if (!drag.current?.moved) setOpen(true); drag.current = null; }}
        onKeyDown={event => {
          const moves: Record<string, [number, number]> = { ArrowRight: [16, 0], ArrowLeft: [-16, 0], ArrowDown: [0, 16], ArrowUp: [0, -16] };
          const move = moves[event.key];
          if (move) { event.preventDefault(); setPosition(relative(...move, position)); }
        }}
        onPointerDown={event => {
          if (event.button !== 0) return;
          drag.current = { pointer: event.pointerId, x: event.clientX, y: event.clientY, start: position, moved: false };
          event.currentTarget.setPointerCapture(event.pointerId);
        }}
        onPointerMove={event => {
          const state = drag.current;
          if (!state || state.pointer !== event.pointerId) return;
          const dx = event.clientX - state.x, dy = event.clientY - state.y;
          if (!state.moved && Math.hypot(dx, dy) < 6) return;
          state.moved = true;
          setOffset(relative(dx, dy, state.start));
        }}
        onPointerUp={event => {
          const state = drag.current;
          if (state?.moved) setPosition(relative(event.clientX - state.x, event.clientY - state.y, state.start));
          setOffset(null);
        }}
        onPointerCancel={() => { drag.current = null; setOffset(null); }}>
        <CompanionAvatar appearance={persona?.appearance} own state={motion} animated={animate} size={48} />
        {blockers.length > 0 && <span className="desktop-companion-count" aria-hidden>{blockers.length}</span>}
      </button>
    </div>
    <dialog ref={dialog} onClose={() => setOpen(false)} aria-labelledby="desktop-companion-title" className="desktop-companion-dialog"
      onClick={event => { if (event.target === event.currentTarget) setOpen(false); }}>
      <div className="space-y-4 p-4">
        <div className="flex items-center justify-between gap-2">
          <div className="desktop-companion-title">
            <CompanionAvatar appearance={persona?.appearance} own state={motion} size={36} />
            <div>
              <h2 id="desktop-companion-title" className="font-semibold">Octipus companion</h2>
              {persona?.name && persona.name !== 'Octipus' && <p className="text-xs text-on-surface-variant">{persona.name}</p>}
            </div>
          </div>
          <button type="button" aria-label="Close companion" className="rounded-lg p-2 hover:bg-surface-container-high" onClick={() => setOpen(false)}><X size={18} aria-hidden /></button>
        </div>
        {updates && snapshot.isError && <p role="status" className="text-sm text-on-surface-variant">Session overview could not refresh.</p>}
        {blockers.length > 0 && <section aria-label="Sessions needing attention" className="space-y-1">
          <h3 className="text-sm font-semibold">Needs attention</h3>
          {blockers.slice(0, 4).map(session => <SessionLink key={session.id}
            className="block rounded-lg px-2 py-1 text-sm hover:bg-surface-container-high"
            href={`/chat?session=${encodeURIComponent(session.id)}`} onClick={() => setOpen(false)}>
            {session.title}
          </SessionLink>)}
        </section>}
        {working.length > 0 && <Link href="/agents" onClick={() => setOpen(false)} className="block text-sm text-primary">
          {working.length} {working.length === 1 ? 'session' : 'sessions'} working
        </Link>}
        {id && <form className="space-y-2" onSubmit={event => { event.preventDefault(); void send(); }}>
          {conversation.data?.messages?.length ? <div className="max-h-40 space-y-2 overflow-auto text-sm" role="log" aria-label="Recent companion messages">
            {conversation.data.messages.map(message => <p key={message.id} className="whitespace-pre-wrap break-words rounded-lg bg-surface-container-low p-2">
              <strong className="mr-2">{message.role === 'user' ? 'You' : 'Companion'}</strong>{message.content}
            </p>)}
          </div> : null}
          {conversation.isError && <p role="status" className="text-xs">Conversation could not refresh.</p>}
          <label className="block text-sm">Message Companion
            <textarea value={text} onChange={event => setText(event.target.value)} rows={2} maxLength={CHAT_MESSAGE_MAX_CHARS}
              className="mt-1 w-full rounded-lg border border-outline-variant bg-surface-container-low p-2 text-sm" />
          </label>
          {error && <p role="alert" className="text-sm text-error">{error}</p>}
          <div className="flex items-center justify-between gap-2">
            <button type="submit" disabled={!text.trim() || busy}
              className="rounded-lg bg-primary px-3 py-2 text-sm font-medium text-on-primary disabled:opacity-50">
              {busy ? 'Waiting for reply…' : 'Send to Companion'}
            </button>
            <SessionLink className="text-sm text-primary" href={`/chat?session=${encodeURIComponent(id)}`} onClick={() => setOpen(false)}>Open full chat</SessionLink>
          </div>
          {connection !== 'connected' && <p role="status" className="text-xs text-on-surface-variant">Reconnecting live updates…</p>}
        </form>}
        <div className="flex flex-wrap gap-3 text-sm text-primary">
          <Link href="/companion" onClick={() => setOpen(false)}>Goals &amp; reports</Link>
          <Link href="/settings?tab=appearance" onClick={() => setOpen(false)}>Companion appearance</Link>
        </div>
      </div>
    </dialog>
  </>;
}
