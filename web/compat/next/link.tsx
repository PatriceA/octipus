/**
 * `<Link href=…>` over React Router's, so the pages keep their imports.
 *
 * An external or protocol-relative href falls through to a plain anchor: the
 * router would otherwise try to resolve `https://…` as an in-app path.
 */
import { useContext, type AnchorHTMLAttributes, type ReactNode } from 'react';
import { PaneNavigation } from './pane-navigation';
import { Link as RouterLink } from 'react-router-dom';

export interface LinkProps extends Omit<AnchorHTMLAttributes<HTMLAnchorElement>, 'href'> {
  href: string;
  children?: ReactNode;
  /** Accepted and ignored — Vite has no route prefetcher. */
  prefetch?: boolean;
  replace?: boolean;
  scroll?: boolean;
}

function isExternal(href: string): boolean {
  return /^[a-z][a-z0-9+.-]*:/i.test(href) || href.startsWith('//');
}

export default function Link({ href, children, prefetch: _p, scroll: _s, replace, ...rest }: LinkProps) {
  const pane = useContext(PaneNavigation);
  if (isExternal(href) || href.startsWith('#')) {
    return <a href={href} {...rest}>{children}</a>;
  }
  if (pane) return <a {...rest} href={href} onClick={event => {
    rest.onClick?.(event);
    if (event.defaultPrevented || event.button !== 0 || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || (rest.target && rest.target !== '_self') || rest.download) return;
    event.preventDefault();
    if (replace) pane.replace(href);
    else pane.push(href);
  }}>{children}</a>;
  return <RouterLink to={href} replace={replace} {...rest}>{children}</RouterLink>;
}
