import Link, { type LinkProps } from 'next/link';
import { useDesktopPanes } from './panes';

export function SessionLink({ href, onClick, onOpen, ...props }: LinkProps & { onOpen?: () => void }) {
  const desktop = useDesktopPanes();
  return <Link {...props} href={href} onClick={event => {
    onClick?.(event);
    if (!desktop || event.defaultPrevented || event.button !== 0 ||
        event.metaKey || event.ctrlKey || event.shiftKey || event.altKey ||
        (props.target && props.target !== '_self') || props.download) return;
    event.preventDefault();
    onOpen?.();
    desktop.openSession(href);
  }} />;
}
