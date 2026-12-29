import {
  Activity, ArrowRightLeft, BellRing, BookOpen, Boxes, ChartNoAxesColumn, Cpu, Files,
  GitCompare, Link2, ListChecks, MessagesSquare, Monitor, SlidersHorizontal, Sparkles, X,
} from 'lucide-react';
import { useEffect, useId, useRef, type ReactNode } from 'react';
import { cn } from '@/lib/utils';

const groups = [
  ['Overview', [
    ['activity', 'Activity', Activity],
    ['usage', 'Usage', ChartNoAxesColumn],
    ['context', 'Context', Boxes],
  ]],
  ['Work', [
    ['files', 'Files', Files],
    ['changes', 'Changes', GitCompare],
    ['monitor', 'Monitors', BellRing],
    ['learning', 'Learning', BookOpen],
    ['handover', 'Turn into…', ArrowRightLeft],
    ['guests', 'Guest links', Link2],
  ]],
  ['Preferences', [
    ['models', 'Models', Cpu],
    ['environment', 'Environment', Monitor],
    ['skills', 'Skills', Sparkles],
    ['output', 'Output', MessagesSquare],
  ]],
] as const;

export type SessionTool = typeof groups[number][1][number][0] | 'plan';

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

  const title = groups.flatMap(([, items]) => [...items]).find(([id]) => id === tool)?.[1] ?? 'Plan';

  return <dialog ref={dialog} aria-labelledby={titleId} onCancel={event => {
    event.preventDefault();
    onClose();
  }} onClick={event => { if (event.target === event.currentTarget) onClose(); }}
    className="fixed inset-0 m-auto h-[min(39rem,calc(100dvh-2rem))] max-h-none w-[min(51rem,calc(100%-1rem))] max-w-none overflow-hidden rounded-2xl border border-outline-variant/70 bg-surface-container p-0 text-on-surface shadow-2xl backdrop:bg-black/40 backdrop:backdrop-blur-sm">
    <div className="flex h-full flex-col">
      <header className="flex items-center gap-2 border-b border-outline-variant/50 px-3 py-2 sm:px-5">
        <SlidersHorizontal size={16} aria-hidden className="text-on-surface-variant" />
        <h2 id={titleId} className="mr-auto text-sm font-semibold">Session tools</h2>
        <button type="button" aria-pressed={tool === 'plan'} onClick={() => onChange('plan')}
          className="flex items-center gap-2 rounded-full bg-primary/10 px-4 py-2 text-sm font-medium text-primary hover:bg-primary/15 aria-pressed:bg-primary aria-pressed:text-on-primary">
          <ListChecks size={17} aria-hidden /> Plan
        </button>
        <button type="button" aria-label="Close session tools" title="Close session tools"
          className="rounded-full p-2 text-on-surface-variant hover:bg-surface-container-high" onClick={onClose}>
          <X size={18} aria-hidden />
        </button>
      </header>
      <div className="flex min-h-0 flex-1 flex-col sm:flex-row">
        <nav aria-label="Session tools" className="grid max-h-[32dvh] shrink-0 grid-cols-3 gap-1 overflow-auto sm:flex sm:max-h-none overscroll-contain border-b border-outline-variant/50 bg-surface-container-low p-2 sm:w-44 sm:flex-col sm:gap-4 sm:border-r sm:border-b-0 sm:py-4">
          {groups.map(([group, items]) => <div key={group} className="contents gap-0.5 sm:flex sm:flex-col">
            <span className="hidden px-3 pb-1 text-[11px] font-medium text-on-surface-variant sm:block">{group}</span>
            {items.map(([id, label, Icon]) => <button key={id} type="button" aria-pressed={tool === id}
              className={cn('flex items-center justify-center gap-2.5 rounded-xl py-2 text-xs sm:justify-start sm:px-3 sm:text-[13px] hover:bg-surface-container-high',
                tool === id ? 'bg-primary/10 font-semibold text-primary' : 'text-on-surface')}
              onClick={() => onChange(id)}><Icon size={16} aria-hidden className="hidden sm:block" />{label}</button>)}
          </div>)}
        </nav>
        <div key={tool} className="min-w-0 flex-1 overflow-y-auto overscroll-contain p-4 [overflow-wrap:anywhere] sm:p-6">
          <h3 className="mb-4 text-lg font-semibold tracking-tight">{title}</h3>
          {children}
        </div>
      </div>
    </div>
  </dialog>;
}
