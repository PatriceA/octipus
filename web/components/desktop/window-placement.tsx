import { Grid2X2, Move, X } from 'lucide-react';
import { useLayoutEffect, useRef, useState, type CSSProperties, type PointerEvent } from 'react';
import { createPortal } from 'react-dom';
import { PaneControl } from './pane-control';
import type { PaneBounds } from './pane-store';

export const fullWindow: PaneBounds = { x: 0, y: 0, width: 1, height: 1 };

export interface WindowPattern {
  id: string;
  title: string;
  slots: { label: string; bounds: PaneBounds }[];
}

const position = (label: string, x: number, y: number, width: number, height: number) =>
  ({ label, bounds: { x, y, width, height } });

export function windowCapacity({ width, height }: { width: number; height: number }) {
  if (width < 700) return 1;
  if (height < 600) return width >= 1090 ? 3 : 2;
  if (width >= 1650) return 6;
  return width >= 1040 ? 4 : 3;
}

export function windowPatterns(count: number, width: number, height: number): WindowPattern[] {
  if (count < 2) return [{ id: 'full', title: 'Full window', slots: [position('Full window', 0, 0, 1, 1)] }];
  if (count === 2) {
    const split = (id: string, title: string, left: number, labels: [string, string]) => ({
      id, title, slots: [position(labels[0], 0, 0, left, 1), position(labels[1], left, 0, 1 - left, 1)],
    });
    const halves = split('halves', 'Halves', 0.5, ['Left half', 'Right half']);
    if (width < 1040) return [halves];
    return [
      halves,
      split('wide-left', 'Wide left', 0.64, ['Wide left', 'Narrow right']),
      split('wide-right', 'Wide right', 0.36, ['Narrow left', 'Wide right']),
    ];
  }
  if (count === 3) {
    const stack: WindowPattern = { id: 'stack', title: 'Stack on the right', slots: [
      position('Left half', 0, 0, 0.5, 1), position('Upper right', 0.5, 0, 0.5, 0.5),
      position('Lower right', 0.5, 0.5, 0.5, 0.5),
    ] };
    const mirror: WindowPattern = { id: 'mirrored-stack', title: 'Stack on the left', slots: [
      position('Upper left', 0, 0, 0.5, 0.5), position('Lower left', 0, 0.5, 0.5, 0.5),
      position('Right half', 0.5, 0, 0.5, 1),
    ] };
    const thirds: WindowPattern = { id: 'thirds', title: 'Thirds', slots: [
      position('Left third', 0, 0, 1 / 3, 1), position('Middle third', 1 / 3, 0, 1 / 3, 1),
      position('Right third', 2 / 3, 0, 1 / 3, 1),
    ] };
    if (height < 600) return [thirds];
    return width >= 1090 ? [stack, mirror, thirds] : [stack, mirror];
  }
  const columns = count === 4 ? 2 : 3;
  const rows = Math.ceil(count / columns);
  return [{ id: 'grid', title: 'Grid', slots: Array.from({ length: count }, (_, index) => {
    const row = Math.floor(index / columns);
    const column = index % columns;
    const width = 1 / Math.min(columns, count - row * columns);
    return position(`Row ${row + 1}, position ${column + 1}`, column * width, row / rows, width, 1 / rows);
  }) }];
}

export function boundsStyle({ x, y, width, height }: PaneBounds, workspace = false): CSSProperties {
  if (!workspace) return { left: `${x * 100}%`, top: `${y * 100}%`, width: `${width * 100}%`, height: `${height * 100}%` };
  const gap = 'var(--desktop-pane-gap)';
  return {
    left: `calc(${x * 100}% + ${gap})`,
    top: `calc(${y * 100}% + ${gap})`,
    width: `calc(${width * 100}% - ${gap} * 2)`,
    height: `calc(${height * 100}% - ${gap} * 2)`,
  };
}

export interface WindowPreview {
  id: string;
  title: string;
  bounds: PaneBounds;
  target: boolean;
}

interface Selection { pattern: WindowPattern; slot: number }

export function WindowPlacementPicker({ title, patterns, desk, confirm, preview, close, displaced }: {
  title: string;
  patterns: WindowPattern[];
  desk: HTMLElement;
  confirm: (selection: Selection) => void;
  preview: (selection: Selection | null) => void;
  close: () => void;
  displaced?: string;
}) {
  const panel = useRef<HTMLDialogElement>(null);

  useLayoutEffect(() => {
    const dialog = panel.current;
    if (!dialog) return;
    dialog.showModal();
    return () => { if (dialog.open) dialog.close(); };
  }, []);

  return createPortal(<dialog ref={panel} className="desktop-placement-picker" aria-label={`Place ${title}`}
    onCancel={event => { event.preventDefault(); close(); }}
    onClick={event => { if (event.target === event.currentTarget) close(); }}>
    <div className="desktop-placement-panel">
      <header><h2>Place {title}</h2><PaneControl aria-label="Close placement" autoFocus onClick={close}><X size={18} aria-hidden /></PaneControl></header>
      {displaced && <p>{displaced} will stay open in the window switcher.</p>}
      <div className="desktop-placement-patterns" onPointerLeave={() => preview(null)}>
        {patterns.map(pattern => <div key={pattern.id} role="group" aria-label={pattern.title}>
          <div className="desktop-placement-pattern">
            {pattern.slots.map(({ label, bounds }, slot) => <button key={label} type="button" aria-label={label}
              style={boundsStyle(bounds)}
              onPointerEnter={() => preview({ pattern, slot })}
              onFocus={() => preview({ pattern, slot })}
              onBlur={() => preview(null)}
              onClick={() => confirm({ pattern, slot })} />)}
          </div>
          <span>{pattern.title}</span>
        </div>)}
      </div>
    </div>
    <div aria-hidden className="desktop-placement-modal-shade" />
    <div className="desktop-placement-preview-target" />
  </dialog>, desk);
}

export function WindowPlacementPreview({ windows }: { windows: WindowPreview[] }) {
  if (!windows.length) return null;
  return <div aria-hidden className="desktop-placement-preview">
    {windows.map(window => <div key={window.id} className="desktop-placement-outline" style={boundsStyle(window.bounds, true)}
      data-target={window.target || undefined} data-testid={window.target ? 'desktop-snap-preview' : undefined}>
      <span>{window.title}</span>
    </div>)}
  </div>;
}

const steps: Record<string, [number, number]> = {
  ArrowLeft: [-0.025, 0], ArrowRight: [0.025, 0], ArrowUp: [0, -0.025], ArrowDown: [0, 0.025],
};

function translate(bounds: PaneBounds, dx: number, dy: number): PaneBounds {
  const width = Math.min(0.76, bounds.width);
  const height = Math.min(0.85, bounds.height);
  return { width, height, x: Math.max(0, Math.min(1 - width, bounds.x + dx)),
    y: Math.max(0, Math.min(1 - height, bounds.y + dy)) };
}

function targetAt(x: number, y: number, rect: DOMRect, patterns: WindowPattern[]): Selection | null {
  const left = x <= rect.left + 38;
  const right = x >= rect.right - 38;
  const top = y <= rect.top + 38;
  const bottom = y >= rect.bottom - 38;
  if (!left && !right && !top && !bottom) return null;
  const candidates = patterns[0]?.slots.length === 3 && patterns.some(pattern => pattern.id === 'stack')
    ? patterns.filter(pattern => pattern.id === (left && (top || bottom) ? 'mirrored-stack' : 'stack'))
    : patterns.slice(0, 1);
  const pattern = candidates[0];
  if (!pattern || pattern.slots.length < 2) return null;
  const px = (x - rect.left) / rect.width;
  const py = (y - rect.top) / rect.height;
  const distances = pattern.slots.map(({ bounds }) =>
    Math.hypot(px - bounds.x - bounds.width / 2, py - bounds.y - bounds.height / 2));
  return { pattern, slot: distances.indexOf(Math.min(...distances)) };
}

export function useWindowPlacement(title: string, bounds: PaneBounds, enabled: boolean, {
  patterns, place, save, snap, preview,
}: {
  patterns: WindowPattern[];
  place: () => void;
  save: (bounds: PaneBounds) => void;
  snap: (selection: Selection) => void;
  preview: (selection: Selection | null) => void;
}) {
  const drag = useRef<{ pointer: number; x: number; y: number; bounds: PaneBounds; rect: DOMRect } | null>(null);
  const [moving, setMoving] = useState<PaneBounds | null>(null);

  function reset() {
    if (!drag.current) return;
    drag.current = null;
    setMoving(null);
    preview(null);
  }

  function dragPosition(event: PointerEvent<HTMLButtonElement>) {
    const start = drag.current;
    if (!start || start.pointer !== event.pointerId) return;
    const dx = event.clientX - start.x;
    const dy = event.clientY - start.y;
    if (Math.hypot(dx, dy) < 6) return;
    return {
      bounds: translate(start.bounds, dx / start.rect.width, dy / start.rect.height),
      target: targetAt(event.clientX, event.clientY, start.rect, patterns),
    };
  }

  const controls = enabled && <>
    <PaneControl aria-label={`Move ${title}`} tooltip="Move window. Drag or use the arrow keys." className="desktop-pane-move"
      onPointerDown={event => {
        if (event.button !== 0 || !event.isPrimary) return;
        const rect = event.currentTarget.closest('.desktop-pane-grid')?.getBoundingClientRect();
        if (!rect?.width || !rect.height) return;
        drag.current = { pointer: event.pointerId, x: event.clientX, y: event.clientY, bounds, rect };
        event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerMove={event => {
        if (drag.current?.pointer !== event.pointerId) return;
        const next = dragPosition(event);
        setMoving(next?.bounds ?? null);
        preview(next?.target ?? null);
      }}
      onPointerUp={event => {
        const next = dragPosition(event);
        reset();
        if (next?.target) snap(next.target);
        else if (next) save(next.bounds);
      }}
      onPointerCancel={reset}
      onLostPointerCapture={reset}
      onKeyDown={event => {
        if (event.key === 'Escape' && drag.current) {
          event.preventDefault();
          event.stopPropagation();
          reset();
          return;
        }
        const step = steps[event.key];
        if (step) { event.preventDefault(); save(translate(bounds, ...step)); }
      }}><Move size={15} aria-hidden /></PaneControl>
    <PaneControl aria-label={`Snap ${title}`} tooltip="Place window in a workspace layout" onClick={place}>
      <Grid2X2 size={15} aria-hidden />
    </PaneControl>
  </>;

  return { frame: boundsStyle(moving ?? bounds, true), controls, moving: !!moving };
}
