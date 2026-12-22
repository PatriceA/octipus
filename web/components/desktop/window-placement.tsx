import { Move } from 'lucide-react';
import { useCallback, useId, useState, type PointerEvent } from 'react';
import { createPortal } from 'react-dom';
import { PaneControl } from './pane-control';
import type { PaneBounds } from './pane-store';

const snapTargets = [
  { title: 'Left half', bounds: { x: 0.01, y: 0.02, width: 0.485, height: 0.96 } },
  { title: 'Right half', bounds: { x: 0.505, y: 0.02, width: 0.485, height: 0.96 } },
  { title: 'Wide', bounds: { x: 0.1, y: 0.02, width: 0.8, height: 0.96 } },
] as const;

export const initialPageBounds: PaneBounds = { x: 0.02, y: 0.06, width: 0.48, height: 0.9 };

export function newWindowBounds(occupied: (PaneBounds | undefined)[]): PaneBounds {
  const slots = [
    { x: 0.5, y: 0.06, width: 0.48, height: 0.9 },
    initialPageBounds,
    ...Array.from({ length: 10 }, (_, index) => ({
      x: 0.11 + index * 0.024, y: 0.1 + index * 0.012, width: 0.56, height: 0.73,
    })),
  ];
  return slots.find(slot => !occupied.some(bounds => bounds
    && Math.abs(bounds.x - slot.x) < 0.025 && Math.abs(bounds.y - slot.y) < 0.024))
    ?? slots[occupied.length % slots.length];
}

function frame(bounds: PaneBounds) {
  return { left: `${bounds.x * 100}%`, top: `${bounds.y * 100}%`, width: `${bounds.width * 100}%`, height: `${bounds.height * 100}%` };
}

function translate(bounds: PaneBounds, dx: number, dy: number): PaneBounds {
  return { ...bounds, x: Math.max(0, Math.min(1 - bounds.width, bounds.x + dx)),
    y: Math.max(0, Math.min(1 - bounds.height, bounds.y + dy)) };
}

const steps: Record<string, [number, number]> = {
  ArrowLeft: [-0.025, 0], ArrowRight: [0.025, 0], ArrowUp: [0, -0.025], ArrowDown: [0, 0.025],
};

function targetAt(x: number, y: number, rect: DOMRect) {
  if (y < rect.top - 36 || y > rect.bottom + 36) return;
  if (x <= rect.left + 32) return snapTargets[0];
  if (x >= rect.right - 32) return snapTargets[1];
  if (y <= rect.top + 28) return snapTargets[2];
}

export function useWindowPlacement<T extends HTMLElement>(
  title: string, bounds: PaneBounds, enabled: boolean, save: (bounds: PaneBounds) => void,
) {
  const [snapButton, setSnapButton] = useState<HTMLButtonElement | null>(null);
  const [desk, setDesk] = useState<HTMLElement | null>(null);
  const element = useCallback((node: T | null) => setDesk(node?.parentElement ?? null), []);
  const listId = useId();
  const [menu, setMenu] = useState(false);
  const [moving, setMoving] = useState<PaneBounds | null>(null);
  const [preview, setPreview] = useState<(typeof snapTargets)[number] | null>(null);
  const [drag, setDrag] = useState<{ pointer: number; x: number; y: number; bounds: PaneBounds; rect: DOMRect } | null>(null);

  function closeMenu() {
    setMenu(false);
    setPreview(null);
  }

  function resetDrag() {
    setDrag(null);
    setMoving(null);
    setPreview(null);
  }

  function dragPosition(event: PointerEvent<HTMLButtonElement>) {
    const start = drag;
    if (!start || start.pointer !== event.pointerId) return;
    const dx = event.clientX - start.x;
    const dy = event.clientY - start.y;
    if (Math.hypot(dx, dy) < 4) return;
    return {
      bounds: translate(start.bounds, dx / start.rect.width, dy / start.rect.height),
      target: targetAt(event.clientX, event.clientY, start.rect),
    };
  }

  const controls = enabled && <>
    <PaneControl aria-label={`Move ${title}`} tooltip="Move window. Drag or use the arrow keys." className="desktop-pane-move"
      onPointerDown={event => {
        if (event.button !== 0 || !event.isPrimary) return;
        const rect = desk?.getBoundingClientRect();
        if (!rect?.width || !rect.height) return;
        closeMenu();
        setDrag({ pointer: event.pointerId, x: event.clientX, y: event.clientY, bounds, rect });
        event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerMove={event => {
        if (drag?.pointer !== event.pointerId) return;
        const next = dragPosition(event);
        setMoving(next?.bounds ?? null);
        setPreview(next?.target ?? null);
      }}
      onPointerUp={event => {
        const next = dragPosition(event);
        if (next) save(next.target?.bounds ?? next.bounds);
        resetDrag();
      }}
      onPointerCancel={resetDrag}
      onLostPointerCapture={resetDrag}
      onKeyDown={event => {
        const step = steps[event.key];
        if (step) { event.preventDefault(); save(translate(bounds, ...step)); }
      }}><Move size={15} aria-hidden /></PaneControl>
    <div className="desktop-pane-snap" onBlur={event => {
      if (!event.currentTarget.contains(event.relatedTarget)) closeMenu();
    }} onKeyDown={event => {
      if (event.key === 'Escape' && menu) {
        event.preventDefault();
        event.stopPropagation();
        closeMenu();
        snapButton?.focus();
      }
    }}>
      <PaneControl ref={setSnapButton} aria-label={`Snap ${title}`} tooltip="Snap window to part of the workspace"
        aria-expanded={menu} aria-controls={menu ? listId : undefined}
        onClick={() => { if (menu) closeMenu(); else setMenu(true); }}>Snap</PaneControl>
      {menu && <div id={listId} role="group" aria-label="Snap positions" className="desktop-pane-snap-options"
        onPointerLeave={() => setPreview(null)}>
        {snapTargets.map(target => <button key={target.title} type="button" onPointerEnter={() => setPreview(target)}
          onFocus={() => setPreview(target)}
          onClick={() => { save(target.bounds); closeMenu(); snapButton?.focus({ preventScroll: true }); }}>
          {target.title}
        </button>)}
      </div>}
    </div>
    {preview && desk && createPortal(<div aria-hidden className="desktop-snap-preview" data-testid="desktop-snap-preview"
      style={frame(preview.bounds)} />, desk)}
  </>;

  return { element, frame: enabled ? frame(moving ?? bounds) : undefined, controls };
}
