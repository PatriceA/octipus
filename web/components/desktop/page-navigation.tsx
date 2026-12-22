import Link from 'next/link';
import { usePageOn } from '@/lib/modules';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { cn } from '@/lib/utils';

interface PageLink {
  label: string;
  href: string;
  active?: boolean;
}

export function DesktopPageNav({ label, links, className }: {
  label: string;
  links: readonly PageLink[];
  className?: string;
}) {
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const pageOn = usePageOn();
  const visible = links.filter(link => link.active || pageOn(link.href));
  if (!desktop || !visible.length) return null;

  return <nav aria-label={label} className={cn('flex flex-wrap items-center gap-1 text-sm', className)}>
    {visible.map(link => <Link key={link.href} href={link.href} aria-current={link.active ? 'page' : undefined}
      className={cn('rounded-lg px-3 py-2 focus-visible:outline-2 focus-visible:outline-primary', link.active
        ? 'bg-surface-container-high font-medium text-on-surface'
        : 'text-on-surface-variant hover:bg-surface-container hover:text-on-surface')}>
      {link.label}
    </Link>)}
  </nav>;
}
