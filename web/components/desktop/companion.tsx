import { useQuery } from '@tanstack/react-query';
import { X } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { create } from 'zustand';
import { persist } from 'zustand/middleware';
import { CHAT_MESSAGE_MAX_CHARS } from '../../../src/shared/chat-gateway';
import { workspaceDeskSchema } from '../../../src/shared/workspace-desk';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useAuth } from '@/lib/auth-context';
import { api } from '@/lib/api';
import { useGatewayStatus } from '@/lib/gateway-context';
import { useWorkspace } from '@/lib/workspace-context';
import { SessionLink } from './session-link';

export const characters = ['pebble', 'inky', 'pip'] as const;
type Character = typeof characters[number];
type Position = { x: number; y: number };
const defaultPosition = { x: 1, y: 1 };
interface CompanionPresence {
  shown: boolean;
  motion: boolean;
  updates: boolean;
  disabledWorkspaces: Record<string, boolean>;
  setMotion: (enabled: boolean) => void;
  setUpdates: (enabled: boolean) => void;
  setWorkspaceDisabled: (key: string, disabled: boolean) => void;
  character: Character;
  position: Position;
  setShown: (shown: boolean) => void;
  setCharacter: (character: Character) => void;
  setPosition: (position: Position) => void;
  resetPosition: () => void;
}
export const useDesktopCompanion = create<CompanionPresence>()(
  persist(set => ({
    shown: true,
    motion: true,
    updates: true,
    disabledWorkspaces: {},
    setMotion: motion => set({ motion }),
    setUpdates: updates => set({ updates }),
    setWorkspaceDisabled: (key, disabled) => set(state => ({
      disabledWorkspaces: { ...state.disabledWorkspaces, [key]: disabled },
    })),
    character: 'pebble',
    position: defaultPosition,
    setShown: shown => set({ shown }),
    setCharacter: character => set({ character }),
    setPosition: position => set({ position }),
    resetPosition: () => set({ position: defaultPosition }),
  }), { name: 'octipus-desktop-companion' }),
);

const motionQuery = '(prefers-reduced-motion: reduce)';
const subscribeMotion = (notify: () => void) => {
  const match = matchMedia(motionQuery);
  match.addEventListener('change', notify);
  document.addEventListener('visibilitychange', notify);
  return () => {
    match.removeEventListener('change', notify);
    document.removeEventListener('visibilitychange', notify);
  };
};
const motionAllowed = () => !document.hidden && !matchMedia(motionQuery).matches;
const clamp = (value: number) => Math.max(0, Math.min(1, value));

export function DesktopCompanion() {
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const scope = user && activeWorkspace?.kind === 'personal' ? `${user.id}/${activeWorkspace.id}` : null;
  const shown = useDesktopCompanion(state => state.shown && (!scope || !state.disabledWorkspaces[scope]));
  return shown && scope && activeWorkspace ? <Companion key={activeWorkspace.id} workspaceId={activeWorkspace.id} /> : null;
}

function Companion({ workspaceId }: { workspaceId: string }) {
  const { character, position, setPosition, motion: animate, updates } = useDesktopCompanion();
  const deviceAllowsMotion = useSyncExternalStore(subscribeMotion, motionAllowed, () => false);
  const canAnimate = animate && deviceAllowsMotion;
  const railRef = useRef<HTMLDivElement>(null);
  const dialog = useRef<HTMLDialogElement>(null);
  const drag = useRef<{ pointer: number; x: number; y: number; start: Position; moved: boolean } | null>(null);
  const [offset, setOffset] = useState<Position | null>(null);
  const [open, setOpen] = useState(false);
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const settings = useCompanionChat();
  const connection = useGatewayStatus();
  const id = settings.data?.supervisorSessionId;
  const snapshot = useQuery({
    queryKey: ['workspace-desk', workspaceId],
    queryFn: async () => workspaceDeskSchema.parse(await api.get('/sessions/desk')),
    enabled: open && updates,
    retry: false,
    refetchInterval: open && updates ? 15000 : false,
    staleTime: 10000,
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
  const blockers = sessions.filter(session => session.state === 'needs_you' || session.state === 'blocked');
  const working = sessions.filter(session => session.state === 'working');
  const motion = blockers.length ? 'attention' : busy ? 'working' : open ? 'listening' : working.length ? 'working' : 'idle';
  const characterPath = `/desktop-companion/${characters.includes(character) ? character : 'pebble'}`;
  const current = offset ?? position;

  useEffect(() => {
    if (open && !dialog.current?.open) dialog.current?.showModal();
    else if (!open && dialog.current?.open) dialog.current.close();
  }, [open]);

  function relative(dx: number, dy: number, start: Position) {
    const rect = railRef.current?.getBoundingClientRect();
    return { x: clamp(start.x + dx / Math.max(1, rect?.width ?? 1)), y: clamp(start.y + dy / Math.max(1, rect?.height ?? 1)) };
  }

  return <>
    <div ref={railRef} className="desktop-companion-rail">
      <button type="button" className="desktop-companion-bubble" style={{ left: `${current.x * 100}%`, top: `${current.y * 100}%` }}
        aria-label="Open Octipus companion" aria-haspopup="dialog" title="Octipus companion"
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
        <img src={`${characterPath}/${canAnimate ? `${motion}.webp` : 'still.png'}`} alt="" draggable={false} width="56" height="56" />
      </button>
    </div>
    <dialog ref={dialog} onClose={() => setOpen(false)} aria-labelledby="desktop-companion-title" className="desktop-companion-dialog"
      onClick={event => { if (event.target === event.currentTarget) setOpen(false); }}>
      <div className="space-y-4 p-4">
        <div className="flex items-center justify-between gap-2">
          <h2 id="desktop-companion-title" className="font-semibold">Octipus companion</h2>
          <button type="button" aria-label="Close companion" className="rounded-lg p-2 hover:bg-surface-container-high" onClick={() => setOpen(false)}><X size={18} aria-hidden /></button>
        </div>
        {updates && snapshot.isError && <p role="status" className="text-sm text-on-surface-variant">Session overview could not refresh.</p>}
        {blockers.length > 0 && <section aria-label="Sessions needing attention" className="space-y-1">
          <h3 className="text-sm font-semibold">Needs attention</h3>
          {blockers.slice(0, 4).map(session => <SessionLink key={session.id}
            className="block rounded-lg px-2 py-1 text-sm hover:bg-surface-container-high"
            href={`/chat?session=${encodeURIComponent(session.id)}`} onClick={() => setOpen(false)}>
            {session.title}<span className="block text-xs text-on-surface-variant">{session.activity}</span>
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
