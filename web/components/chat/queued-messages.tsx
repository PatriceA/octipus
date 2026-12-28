'use client';

import { ArrowUpRight, GripVertical, Pencil, Square, Trash2 } from 'lucide-react';
import { useState } from 'react';
import type { QueuedChatMessage } from '../../../src/shared/gateway-protocol';
import { cn } from '@/lib/utils';

/**
 * The person's own messages waiting for this conversation's turn (steering
 * v2, S7), above the composer: edit, delete, steer now and drag to reorder.
 * "Stop & send" stands in for "Steer now" where the running turn takes no
 * steer (`cannotSteer`, the reason the server gave).
 */
export interface QueuedMessagesProps {
  sessionId: string;
  items: QueuedChatMessage[];
  /** A turn is running: "Steer now" and "Stop & send" apply. */
  running: boolean;
  /** Messages the running turn could not take as a steer: id → why. */
  cannotSteer: Record<string, string>;
  onHold: (id: string) => void;
  onSave: (id: string, content: string) => void;
  onRelease: (id: string) => void;
  onDelete: (id: string) => void;
  onSteer: (id: string) => void;
  onStopAndSend: (id: string) => void;
  onReorder: (ids: string[]) => void;
  /** The unsaved text of a message being edited; null once there is none. */
  onDraft: (id: string, draft: string | null) => void;
}

const moved = (ids: string[], from: number, to: number): string[] => {
  const next = [...ids];
  const [id] = next.splice(from, 1);
  next.splice(Math.max(0, Math.min(next.length, to)), 0, id);
  return next;
};

export function QueuedMessages({ sessionId, items, running, cannotSteer, onHold, onSave, onRelease, onDelete, onSteer, onStopAndSend, onReorder, onDraft }: QueuedMessagesProps) {
  const [editing, setEditing] = useState<{ sessionId: string; id: string; draft: string } | null>(null);
  const [dragging, setDragging] = useState<string | null>(null);
  // The message left the queue: the page has its text. Another session's edit
  // waits until that session is open again.
  if (editing?.sessionId === sessionId && !items.some(item => item.id === editing.id)) setEditing(null);
  if (!items.length) return null;
  const pending = items.filter((item) => item.status === 'pending').map((item) => item.id);
  const cancelEdit = (id: string) => {
    onDraft(id, null);
    onRelease(id);
    setEditing(null);
  };
  const move = (id: string, by: number) => {
    const at = pending.indexOf(id);
    if (at < 0 || at + by < 0 || at + by >= pending.length) return;
    onReorder(moved(pending, at, at + by));
  };

  return (
    <section aria-label="Queued messages" className="mb-2 flex flex-col gap-1.5" data-testid="queued-messages">
      <h2 className="px-1 text-[11px] font-medium text-on-surface-variant">
        {items.length === 1 ? '1 message waits for this turn' : `${items.length} messages wait for this turn`}
      </h2>
      <ol className="flex flex-col gap-1.5">
        {items.map((item) => {
          const isPending = item.status === 'pending';
          const isEditing = editing?.id === item.id;
          const steerRefusal = cannotSteer[item.id];
          // One with files steers an agent that takes them mid-turn; the server says when not.
          const steerable = !item.content.trimStart().startsWith('/');
          return (
            <li key={item.id}
              aria-label={`Queued: ${item.content}`}
              data-status={item.status}
              draggable={isPending && !isEditing}
              onDragStart={(event) => { setDragging(item.id); event.dataTransfer.effectAllowed = 'move'; event.dataTransfer.setData('text/plain', item.id); }}
              onDragEnd={() => setDragging(null)}
              onDragOver={(event) => { if (dragging && isPending) event.preventDefault(); }}
              onDrop={(event) => {
                event.preventDefault();
                const from = dragging ? pending.indexOf(dragging) : -1;
                const to = pending.indexOf(item.id);
                setDragging(null);
                if (from >= 0 && to >= 0 && from !== to) onReorder(moved(pending, from, to));
              }}
              className={cn('flex items-start gap-2 rounded-xl border border-outline-variant/40 bg-surface-container px-2.5 py-2 text-sm',
                dragging === item.id && 'opacity-50')}>
              {isPending && !isEditing && (
                <button type="button" aria-label="Reorder: arrow keys move it" title="Drag, or use the arrow keys, to reorder"
                  onKeyDown={(event) => {
                    if (event.key === 'ArrowUp' || event.key === 'ArrowDown') {
                      event.preventDefault();
                      move(item.id, event.key === 'ArrowUp' ? -1 : 1);
                    }
                  }}
                  className="mt-0.5 cursor-grab rounded p-0.5 text-on-surface-variant hover:bg-surface-container-high">
                  <GripVertical className="h-4 w-4" aria-hidden />
                </button>
              )}
              <div className="min-w-0 flex-1">
                {isEditing ? (
                  <form onSubmit={(event) => {
                    event.preventDefault();
                    const content = editing.draft.trim();
                    if (!content) return;
                    onDraft(item.id, null);
                    onSave(item.id, content);
                    setEditing(null);
                  }}>
                    <label className="sr-only" htmlFor={`queued-${item.id}`}>Edit queued message</label>
                    <textarea id={`queued-${item.id}`} autoFocus value={editing.draft} rows={2}
                      onChange={(event) => {
                        const draft = event.target.value;
                        setEditing({ ...editing, draft });
                        onDraft(item.id, draft.trim() && draft !== item.content ? draft : null);
                      }}
                      onKeyDown={(event) => {
                        if (event.key === 'Escape') { event.preventDefault(); cancelEdit(item.id); }
                        if (event.key === 'Enter' && !event.shiftKey) { event.preventDefault(); event.currentTarget.form?.requestSubmit(); }
                      }}
                      className="w-full resize-none rounded-lg border border-outline-variant/40 bg-surface px-2 py-1 text-sm text-on-surface" />
                    <div className="mt-1 flex justify-end gap-2 text-xs">
                      <button type="button" onClick={() => cancelEdit(item.id)} className="text-on-surface-variant hover:text-on-surface">Cancel</button>
                      <button type="submit" className="font-medium text-primary">Save</button>
                    </div>
                  </form>
                ) : (
                  <>
                    <p className="whitespace-pre-wrap break-words text-on-surface">{item.content}</p>
                    {item.status === 'interrupted' && <p className="mt-0.5 text-xs text-on-surface-variant">It was starting when the server restarted. It is not run again; send it again if you still need it.</p>}
                    {isPending && item.heldUntil && <p className="mt-0.5 text-xs text-on-surface-variant">Being edited; it waits until the edit is saved.</p>}
                    {isPending && steerRefusal && running && <p className="mt-0.5 text-xs text-on-surface-variant">{steerRefusal}</p>}
                  </>
                )}
              </div>
              {!isEditing && (
                <div className="flex shrink-0 items-center gap-0.5">
                  {isPending && running && (steerRefusal || !steerable ? (
                    <button type="button" onClick={() => onStopAndSend(item.id)} title="Stop the running turn and run this message next"
                      className="flex items-center gap-1 rounded-full px-2 py-0.5 text-xs text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface">
                      <Square className="h-3 w-3 fill-current" aria-hidden />Stop &amp; send
                    </button>
                  ) : (
                    <button type="button" onClick={() => onSteer(item.id)} title="Send it into the running turn now"
                      className="flex items-center gap-1 rounded-full px-2 py-0.5 text-xs text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface">
                      <ArrowUpRight className="h-3.5 w-3.5" aria-hidden />Steer now
                    </button>
                  ))}
                  {isPending && (
                    <button type="button" aria-label="Edit queued message" onClick={() => { if (editing) cancelEdit(editing.id); onHold(item.id); setEditing({ sessionId, id: item.id, draft: item.content }); }}
                      className="rounded-full p-1 text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface">
                      <Pencil className="h-3.5 w-3.5" aria-hidden />
                    </button>
                  )}
                  <button type="button" aria-label="Delete queued message" onClick={() => onDelete(item.id)}
                    className="rounded-full p-1 text-on-surface-variant hover:bg-surface-container-high hover:text-error">
                    <Trash2 className="h-3.5 w-3.5" aria-hidden />
                  </button>
                </div>
              )}
            </li>
          );
        })}
      </ol>
    </section>
  );
}
