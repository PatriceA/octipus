import { useCallback, useEffect, useId, useLayoutEffect, useRef, useState, type ComponentPropsWithRef } from 'react';
import { createPortal } from 'react-dom';
import './pane-control.css';

type PaneControlProps = ComponentPropsWithRef<'button'> & {
  'aria-label': string;
  tooltip?: string;
};

const HOVER_DELAY = 350;
const EXIT_DELAY = 140;
const VIEWPORT_MARGIN = 8;
const TOOLTIP_GAP = 6;

/** Keep pane chrome buttons native and their tooltips in the active stacking layer. */
export function PaneControl({
  'aria-label': label,
  'aria-describedby': describedBy,
  title,
  tooltip,
  ref,
  onPointerEnter,
  onPointerLeave,
  onPointerDown,
  onFocus,
  onBlur,
  onKeyDown,
  onClick,
  type = 'button',
  ...props
}: PaneControlProps) {
  const button = useRef<HTMLButtonElement>(null);
  const popup = useRef<HTMLSpanElement>(null);
  const setButton = useCallback((node: HTMLButtonElement | null) => {
    button.current = node;
    if (typeof ref === 'function') {
      const cleanup = ref(node);
      if (cleanup) return () => {
        button.current = null;
        cleanup();
      };
    } else if (ref) ref.current = node;
  }, [ref]);
  const interaction = useRef({ trigger: false, tooltip: false, keyboard: false });
  const timer = useRef<number | undefined>(undefined);
  const id = useId();
  const [tooltipRoot, setTooltipRoot] = useState<HTMLElement | null>(null);
  const text = tooltip ?? title ?? label;
  const expanded = props['aria-expanded'];
  const visible = tooltipRoot !== null && expanded !== true && expanded !== 'true';

  function reveal() {
    const trigger = button.current;
    if (trigger) setTooltipRoot(trigger.closest<HTMLDialogElement>('dialog[open]') ?? document.body);
  }

  function cancelTimer() {
    window.clearTimeout(timer.current);
  }

  function dismiss() {
    cancelTimer();
    interaction.current.tooltip = false;
    setTooltipRoot(null);
  }

  function closeAfterExit() {
    cancelTimer();
    if (interaction.current.trigger || interaction.current.tooltip || interaction.current.keyboard) return;
    timer.current = window.setTimeout(() => setTooltipRoot(null), EXIT_DELAY);
  }

  useEffect(() => () => window.clearTimeout(timer.current), []);

  useLayoutEffect(() => {
    const trigger = button.current;
    const element = popup.current;
    if (!visible || !trigger || !element) return;

    const place = () => {
      const anchor = trigger.getBoundingClientRect();
      const bounds = element.getBoundingClientRect();
      const left = Math.max(VIEWPORT_MARGIN,
        Math.min(anchor.left + (anchor.width - bounds.width) / 2, window.innerWidth - bounds.width - VIEWPORT_MARGIN));
      const below = anchor.bottom + TOOLTIP_GAP;
      const top = below + bounds.height <= window.innerHeight - VIEWPORT_MARGIN
        ? below
        : Math.max(VIEWPORT_MARGIN, anchor.top - bounds.height - TOOLTIP_GAP);
      element.style.left = `${left}px`;
      element.style.top = `${top}px`;
    };

    place();
    const observer = new ResizeObserver(() => {
      if (trigger.getClientRects().length) {
        place();
      } else {
        window.clearTimeout(timer.current);
        interaction.current.tooltip = false;
        setTooltipRoot(null);
      }
    });
    observer.observe(trigger);
    window.addEventListener('resize', place);
    // Scroll events inside other containers do not bubble.
    window.addEventListener('scroll', place, true);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
    };
  }, [text, tooltipRoot, visible]);

  useEffect(() => {
    if (!visible) return;
    const cancelWithEscape = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      if (document.activeElement === button.current) event.preventDefault();
      window.clearTimeout(timer.current);
      interaction.current.tooltip = false;
      setTooltipRoot(null);
    };
    document.addEventListener('keydown', cancelWithEscape, true);
    return () => document.removeEventListener('keydown', cancelWithEscape, true);
  }, [visible]);

  // The button already has an accessible name. Describe it only when the
  // tooltip adds information, so a screen reader doesn't repeat the label.
  const description = visible && text !== label
    ? [describedBy, id].filter(Boolean).join(' ')
    : describedBy;

  return <>
    <button
      {...props}
      ref={setButton}
      type={type}
      aria-label={label}
      aria-describedby={description}
      onPointerEnter={event => {
        onPointerEnter?.(event);
        if (event.pointerType === 'touch') return;
        interaction.current.trigger = true;
        cancelTimer();
        if (!visible) timer.current = window.setTimeout(reveal, HOVER_DELAY);
      }}
      onPointerLeave={event => {
        onPointerLeave?.(event);
        interaction.current.trigger = false;
        closeAfterExit();
      }}
      onPointerDown={event => {
        dismiss();
        onPointerDown?.(event);
      }}
      onFocus={event => {
        onFocus?.(event);
        if (event.currentTarget.matches(':focus-visible')) {
          interaction.current.keyboard = true;
          cancelTimer();
          reveal();
        }
      }}
      onBlur={event => {
        onBlur?.(event);
        interaction.current.keyboard = false;
        closeAfterExit();
      }}
      onKeyDown={event => {
        // Moving a window from the keyboard changes the anchor's position.
        if (onKeyDown && event.key.startsWith('Arrow')) dismiss();
        onKeyDown?.(event);
      }}
      onClick={event => {
        dismiss();
        onClick?.(event);
      }}
    />
    {visible && tooltipRoot && createPortal(
      <span ref={popup} id={id} role="tooltip" className="desktop-pane-tooltip"
        onPointerEnter={() => {
          interaction.current.tooltip = true;
          cancelTimer();
        }}
        onPointerLeave={() => {
          interaction.current.tooltip = false;
          closeAfterExit();
        }}>
        {text}
      </span>,
      tooltipRoot,
    )}
  </>;
}
