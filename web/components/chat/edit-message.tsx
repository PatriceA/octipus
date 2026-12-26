'use client';

import { useEffect, useRef, useState } from 'react';

/**
 * Edit and resend, in place of the message's bubble. `onSend` answers why the
 * message was not sent, and the text stays here; once it is sent the chat
 * drops this message and with it this form.
 */
export function EditMessage({ text, hasFiles, onSend, onCancel }: {
  text: string;
  hasFiles: boolean;
  onSend: (text: string) => Promise<string | undefined>;
  onCancel: () => void;
}) {
  const [draft, setDraft] = useState(text);
  const [sending, setSending] = useState(false);
  const [error, setError] = useState<string>();
  const input = useRef<HTMLTextAreaElement>(null);
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    const field = input.current;
    field?.focus();
    field?.setSelectionRange(field.value.length, field.value.length);
    return () => { mounted.current = false; };
  }, []);

  const canSend = !sending && (draft.trim().length > 0 || hasFiles);
  const send = async () => {
    if (!canSend) return;
    setSending(true);
    setError(undefined);
    const refused = await onSend(draft.trim());
    if (!mounted.current) return;
    setSending(false);
    setError(refused);
  };

  return (
    <form className="flex w-full flex-col gap-2 rounded-2xl border border-outline-variant bg-surface-container p-3" aria-label="Edit message"
      onSubmit={event => { event.preventDefault(); void send(); }}>
      <textarea ref={input} aria-label="Message text" value={draft} rows={Math.min(10, Math.max(2, draft.split('\n').length))}
        className="w-full resize-y rounded-lg bg-surface px-3 py-2 text-sm text-on-surface outline-hidden focus-visible:ring-2 focus-visible:ring-primary"
        onChange={event => setDraft(event.target.value)}
        onKeyDown={event => {
          if (event.nativeEvent.isComposing) return;
          if (event.key === 'Escape') { event.preventDefault(); onCancel(); }
          if (event.key === 'Enter' && !event.shiftKey) { event.preventDefault(); void send(); }
        }} />
      <p className="text-xs text-on-surface-variant">
        Everything after this message leaves the chat. Changes already made to files or elsewhere stay.
      </p>
      {error && <p role="alert" className="text-xs text-error">{error}</p>}
      <div className="flex justify-end gap-2 text-sm">
        <button type="button" className="rounded-lg px-3 py-1.5 text-on-surface-variant hover:bg-surface-container-high" onClick={onCancel}>Cancel</button>
        <button type="submit" disabled={!canSend} className="rounded-lg bg-primary px-3 py-1.5 text-on-primary disabled:opacity-50">
          {sending ? 'Sending…' : 'Send'}
        </button>
      </div>
    </form>
  );
}
