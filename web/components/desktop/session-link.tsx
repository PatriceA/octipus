import Link, { type LinkProps } from 'next/link';
import { useRouter } from 'next/navigation';
import { useNavigate } from 'react-router-dom';
import { inWorkspace, linkWorkspace, withoutWorkspace } from '@/lib/workspace-links';
import { useLocalWorkspaceId, useWorkspaceId } from '@/lib/workspace-context';
import { useDesktopPanes } from './panes';

type Props = LinkProps & {
  /** Where the page is; the selected workspace when left out, null when unknown. */
  workspaceId?: string | null;
};

/**
 * A link that carries its workspace, so it opens in the right one from a new
 * tab, a copied address or while another is selected. In the selected
 * workspace a click opens the plain address, `open` deciding where.
 */
export function WorkspaceLink({ href, workspaceId, onClick, open, ...props }: Props & { open?: (href: string) => void }) {
  const router = useRouter();
  // The address bar's, also from inside a desk pane: another workspace has another desk.
  const navigate = useNavigate();
  // With a space on another install selected, the pages of this server are in
  // the default workspace, which is not the selected one.
  const selected = useWorkspaceId() ?? undefined;
  const local = useLocalWorkspaceId() ?? undefined;
  const target = workspaceId === undefined ? linkWorkspace(href) ?? local : workspaceId;
  const full = target === undefined ? href : inWorkspace(href, target);
  return <Link {...props} href={full} onClick={event => {
    onClick?.(event);
    if (event.defaultPrevented || event.button !== 0 ||
        event.metaKey || event.ctrlKey || event.shiftKey || event.altKey ||
        (props.target && props.target !== '_self') || props.download) return;
    event.preventDefault();
    if (target !== selected) navigate(full);
    else if (open) open(withoutWorkspace(href));
    else router.push(withoutWorkspace(href));
  }} />;
}

/** Opens a session beside the page, or in the pane it already has. */
export function SessionLink({ onOpen, ...props }: Props & { onOpen?: () => void }) {
  const desktop = useDesktopPanes();
  return <WorkspaceLink {...props} open={desktop ? href => { onOpen?.(); desktop.openSession(href); } : undefined} />;
}
