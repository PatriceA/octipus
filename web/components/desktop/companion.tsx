import { useQuery } from '@tanstack/react-query';
import { ArrowDown, Maximize2, Send, X } from 'lucide-react';
import Link from 'next/link';
import { useLayoutEffect, useRef, useState } from 'react';
import { CHAT_MESSAGE_MAX_CHARS } from '../../../src/shared/chat-gateway';
import type { WorkspaceRun } from '../../../src/shared/workspace-desk';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { STILL_RUNNING, useCompanionConversation } from '@/hooks/useCompanionConversation';
import { useAuth } from '@/lib/auth-context';
import { api } from '@/lib/api';
import { useGatewayStatus } from '@/lib/gateway-context';
import { FreshConversation } from '@/components/chat/fresh-conversation';
import { useWorkspace } from '@/lib/workspace-context';
import { SessionLink } from './session-link';
import { CompanionApproval } from './companion-approval';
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
  return shown && scope && activeWorkspace ? <Companion key={scope} workspaceId={activeWorkspace.id} /> : null;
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
  const settings = useCompanionChat();
  const connection = useGatewayStatus();
  const controller = settings.data?.supervisorSessionId;
  const [requestId, setRequestId] = useState<string | null>(null);
  const id = controller;
  const showRequest = !!id && requestId === id;
  // Background Work owns the fetches for this workspace. The companion only reads its cache.
  const snapshot = useQuery<{ sessions: WorkspaceRun[] }>({
    queryKey: ['workspace-live-work', workspaceId],
    enabled: false,
  });
  const { conversation, messages, text, setText, sending: busy, restarting, unsent, stillRunning, error, send, retry } = useCompanionConversation({
    workspaceId, sessionId: id, active: open, limit: 40, separateDraft: showRequest, onOpenPage: () => setOpen(false),
  });

  const sessions = updates ? snapshot.data?.sessions ?? [] : [];
  const blockers = sessions.filter(session => session.needsInput);
  const working = sessions.filter(session => !session.needsInput && (session.running || session.pipeline?.status === 'running'));
  const motion = blockers.length ? 'waiting' : busy ? 'working' : open ? 'listening' : working.length ? 'working' : 'idle';
  const current = offset ?? position;

  const history = useRef<HTMLDivElement>(null);
  const follow = useRef(true);
  const [away, setAway] = useState(false);

  function latest() {
    const log = history.current;
    if (log) log.scrollTop = log.scrollHeight;
    follow.current = true;
    setAway(false);
  }

  useLayoutEffect(() => {
    if (open && !dialog.current?.open) dialog.current?.showModal();
    else if (!open && dialog.current?.open) dialog.current.close();
  }, [open]);

  useLayoutEffect(() => {
    follow.current = true;
  }, [open, id]);

  // Follow replies only while reading at the bottom. Polling should never
  // take the reader away from a previous answer.
  useLayoutEffect(() => {
    const log = history.current;
    if (!open || !log) return;
    if (follow.current) log.scrollTop = log.scrollHeight;
    const resize = new ResizeObserver(() => {
      if (follow.current) log.scrollTop = log.scrollHeight;
    });
    resize.observe(log);
    return () => resize.disconnect();
  }, [open, id, messages, unsent, stillRunning]);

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
      <div className={id ? 'companion-reader' : 'p-4 space-y-3'}>
        <header className="companion-reader-header">
        <div className="flex items-center justify-between gap-2">
          <div className="desktop-companion-title">
            <CompanionAvatar appearance={persona?.appearance} own state={motion} animated={animate} size={40} />
            <div>
              <h2 id="desktop-companion-title" className="font-semibold">Octipus companion</h2>
              {persona?.name && persona.name !== 'Octipus' && <p className="text-xs text-on-surface-variant">{persona.name}</p>}
            </div>
          </div>
          <div className="flex items-center gap-2">
            {id && <SessionLink className="flex items-center gap-2 rounded-lg p-2 text-sm text-primary hover:bg-surface-container-high"
              aria-label="Open full chat" title="Open full chat" href={`/chat?session=${encodeURIComponent(id)}`} onClick={() => setOpen(false)}>
              <Maximize2 size={16} aria-hidden /><span className="hidden sm:inline">Open full chat</span>
            </SessionLink>}
          <button type="button" aria-label="Close companion" className="rounded-lg p-2 hover:bg-surface-container-high" onClick={() => setOpen(false)}><X size={18} aria-hidden /></button>
          </div>
        </div>
        {open && <CompanionApproval sessions={sessions} workspaceId={workspaceId} close={() => setOpen(false)} />}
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
        {id && <FreshConversation workspaceId={workspaceId} sessionId={id} companion
          protectedChat={(conversation.data?.protectionLevel ?? 0) >= 3}
          busy={busy || stillRunning} onStarted={created => setRequestId(created.id)} />}
        </header>
        {id && <>
          <div className="relative min-h-0">
            <div ref={history} className="companion-reader-history" role="log" tabIndex={0}
              aria-label={showRequest ? 'Request messages' : 'Recent companion messages'}
              onScroll={event => {
                const log = event.currentTarget;
                follow.current = log.scrollHeight - log.clientHeight - log.scrollTop < 36;
                setAway(!follow.current);
              }}>
              {!messages.length && unsent === null && !conversation.isError && <p className="m-auto text-center text-on-surface-variant">
                {conversation.isLoading ? 'Loading conversation…' : 'What would you like to work on?'}
              </p>}
              {messages.map(message => <Turn key={message.id} mine={message.role === 'user'} content={message.content} />)}
              {unsent !== null && <Turn mine content={unsent} />}
              {stillRunning && <p className="text-sm text-on-surface-variant">{STILL_RUNNING}</p>}
              {conversation.isError && <p role="status" className="text-sm text-error">Conversation could not refresh.</p>}
            </div>
            {away && <button type="button" className="absolute bottom-3 left-1/2 -translate-x-1/2 flex items-center gap-2 rounded-full bg-primary px-4 py-2 text-sm text-on-primary shadow-lg" onClick={latest}>
              <ArrowDown size={16} aria-hidden /> Latest
            </button>}
          </div>
          <form className="companion-reader-compose" onSubmit={event => { event.preventDefault(); latest(); void send(); }}>
            {error && <p role="alert" className="text-sm text-error">{error}</p>}
            {retry && <button type="button" disabled={restarting} className="text-sm text-primary underline" onClick={() => void retry()}>Retry send</button>}
            <div className="flex items-end gap-2 rounded-2xl border border-outline-variant bg-surface p-2 focus-within:ring-2 focus-within:ring-primary">
              <textarea aria-label="Message Companion" placeholder="Message Companion…" value={text} onChange={event => setText(event.target.value)} rows={2} maxLength={CHAT_MESSAGE_MAX_CHARS}
                className="min-w-0 flex-1 resize-none bg-transparent px-2 text-base leading-6 outline-none" />
              <button type="submit" disabled={!text.trim() || busy || restarting || !!retry}
                aria-label={busy ? 'Waiting for reply…' : 'Send to Companion'} title={busy ? 'Waiting for reply…' : 'Send to Companion'}
                className="flex h-11 items-center gap-2 rounded-xl bg-primary px-3 text-sm font-medium text-on-primary disabled:opacity-50">
                <Send size={17} aria-hidden /><span className="hidden sm:inline">{busy ? 'Waiting…' : 'Send'}</span>
              </button>
            </div>
            {connection !== 'connected' && <p role="status" className="text-xs text-on-surface-variant">Reconnecting live updates…</p>}
          </form>
        </>}
        <div className="flex flex-wrap justify-between gap-1 px-4 pb-3 text-sm text-primary">
          <Link href="/companion" onClick={() => setOpen(false)}>Goals &amp; reports</Link>
          <Link href="/settings?tab=appearance" onClick={() => setOpen(false)}>Companion appearance</Link>
        </div>
      </div>
    </dialog>
  </>;
}

function Turn({ mine, content }: { mine: boolean; content: string }) {
  return <div className={mine ? 'companion-reader-question' : 'companion-reader-answer'}>
    <strong className="block mb-1 text-sm">{mine ? 'You' : 'Companion'}</strong>
    <p className="whitespace-pre-wrap">{content}</p>
  </div>;
}
