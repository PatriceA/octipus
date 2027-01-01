import { useQuery } from '@tanstack/react-query';
import { ClipboardList, Send } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { CHAT_MESSAGE_MAX_CHARS } from '../../../src/shared/chat-gateway';
import type { CompanionAppearance } from '../../../src/shared/companion';
import { CompanionAvatar } from '@/components/companion/companion-avatar';
import { FreshConversation } from '@/components/chat/fresh-conversation';
import { useSessionValue } from '@/components/chat/use-session-value';
import { CompanionSetup } from '@/components/companion/supervision-settings';
import { SessionLink } from '@/components/desktop/session-link';
import { Markdown } from '@/components/ui/markdown-renderer';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { STILL_RUNNING, useCompanionConversation } from '@/hooks/useCompanionConversation';
import { api } from '@/lib/api';
import { useGatewayStatus } from '@/lib/gateway-context';

export function ProjectConversation({ workspaceId, shown }: { workspaceId: string; /** Whether its tab is the open one. */ shown: boolean }) {
  const settings = useCompanionChat();
  const connection = useGatewayStatus();
  const { data: persona } = useQuery({ queryKey: ['persona', 'me'], queryFn: () => api.get<{ appearance?: CompanionAppearance }>('/persona') });
  const on = !!settings.data?.enabled && !!settings.data.supervisorSessionId;
  const sessionId = settings.data?.supervisorSessionId;
  const { conversation, messages, text: message, setText: setMessage, sending, restarting, unsent, stillRunning, error: unsentReason, send } = useCompanionConversation({ workspaceId, sessionId, active: on, shown: on && shown, limit: 30 });
  // Without Companion the box takes ideas for the to-dos. They are no messages
  // to it: only turning it on makes one of what is still in the box.
  const [idea, setIdea] = useSessionValue('project-idea', null, '');
  const [saveError, setSaveError] = useSessionValue('project-idea-error', null, '');
  const [text, setText] = on ? [message, setMessage] : [idea, setIdea];
  useLayoutEffect(() => {
    if (!on || !idea) return;
    setMessage(current => current.trim() ? `${idea}\n${current}` : idea);
    setIdea('');
  }, [on, idea, setIdea, setMessage]);
  const error = saveError || (on ? unsentReason : '');
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const log = useRef<HTMLDivElement>(null);
  // Where the reader is in the log: at its end, or this far down.
  const place = useRef<'end' | number>('end');
  const last = messages.at(-1)?.id;
  const status = settings.isError ? 'Status unavailable' : settings.isPending ? 'Loading…' : on ? 'Coordinates this workspace' : 'Off in this workspace';
  useEffect(() => {
    const element = log.current;
    if (!element) return;
    const settle = () => { if (element.clientHeight) element.scrollTo({ top: place.current === 'end' ? element.scrollHeight : place.current }); };
    if (sending) place.current = 'end';
    settle();
    // A hidden tab cannot scroll: catch up when it is shown again.
    const sizes = new ResizeObserver(settle);
    sizes.observe(element);
    return () => sizes.disconnect();
  }, [on, last, sending, restarting, unsent, stillRunning]);

  async function saveForLater() {
    const todo = text.trim();
    if (!todo || saving) return;
    setSaving(true); setSaved(false); setSaveError('');
    try {
      await api.post('/tasks', { title: todo.slice(0, 500), notes: todo.length > 500 ? todo : undefined, priority: 0, tz: Intl.DateTimeFormat().resolvedOptions().timeZone });
      setText(current => current.trim() === todo ? '' : current); setSaved(true);
    } catch (reason) {
      setSaveError(reason instanceof Error ? reason.message : String(reason));
    } finally { setSaving(false); }
  }
  function submit() {
    if (!on) return;
    setSaved(false); setSaveError('');
    void send();
  }

  return <section className="project-conversation" aria-label="Companion">
    <header>
      <CompanionAvatar own appearance={persona?.appearance} state={sending || stillRunning ? 'working' : 'idle'} size={40} />
      <div className="min-w-0 flex-1"><h2>Companion</h2><p>{status}</p></div>
      {sessionId && <SessionLink className="project-link" href={`/chat?session=${encodeURIComponent(sessionId)}`}>Open full chat</SessionLink>}
    </header>
    {settings.isError && <div role="alert" className="project-note"><p>Companion settings could not be loaded. {settings.error.message}</p><button type="button" className="project-link" onClick={() => void settings.refetch()}>Retry</button></div>}
    {settings.data && !on && <CompanionSetup workspaceId={workspaceId} />}
    {on && <div ref={log} role="log" aria-label="Conversation with Companion" tabIndex={0} className="project-log"
      onScroll={({ currentTarget: { clientHeight, scrollHeight, scrollTop } }) => {
        if (clientHeight) place.current = scrollHeight - clientHeight - scrollTop < 8 ? 'end' : scrollTop;
      }}>
      {conversation.isPending && <p className="project-empty">Loading the conversation…</p>}
      {conversation.isError && <p role="status" className="project-note">The conversation could not be refreshed. {conversation.error.message}</p>}
      {conversation.isSuccess && !messages.length && unsent === null && <p className="project-empty">Tell Companion what you want done in this workspace. It starts sessions, follows them and comes back to you.</p>}
      {messages.map(message => <article key={message.id} data-role={message.role}>
        <strong>{message.role === 'user' ? 'You' : 'Companion'}</strong>
        {message.role === 'user' ? <p className="whitespace-pre-wrap">{message.content}</p> : <Markdown content={message.content} />}
      </article>)}
      {unsent !== null && <article data-role="user"><strong>You</strong><p className="whitespace-pre-wrap">{unsent}</p></article>}
      {(sending || stillRunning) && <p className="project-empty">{sending ? 'Companion is working on a reply…' : STILL_RUNNING}</p>}
    </div>}
    {on && sessionId && <FreshConversation sessionId={sessionId} workspaceId={workspaceId} companion
      protectedChat={(conversation.data?.protectionLevel ?? 0) >= 3} busy={sending || stillRunning} />}
    <form onSubmit={event => { event.preventDefault(); submit(); }}>
      <label htmlFor="project-message">{on ? 'Message Companion' : 'Idea for later'}</label>
      <textarea id="project-message" rows={3} value={text} maxLength={CHAT_MESSAGE_MAX_CHARS} disabled={saving}
        placeholder={on ? 'What should happen next?' : 'Write it down now, pick it up later'}
        onChange={event => { setText(event.target.value); setSaved(false); }}
        onKeyDown={event => {
          if (on && event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) { event.preventDefault(); submit(); }
        }} />
      {error && <p role="alert" className="project-error">{error}</p>}
      {saved && <p role="status" className="project-saved">Saved for later. <Link href="/tasks">Open to-dos</Link></p>}
      {on && connection !== 'connected' && <p role="status" className="project-saved">Reconnecting live updates…</p>}
      <div className="project-actions">
        <button type="button" className="desk-secondary" disabled={!text.trim() || saving} onClick={() => void saveForLater()}><ClipboardList size={16} aria-hidden />Save for later</button>
        {on && <button type="submit" className="desk-primary" disabled={!text.trim() || saving || sending || restarting}><Send size={16} aria-hidden />{sending ? 'Waiting for reply…' : 'Send to Companion'}</button>}
      </div>
    </form>
  </section>;
}
