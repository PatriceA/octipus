import { MoreHorizontal } from 'lucide-react';
import { useEffect, useRef, useState, type KeyboardEvent } from 'react';

/** What else can be done with a thread. */
export function ThreadMenu({ title, disabled, items }: {
  title: string; disabled: boolean; items: { label: string; run: () => void }[];
}) {
  const [open, setOpen] = useState(false);
  const root = useRef<HTMLSpanElement>(null);
  const button = useRef<HTMLButtonElement>(null);
  const menu = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    if (!open) return;
    menu.current?.querySelector('button')?.focus({ preventScroll: true });
    // It opens below its button: near the lower edge the list makes room for all of it.
    menu.current?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
    const outside = (event: PointerEvent) => { if (!root.current?.contains(event.target as Node)) setOpen(false); };
    document.addEventListener('pointerdown', outside);
    return () => document.removeEventListener('pointerdown', outside);
  }, [open]);
  const close = () => { setOpen(false); button.current?.focus(); };

  function move(event: KeyboardEvent) {
    if (event.key === 'Tab') { setOpen(false); return; }
    if (event.key === 'Escape') { event.preventDefault(); close(); return; }
    const all = [...menu.current?.querySelectorAll('button') ?? []];
    const at = all.findIndex(item => item === document.activeElement);
    const target = { ArrowDown: (at + 1) % all.length, ArrowUp: (at - 1 + all.length) % all.length, Home: 0, End: all.length - 1 }[event.key];
    if (target === undefined) return;
    event.preventDefault();
    all[target]?.focus();
  }

  return <span ref={root} className="thread-menu">
    <button ref={button} type="button" aria-label={`More actions: ${title}`} aria-haspopup="menu" aria-expanded={open} disabled={disabled}
      onClick={() => setOpen(!open)}><MoreHorizontal size={18} aria-hidden /></button>
    {open && <span ref={menu} role="menu" aria-label={`Actions: ${title}`} onKeyDown={move}>
      {items.map(({ label, run }) => <button key={label} type="button" role="menuitem" tabIndex={-1} onClick={() => { close(); run(); }}>{label}</button>)}
    </span>}
  </span>;
}
