'use client';

import { X } from 'lucide-react';
import { Markdown } from '@/components/ui/markdown-renderer';

/** A `/btw` question and its answer (`null` while it is being answered). */
export interface SideAnswer {
  question: string;
  answer: string | null;
}

/** The answer to `/btw`, above the composer. It is not part of the conversation. */
export function SideQuestionCard({ question, answer, onClose }: SideAnswer & { onClose: () => void }) {
  return (
    <section aria-label="Side question" className="mb-2 rounded-xs border border-outline-variant/30 bg-surface-container p-3 text-sm">
      <div className="flex items-start justify-between gap-2">
        <p className="min-w-0 break-words font-medium text-on-surface">{question || 'Side question'}</p>
        <button type="button" onClick={onClose} aria-label="Close side question"
          className="rounded p-0.5 text-on-surface-variant hover:bg-surface-container-highest hover:text-on-surface">
          <X className="h-4 w-4" aria-hidden />
        </button>
      </div>
      <div className="mt-1 max-h-64 overflow-y-auto text-on-surface" aria-live="polite">
        {answer === null ? <span className="text-on-surface-variant">Answering…</span> : <Markdown content={answer} />}
      </div>
      <p className="mt-2 text-xs text-on-surface-variant">Only here: not saved, and not part of the conversation.</p>
    </section>
  );
}
