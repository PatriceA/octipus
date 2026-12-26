'use client';

import { useEffect, useRef, useState, useSyncExternalStore } from 'react';
import { diffLineClass } from './diff-view';

/** Comments on lines of a chat's diffs and files, kept until they go into a message. */
export interface LineComment {
  id: number;
  path: string;
  /** In the old file for a removed line, else in the new one. */
  line: number;
  removed: boolean;
  quote: string;
  note: string;
}

const NONE: readonly LineComment[] = [];
const bySession = new Map<string, readonly LineComment[]>();
const listeners = new Set<() => void>();
let lastId = 0;

function subscribe(listener: () => void) {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

function put(sessionId: string, next: readonly LineComment[]) {
  bySession.set(sessionId, next);
  listeners.forEach(listener => listener());
}

function useLineComments(sessionId: string) {
  return useSyncExternalStore(subscribe, () => bySession.get(sessionId) ?? NONE, () => NONE);
}

const current = (sessionId: string) => bySession.get(sessionId) ?? NONE;

export function commentsMessage(comments: readonly LineComment[]): string {
  const ordered = [...comments].sort((a, b) => a.path.localeCompare(b.path) || a.line - b.line);
  return ['Comments on specific lines:', ...ordered.map(c =>
    `- ${c.path}, ${c.removed ? 'removed line' : 'line'} ${c.line}: \`${c.quote.trim().slice(0, 200)}\`\n  ${c.note.replaceAll('\n', '\n  ')}`,
  )].join('\n');
}

/** A patch (or a file, every line unchanged) whose lines take comments. */
export function ReviewableLines({ sessionId, path, patch, firstLine, className, wrap }: {
  sessionId: string;
  path: string;
  patch: string;
  firstLine: number;
  className?: string;
  wrap?: boolean;
}) {
  const comments = useLineComments(sessionId);
  const [open, setOpen] = useState<number | null>(null);
  let before = firstLine;
  let after = firstLine;
  const text = wrap ? 'min-w-0 whitespace-pre-wrap break-words pr-2' : 'whitespace-pre pr-2';
  return (
    <div className={`overflow-auto rounded border border-outline-variant bg-surface-container-lowest font-mono text-[11px] leading-relaxed ${className ?? ''}`}>
      {(patch ? patch.split('\n') : []).map((row, i) => {
        const sign = row.charAt(0);
        // The note that a patch was cut short is not a line of the file.
        if (sign !== '+' && sign !== '-' && sign !== ' ') return <div key={`${i}:${row}`} className="px-2 text-on-surface-variant">{row}</div>;
        const removed = sign === '-';
        const line = removed ? before : after;
        if (sign !== '+') before++;
        if (sign !== '-') after++;
        const quote = row.slice(1);
        const name = `${removed ? 'removed line' : 'line'} ${line}`;
        const here = comments.filter(c => c.path === path && c.removed === removed && c.line === line && c.quote === quote);
        return (
          <div key={`${i}:${row}`}>
            <div className={`flex ${diffLineClass(sign)}`}>
              <button type="button" aria-label={`Comment on ${name}`} title={`Comment on ${name}`} aria-expanded={open === i}
                onClick={() => setOpen(open === i ? null : i)}
                className="w-10 shrink-0 cursor-pointer select-none pr-2 text-right align-top opacity-60 hover:underline hover:opacity-100">
                {line}
              </button>
              <span className={text}>{row}</span>
            </div>
            {here.map(c => (
              <div key={c.id} className="flex items-start gap-2 border-l-2 border-primary bg-surface-container px-3 py-1 font-sans text-xs text-on-surface">
                <p className="min-w-0 flex-1 whitespace-pre-wrap break-words">{c.note}</p>
                <button type="button" className="shrink-0 underline" aria-label={`Remove comment on ${name}`}
                  onClick={() => put(sessionId, current(sessionId).filter(other => other.id !== c.id))}>Remove</button>
              </div>
            ))}
            {open === i && <CommentInput label={`Comment on ${name}`} onCancel={() => setOpen(null)} onSave={(note) => {
              put(sessionId, [...current(sessionId), { id: ++lastId, path, line, removed, quote, note }]);
              setOpen(null);
            }} />}
          </div>
        );
      })}
    </div>
  );
}

function CommentInput({ label, onSave, onCancel }: { label: string; onSave: (note: string) => void; onCancel: () => void }) {
  const [note, setNote] = useState('');
  const input = useRef<HTMLTextAreaElement>(null);
  useEffect(() => input.current?.focus(), []);
  const save = () => { if (note.trim()) onSave(note.trim()); };
  return (
    <div className="space-y-1 bg-surface-container px-3 py-2 font-sans text-xs">
      <textarea ref={input} aria-label={label} rows={2} value={note} onChange={event => setNote(event.target.value)}
        onKeyDown={(event) => {
          if (event.key === 'Escape') {
            // Only this box closes, not the panel around it.
            event.preventDefault();
            event.stopPropagation();
            onCancel();
          } else if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) {
            event.preventDefault();
            save();
          }
        }}
        className="w-full rounded border border-outline-variant bg-surface-container-lowest p-2 text-on-surface" />
      <div className="flex gap-3">
        <button type="button" className="underline disabled:opacity-40" disabled={!note.trim()} onClick={save}>Save comment</button>
        <button type="button" className="underline" onClick={onCancel}>Cancel</button>
      </div>
    </div>
  );
}

/** The chat's pending comments: into the message box as one block, or away. */
export function LineCommentBar({ sessionId, onAdd }: { sessionId: string; onAdd: (message: string) => void }) {
  const comments = useLineComments(sessionId);
  if (!comments.length) return null;
  return (
    <div className="sticky bottom-0 flex shrink-0 flex-wrap items-center gap-3 border-t border-outline-variant bg-surface-container px-3 py-2 text-sm">
      <span role="status" className="mr-auto">{comments.length} line {comments.length === 1 ? 'comment' : 'comments'}</span>
      <button type="button" className="underline" onClick={() => put(sessionId, NONE)}>Discard</button>
      <button type="button" className="rounded bg-primary px-3 py-1 text-on-primary hover:opacity-90"
        onClick={() => { put(sessionId, NONE); onAdd(commentsMessage(comments)); }}>Add to message</button>
    </div>
  );
}
