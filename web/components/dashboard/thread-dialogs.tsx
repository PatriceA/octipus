import { useLayoutEffect, useRef, useState, type ReactNode } from 'react';
import './project-home.css';

type Titled = { title: string };

export function ThreadDialog({ label, onClose, children }: { label: string; onClose: () => void; children: ReactNode }) {
  const dialog = useRef<HTMLDialogElement>(null);
  // The layout effect ends before the dialog leaves the page; closing it there gives the focus back.
  useLayoutEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);
  return <dialog ref={dialog} aria-labelledby="thread-dialog-title" className="project-dialog"
    // React's double effects close and reopen it before the event arrives.
    onClose={event => { if (!event.currentTarget.open) onClose(); }}>
    <div><h2 id="thread-dialog-title">{label}</h2>{children}</div>
  </dialog>;
}

export function CancelThread({ thread, onClose, onCancel }: { thread: Titled; onClose: () => void; onCancel: () => void }) {
  return <ThreadDialog label="Cancel this thread?" onClose={onClose}>
    <p>“{thread.title}” stops working at once and cannot be continued. Its session stays.</p>
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Keep it</button>
      <button type="button" className="desk-primary" onClick={() => { onClose(); onCancel(); }}>Cancel thread</button>
    </div>
  </ThreadDialog>;
}

/** A thread's outcome and criteria, which make it a goal. */
export function PromoteThread({ thread, onClose, onPromote, onPromoted, onLateError }: {
  thread: Titled; onClose: () => void;
  /** Answers with what went wrong, or nothing. */
  onPromote: (goal: { outcome: string; acceptanceCriteria: string[] }) => Promise<string | undefined>;
  /** Closes the dialog. */
  onPromoted: () => void;
  /** Something went wrong after the dialog was closed. */
  onLateError: (problem: string) => void;
}) {
  const [outcome, setOutcome] = useState('');
  const [criteria, setCriteria] = useState('');
  const [error, setError] = useState('');
  const [saving, setSaving] = useState(false);
  const form = useRef<HTMLFormElement>(null);
  const field = useRef<HTMLInputElement>(null);
  const acceptanceCriteria = criteria.split('\n').map(line => line.trim()).filter(Boolean);

  async function save() {
    if (saving) return;
    if (acceptanceCriteria.length > 50 || acceptanceCriteria.some(line => line.length > 2000)) {
      setError('Use at most 50 lines of 2,000 characters each.');
      return;
    }
    setSaving(true); setError('');
    const problem = await onPromote({ outcome: outcome.trim(), acceptanceCriteria });
    setSaving(false);
    if (!problem) onPromoted();
    else if (form.current) {
      setError(problem);
      // The button it was sent with was disabled meanwhile.
      if (!document.activeElement?.matches('input, textarea')) field.current?.focus();
    }
    else onLateError(problem);
  }

  return <ThreadDialog label="Turn into a goal" onClose={onClose}>
    <p>“{thread.title}” goes on as a goal. It is done when every point below is verified.</p>
    <form ref={form} className="project-form" onSubmit={event => { event.preventDefault(); void save(); }}>
      <label htmlFor="promote-outcome">Desired outcome</label>
      <input ref={field} id="promote-outcome" required maxLength={4000} readOnly={saving} value={outcome} onChange={event => setOutcome(event.target.value)} />
      <label htmlFor="promote-criteria">How to tell it is done, one point per line</label>
      <textarea id="promote-criteria" rows={4} required readOnly={saving} value={criteria} onChange={event => setCriteria(event.target.value)} />
      {error && <p role="alert" className="project-error">{error}</p>}
      <div className="project-actions">
        <button type="button" className="desk-secondary" onClick={onClose}>Not now</button>
        <button type="submit" className="desk-primary" disabled={saving || !outcome.trim() || !acceptanceCriteria.length}>{saving ? 'Saving…' : 'Turn into a goal'}</button>
      </div>
    </form>
  </ThreadDialog>;
}
