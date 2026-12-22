import { useLayoutEffect, useRef } from 'react';

export function useDirectoryView(inspecting: boolean, selected: string | null, creating: boolean) {
  const list = useRef<HTMLElement>(null);
  const inspector = useRef<HTMLElement>(null);
  const returnTo = useRef<{ scrollTop: number; focus: HTMLElement } | null>(null);
  const wasCompact = useRef(false);

  function scrollContainer() {
    return list.current?.closest<HTMLElement>('.desktop-pane-content, main[aria-label="Page content"]');
  }

  function rememberList(focus: HTMLElement) {
    const container = scrollContainer();
    if (!container || !list.current?.getClientRects().length) return;
    returnTo.current = { scrollTop: container.scrollTop, focus };
  }

  useLayoutEffect(() => {
    const listNode = list.current;
    const container = listNode?.closest<HTMLElement>('.desktop-pane-content, main[aria-label="Page content"]');
    if (!listNode || !container) return;

    const detail = inspector.current;
    if (inspecting && detail) {
      // The list disappears at the directory's container breakpoint, even if
      // the selection did not change (for example after snapping the pane).
      const onLayout = () => {
        if (!detail.getClientRects().length) return;
        const compact = !listNode.getClientRects().length;
        if (compact && !wasCompact.current && !detail.contains(document.activeElement)) {
          if (container.contains(document.activeElement) || document.activeElement === document.body) {
            detail.focus({ preventScroll: true });
          }
          container.scrollTop = 0;
        }
        wasCompact.current = compact;
      };
      wasCompact.current = false;
      onLayout();
      const observer = new ResizeObserver(onLayout);
      observer.observe(container);
      return () => observer.disconnect();
    }
    if (!inspecting) {
      if (wasCompact.current) {
        const previous = returnTo.current;
        const focus = previous?.focus.getClientRects().length ? previous.focus : listNode.querySelector<HTMLElement>('input[type="search"]');
        focus?.focus({ preventScroll: true });
        container.scrollTop = previous?.scrollTop ?? 0;
      }
      returnTo.current = null;
      wasCompact.current = false;
    }
  }, [inspecting, selected, creating]);

  return { list, inspector, rememberList };
}
