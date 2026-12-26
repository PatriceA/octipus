import { Play } from 'lucide-react';
import { useRef } from 'react';
import { startedThreadSchema, type StartedThread } from '../../../src/shared/companion-threads';
import { useSessionValue } from '@/components/chat/use-session-value';
import { api, ApiError } from '@/lib/api';
import { randomUuid } from '@/lib/random-id';
import { firstLine } from '@/lib/utils';

const EMPTY = {
  request: '', title: '', error: '', sending: false,
  /** The request key of each content whose end is not known: sending one again takes the same key. */
  keys: {} as Record<string, string>,
};

/** No answer, or a proxy's: the server may have done it. */
export const lostAnswer = (error: unknown) => !(error instanceof ApiError) || [502, 503, 504].includes(error.status);
export const REQUEST_FIELD = 'new-thread-request';

/**
 * Starts a thread without Companion. What is typed, and a request under way,
 * stay with the workspace they were made in and outlive the page.
 */
export function NewThread({ onStarted, onClose }: { onStarted: (thread: StartedThread) => void; onClose: () => void }) {
  const [draft, setDraft] = useSessionValue('new-thread', null, EMPTY);
  const { sending } = draft;
  const busy = useRef(false);
  const field = useRef<HTMLTextAreaElement>(null);
  const request = draft.request.trim();
  const suggested = firstLine(request);

  async function start() {
    if (!request || sending || busy.current) return;
    busy.current = true;
    const body = { title: draft.title.trim() || suggested, request };
    const content = JSON.stringify(body);
    const requestKey = draft.keys[content] ?? randomUuid();
    setDraft(current => ({ ...current, error: '', sending: true, keys: { ...current.keys, [content]: requestKey } }));
    try {
      const thread = startedThreadSchema.parse(await api.post('/companion/threads', { ...body, requestKey }));
      // Settled: the same words are a new thread from here on.
      setDraft(({ keys: { [content]: _done, ...keys } }) => ({ ...EMPTY, keys }));
      onStarted(thread);
    } catch (reason) {
      setDraft(current => ({ ...current, sending: false, error: lostAnswer(reason)
        ? 'The connection was lost. The thread may have started. Sending the same text again does not start it twice.'
        : reason instanceof Error ? reason.message : String(reason) }));
      // The button it was sent with was disabled meanwhile.
      if (document.activeElement === document.body) field.current?.focus();
    } finally { busy.current = false; }
  }

  return <form id="new-thread" aria-label="New thread" className="project-form" onSubmit={event => { event.preventDefault(); void start(); }}
    onKeyDown={event => { if (event.key === 'Escape' && !event.nativeEvent.isComposing) { event.preventDefault(); onClose(); } }}>
    <label htmlFor={REQUEST_FIELD}>What should be done?</label>
    <textarea ref={field} id={REQUEST_FIELD} rows={3} required maxLength={20_000} readOnly={sending} value={draft.request}
      onChange={event => { const { value } = event.target; setDraft(current => ({ ...current, request: value, error: '' })); }} />
    <label htmlFor="new-thread-title">Title <span>(optional)</span></label>
    <input id="new-thread-title" maxLength={200} readOnly={sending} value={draft.title} placeholder={suggested || 'The first line'}
      onChange={event => { const { value } = event.target; setDraft(current => ({ ...current, title: value, error: '' })); }} />
    {draft.error && <p role="alert" className="project-error">{draft.error}</p>}
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Close</button>
      <button type="submit" className="desk-primary" disabled={!request || sending}><Play size={16} aria-hidden />{sending ? 'Starting…' : 'Start thread'}</button>
    </div>
  </form>;
}
