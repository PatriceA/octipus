import { X } from 'lucide-react';
import { useEffect, useId, useRef, type ReactNode } from 'react';
import { cn } from '@/lib/utils';

const tools = [
  ['activity', 'Activity'],
  ['usage', 'Usage'],
  ['context', 'Context'],
  ['models', 'Models'],
  ['environment', 'Environment'],
  ['output', 'Output'],
  ['files', 'Files'],
  ['changes', 'Changes'],
  ['plan', 'Plan'],
  ['skills', 'Skills'],
  ['monitor', 'Monitors'],
  ['learning', 'Learning'],
] as const;

export type SessionTool = typeof tools[number][0];

export function SessionTools({ tool, onChange, onClose, children }: {
  tool: SessionTool;
  onChange: (tool: SessionTool) => void;
  onClose: () => void;
  children: ReactNode;
}) {
  const titleId = useId();
  const dialog = useRef<HTMLDialogElement>(null);

  useEffect(() => {
    const node = dialog.current;
    if (node && !node.open) node.showModal();
    return () => { if (node?.open) node.close(); };
  }, []);

  return <dialog ref={dialog} aria-labelledby={titleId} onCancel={event => {
    event.preventDefault();
    onClose();
  }} onClick={event => { if (event.target === event.currentTarget) onClose(); }}
    className="fixed inset-0 m-auto max-h-[calc(100dvh-2rem)] w-[min(44rem,calc(100%-1rem))] overflow-hidden rounded-xl border border-outline-variant bg-surface-container p-0 text-on-surface shadow-xl backdrop:bg-black/50">
    <div className="flex max-h-[calc(100dvh-2rem)] min-w-0 flex-col">
      <div className="flex items-center justify-between border-b border-outline-variant/60 px-4 py-2">
        <h2 id={titleId} className="text-sm font-semibold">Session tools</h2>
        <button type="button" aria-label="Close session tools"
          className="rounded-md p-2 text-on-surface-variant hover:bg-surface-container-high" onClick={onClose}>
          <X size={16} aria-hidden />
        </button>
      </div>
      <nav aria-label="Session tools" className="flex flex-wrap gap-1 border-b border-outline-variant/60 p-2">
        {tools.map(([id, label]) => <button key={id} type="button" aria-pressed={tool === id}
          className={cn('rounded-md px-2.5 py-1.5 text-xs hover:bg-surface-container-high', tool === id && 'bg-primary-container font-medium text-primary')}
          onClick={() => onChange(id)}>{label}</button>)}
      </nav>
      <div className="min-h-0 min-w-0 overflow-y-auto overscroll-contain p-2">
        {children}
      </div>
    </div>
  </dialog>;
}
