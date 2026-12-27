'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { attachmentOf, attachmentsText } from '../../../src/shared/user-attachments';
import { CHAT_MESSAGE_MAX_CHARS } from '../../../src/shared/chat-gateway';
import type { CompanionAppearance, CompanionState } from '../../../src/shared/companion';
import { AttachmentSensitivity } from '@/components/chat/attachment-sensitivity';
import { CompanionAvatar } from '@/components/companion/companion-avatar';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { api, ApiError } from '@/lib/api';
import { admitFiles, MAX_FILES } from '@/lib/attach-files';
import { useAuth } from '@/lib/auth-context';
import { useAnswerShownHere } from '@/lib/notified';
import { modulesQuery, useModules } from '@/lib/modules';
import { usePermissions } from '@/lib/permission-context';
import { type Waiting, waitingApproval, waitingPermission } from '@/lib/pending-requests';
import { useWorkspace } from '@/lib/workspace-context';
import { randomId } from '@/lib/random-id';
import { focusQuickAsk, hideQuickAsk, onShortcut, openFromQuickAsk, quickAskHeld, showQuickAsk } from '@/lib/tauri-quick-ask';
import type { TranscribeAnswer, VoiceStatus } from '@/lib/types/voice';
import { audioFormatOf, blobToBase64, type ClipRecorder, microphoneError, startClipRecorder } from '@/lib/voice-audio';
import type { ProtectionLevel } from '../../../src/shared/protection';
import { plainText } from './plain-text';

/** A press shorter than this asks for the keyboard instead of the microphone. */
const TAP_MS = 350;
const RECORD_MAX_MS = 60_000;
const STILL_WORKING_MS = 120_000;
const HIDE_MS = 12_000;

type Phase =
  | { name: 'idle' | 'listening' | 'sending' | 'thinking' }
  | { name: 'typing'; note?: string }
  | { name: 'reply' | 'failed'; text: string };

const LABELS: Partial<Record<Phase['name'], string>> = {
  idle: 'Hold the shortcut to talk, tap it to type, or drop files here.',
  listening: 'Listening…',
  sending: 'Sending…',
  thinking: 'Thinking…',
};
const AVATAR: Record<Phase['name'], CompanionState> = {
  idle: 'idle', typing: 'listening', listening: 'listening', sending: 'working',
  thinking: 'working', reply: 'done', failed: 'interrupted',
};

/** What the two windows share that this one read when it loaded. */
const identity = () => `${localStorage.getItem('auth_token')}|${localStorage.getItem('octipus.activeWorkspace')}`;

/**
 * The window stays loaded while hidden. After a sign-out, another sign-in or a
 * workspace switch in the main window it would act on the old one (and an old
 * token's refusal would clear the new one), so it loads again instead.
 */
function useReloadWhenStale(settled: boolean) {
  useEffect(() => {
    if (!settled) return;
    const loaded = identity();
    const check = () => { if (identity() !== loaded) window.location.reload(); };
    window.addEventListener('storage', check);
    let stop: (() => void) | undefined;
    let gone = false;
    void onShortcut(check, () => {}).then(unlisten => { if (gone) unlisten(); else stop = unlisten; });
    return () => { gone = true; window.removeEventListener('storage', check); stop?.(); };
  }, [settled]);
}

export function QuickAskPanel() {
  const { isAuthenticated, isLoading } = useAuth();
  const settings = useCompanionChat();
  const workspaces = useWorkspace();
  const session = settings.data?.supervisorSessionId;
  // Settled once the workspace is chosen (that writes what `identity` reads).
  useReloadWhenStale(!isLoading && !(isAuthenticated && (workspaces.isLoading || settings.isLoading)));

  if (session && isAuthenticated) return <Ask session={session} />;
  const why = isLoading || (isAuthenticated && (workspaces.isLoading || settings.isLoading)) ? 'Starting…'
    : !isAuthenticated ? 'Sign in to Octipus to use quick ask.'
      : 'Quick ask talks to your companion. Set it up in your personal workspace first.';
  return (
    <Frame state="idle">
      <p>{why}</p>
      {why !== 'Starting…' && <button type="button" className="underline" onClick={() => void openFromQuickAsk(null)}>Open Octipus</button>}
    </Frame>
  );
}

function Frame({ state, children, onHover, onHide = hideQuickAsk, onFiles }: {
  state: CompanionState; children: React.ReactNode; onHover?: (over: boolean) => void; onHide?: () => Promise<void>;
  /** Takes files dropped anywhere on the panel; without it they are refused. */
  onFiles?: (files: File[]) => void;
}) {
  const [over, setOver] = useState(false);
  const persona = useQuery({
    queryKey: ['persona', 'me'],
    queryFn: () => api.get<{ name?: string; appearance?: CompanionAppearance }>('/persona'),
    enabled: useAuth().isAuthenticated,
  });
  useEffect(() => {
    const escape = (event: KeyboardEvent) => { if (event.key === 'Escape') void onHide(); };
    window.addEventListener('keydown', escape);
    return () => window.removeEventListener('keydown', escape);
  }, [onHide]);
  return (
    <main aria-label="Quick ask" className={`flex h-screen items-center gap-3 overflow-hidden border bg-surface-container p-4 text-sm text-on-surface ${over ? 'border-primary' : 'border-outline-variant'}`}
      onPointerEnter={() => onHover?.(true)} onPointerLeave={() => onHover?.(false)}
      onDragOver={event => {
        if (!onFiles || !event.dataTransfer.types.includes('Files')) return;
        event.preventDefault();
        event.dataTransfer.dropEffect = 'copy';
        setOver(true);
        onHover?.(true);
      }}
      onDragLeave={event => {
        if (event.currentTarget.contains(event.relatedTarget as Node | null)) return;
        setOver(false);
        onHover?.(false);
      }}
      onDrop={event => {
        if (!onFiles || !event.dataTransfer.types.includes('Files')) return;
        event.preventDefault();
        setOver(false);
        onFiles([...event.dataTransfer.files]);
      }}>
      <CompanionAvatar own appearance={persona.data?.appearance} state={state} animated size={44} />
      <div className="flex max-h-full min-w-0 flex-1 flex-col items-start gap-2 overflow-y-auto" role="status">{children}</div>
      <button type="button" aria-label="Close quick ask" className="self-start text-on-surface-variant" onClick={() => void onHide()}>×</button>
    </main>
  );
}

/** One waiting request, approvable here only when all of it is on screen. */
function Request({ request, onApprove, onDeny, onOpen, onLater }: {
  request: Waiting; onApprove: () => void; onDeny: () => void; onOpen: () => void; onLater: () => void;
}) {
  const box = useRef<HTMLDivElement>(null);
  const text = useRef<HTMLDivElement>(null);
  const [cut, setCut] = useState(true);
  // Measured, since how much fits depends on the font and the characters.
  useLayoutEffect(() => {
    const [outer, inner] = [box.current!, text.current!];
    const watch = new ResizeObserver(() => setCut(inner.offsetHeight > outer.clientHeight));
    watch.observe(inner);
    return () => watch.disconnect();
  }, []);
  const approvable = request.canApprove && !cut;
  return (
    <div role="group" aria-label="Waiting for you" className="flex w-full min-w-0 flex-col gap-1">
      <div ref={box} className="max-h-28 overflow-hidden">
        <div ref={text} className="flex flex-col gap-1 [overflow-wrap:anywhere]">
          <p className="font-medium">{request.title}</p>
          {request.detail.map((line, i) => <p key={i} className="whitespace-pre-wrap font-mono text-xs text-on-surface-variant">{line}</p>)}
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-3 pt-1">
        {approvable && <button type="button" className="rounded-lg bg-primary px-3 py-1 text-on-primary" onClick={onApprove}>Approve</button>}
        {request.canDeny && <button type="button" className="rounded-lg border border-error/50 px-3 py-1 text-error" onClick={onDeny}>Deny</button>}
        <button type="button" className="underline" onClick={onOpen}>{approvable ? 'Open chat' : 'Open to review'}</button>
        <button type="button" className="text-on-surface-variant underline" onClick={onLater}>Later</button>
      </div>
    </div>
  );
}

/** The message did not reach a turn: its text and files stay in the panel. */
class NotSent extends Error {
  constructor(reason: unknown) { super(reason instanceof Error ? reason.message : String(reason)); }
}

function Ask({ session }: { session: string }) {
  const queries = useQueryClient();
  const { permissions, approvals, approvePermission, denyPermission, approveApproval, denyApproval, approvalNotice, dismissApprovalNotice } = usePermissions();
  /** Requests put aside here; they stay waiting everywhere else. */
  const [later, setLater] = useState<string[]>([]);
  const [phase, setPhase] = useState<Phase>({ name: 'idle' });
  const [text, setText] = useState('');
  /** Dropped on the panel; they go with the next message, typed or spoken. */
  const [files, setFiles] = useState<File[]>([]);
  const [level, setLevel] = useState<ProtectionLevel | ''>('');
  const modules = useModules();
  const asksLevel = files.length > 0 && (modules.data?.enabled.includes('protection') ?? false);
  const [slow, setSlow] = useState(false);
  const [hovered, setHovered] = useState(false);
  /** Bumped when the shortcut shows the panel again, to restart its timer. */
  const [shown, setShown] = useState(0);
  const busy = useRef(false);
  /** The turn whose answer the panel shows; the main window does not notify of it too. */
  const [turnId, setTurnId] = useState<string | null>(null);
  /** Hidden by the panel itself: not every webview tells a page that its window is hidden. */
  const [hidden, setHidden] = useState(false);
  /** What `send` needs of all this; it must not change while a recording runs. */
  const now = useRef({ files, level, hidden });
  useLayoutEffect(() => { now.current = { files, level, hidden }; });
  useAnswerShownHere(hidden ? null : turnId, { focused: false });
  const hide = useCallback(() => { setHidden(true); return hideQuickAsk(); }, []);
  /** Closed by the user: files put aside this way must not go with a later question. */
  const dismiss = () => {
    if (phase.name === 'typing') { setFiles([]); setLevel(''); }
    return hide();
  };
  const openChat = (id: string) => { setHidden(true); void openFromQuickAsk(id); };
  const release = useRef<() => void>(() => {});
  const pending = [...permissions.map(waitingPermission), ...approvals.map(waitingApproval)]
    .filter(request => !later.includes(request.id));
  // While a turn runs only its own request interrupts; otherwise any one, the
  // oldest first, but never over something half typed.
  const request = phase.name === 'thinking' ? pending.find(entry => entry.sessionId === session)
    : phase.name === 'idle' || (phase.name === 'typing' && !text && !files.length) ? pending[0] : undefined;
  const needsYou = !!request;

  const type = useCallback((note?: string) => {
    setPhase({ name: 'typing', note });
    void focusQuickAsk();
  }, []);

  const send = useCallback(async (message: string) => {
    const { files, level } = now.current;
    busy.current = true;
    setSlow(false);
    setPhase({ name: 'thinking' });
    const turnId = randomId();
    setTurnId(turnId);
    const timer = setTimeout(() => setSlow(true), STILL_WORKING_MS);
    try {
      if (files.length && level === '') {
        // Asked now: this window stays loaded while protection is switched in the main one.
        const { enabled } = await queries.fetchQuery({ ...modulesQuery, staleTime: 0 })
          .catch(reason => { throw new NotSent(reason); });
        if (enabled.includes('protection')) throw new NotSent('Choose how sensitive the files are, then send.');
      }
      const uploaded = files.length ? (await api.upload<{ uploaded: Array<{ path: string }> }>(`/sessions/${session}/attachments`, files)
        .catch(reason => { throw new NotSent(reason); })).uploaded : [];
      const answer = await api.post<{ response?: string }>('/chat', {
        sessionId: session,
        // The server takes no empty message: one made only of files names them.
        message: message || attachmentsText(files.map(file => attachmentOf(file.name))),
        outputMode: 'inline', turnId,
        ...(uploaded.length ? { fileRefs: uploaded.map(({ path }) => ({ path, ...(level !== '' && { protectionLevel: level }) })) } : {}),
      }).catch(reason => {
        // Refused before it ran, unlike a turn that failed.
        throw files.length && reason instanceof ApiError && reason.status >= 400 && reason.status < 500 ? new NotSent(reason) : reason;
      });
      setFiles([]);
      setLevel('');
      setPhase({ name: 'reply', text: plainText(answer.response ?? '') || 'Done.' });
    } catch (reason) {
      if (reason instanceof NotSent) {
        setText(draft => [message, draft].filter(Boolean).join(' '));
        const note = `Not sent: ${reason.message}`;
        if (!now.current.hidden) return type(note);
        // Nothing else would tell that the question went nowhere.
        setHidden(false);
        setPhase({ name: 'typing', note });
        void showQuickAsk();
        return;
      }
      setFiles([]);
      setLevel('');
      setPhase({ name: 'failed', text: reason instanceof Error ? reason.message : String(reason) });
    } finally {
      clearTimeout(timer);
      busy.current = false;
    }
  }, [queries, session, type]);

  const talk = useCallback(async () => {
    const pressedAt = Date.now();
    let releasedAt: number | undefined;
    const released = new Promise<void>(resolve => {
      release.current = () => { releasedAt ??= Date.now(); resolve(); };
    });
    busy.current = true;
    let recorder: ClipRecorder;
    try {
      const voice = await queries.fetchQuery({ queryKey: ['voice-status'], queryFn: () => api.get<VoiceStatus>('/voice/status'), staleTime: 60_000 })
        .catch(() => null);
      if (!voice?.sttAvailable) {
        busy.current = false;
        return type('The server cannot hear yet (Settings → Voice).');
      }
      recorder = await startClipRecorder(RECORD_MAX_MS);
    } catch (reason) {
      busy.current = false;
      return type(microphoneError(reason));
    }
    setPhase({ name: 'listening' });
    try {
      await Promise.race([released, recorder.done]);
      recorder.stop();
      const clip = await recorder.done;
      if (releasedAt !== undefined && releasedAt - pressedAt < TAP_MS) return type();
      setPhase({ name: 'sending' });
      const heard = await api.post<TranscribeAnswer>('/voice/transcribe', {
        audio: await blobToBase64(clip), format: audioFormatOf(clip.type),
      });
      const said = heard.text?.trim();
      if (!said) return type(heard.error || 'No speech was heard.');
      await send(said);
    } catch (reason) {
      setPhase({ name: 'failed', text: reason instanceof Error ? reason.message : String(reason) });
    } finally {
      busy.current = false;
    }
  }, [queries, send, type]);

  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    const press = () => {
      setShown(n => n + 1);
      setHidden(false);
      // Still busy with the last one: the panel only shows where it is.
      if (!busy.current) void talk();
    };
    void onShortcut(press, () => release.current()).then(async unlisten => {
      if (gone) return unlisten();
      stop = unlisten;
      // The press that opened this window happened before anything listened.
      if (await quickAskHeld()) press();
      else type();
    });
    return () => { gone = true; stop?.(); };
  }, [talk, type]);

  const fading = !hovered && (phase.name === 'reply' || phase.name === 'failed' || (phase.name === 'thinking' && slow && !needsYou));
  useEffect(() => {
    if (!fading) return;
    const timer = setTimeout(() => void hide(), HIDE_MS);
    return () => clearTimeout(timer);
  }, [fading, hide, shown]);

  const open = () => openChat(session);
  const drop = (dropped: File[]) => {
    const { admitted, refused } = admitFiles(dropped, MAX_FILES - files.length);
    if (admitted.length) {
      setFiles([...files, ...admitted]);
      setLevel('');
      void modules.refetch();
    }
    type(refused ?? undefined);
  };
  return (
    <Frame state={needsYou ? 'waiting' : AVATAR[phase.name]} onHover={setHovered} onHide={dismiss}
      onFiles={phase.name === 'listening' || phase.name === 'sending' || phase.name === 'thinking' ? undefined : drop}>
      {approvalNotice ? <button type="button" className="line-clamp-4 text-left text-error" title="Dismiss" onClick={dismissApprovalNotice}>{approvalNotice}</button>
        : request ? <Request key={request.id} request={request}
          onApprove={() => request.kind === 'permission' ? approvePermission(request.id) : approveApproval(request.id)}
          onDeny={() => request.kind === 'permission' ? denyPermission(request.id) : denyApproval(request.id)}
          onOpen={() => openChat(request.sessionId ?? session)}
          onLater={() => setLater(ids => [...ids, request.id])} />
        : phase.name === 'thinking' && slow ? <button type="button" className="text-left underline" onClick={open}>Still working · Open chat</button>
          : phase.name === 'reply' ? <button type="button" className="line-clamp-6 text-left" title="Open chat" onClick={open}>{phase.text}</button>
            : phase.name === 'failed' ? <><p className="line-clamp-4 text-error">{phase.text}</p><button type="button" className="text-left underline" onClick={open}>Open chat</button></>
              : phase.name === 'typing' ? (
                <form className="w-full" onPointerDown={() => void focusQuickAsk()} onSubmit={event => {
                  event.preventDefault();
                  const message = text.trim();
                  if ((!message && !files.length) || busy.current) return;
                  setText('');
                  void send(message);
                }}>
                  {phase.note && <p className="mb-1 text-xs text-on-surface-variant">{phase.note}</p>}
                  <input autoFocus aria-label="Ask your companion" placeholder={files.length ? 'Ask about the files…' : 'Ask your companion…'} value={text} maxLength={CHAT_MESSAGE_MAX_CHARS}
                    className="w-full rounded-lg border border-outline-variant bg-surface px-3 py-2" onChange={event => setText(event.target.value)} />
                  {files.length > 0 && (
                    <ul aria-label="Attached files" className="mt-2 flex flex-wrap gap-1 text-xs">
                      {files.map((file, i) => (
                        <li key={i} className="flex max-w-full items-center gap-1 rounded bg-surface px-2 py-0.5">
                          <span className="truncate" title={file.name}>{file.name}</span>
                          <button type="button" aria-label={`Remove ${file.name}`} onClick={() => setFiles(files.filter(other => other !== file))}>×</button>
                        </li>
                      ))}
                    </ul>
                  )}
                  {asksLevel && <div className="mt-2"><AttachmentSensitivity level={level} onChange={setLevel} status={modules.data?.protection} linkModels={false} /></div>}
                </form>
              ) : <p>{LABELS[phase.name]}</p>}
    </Frame>
  );
}
