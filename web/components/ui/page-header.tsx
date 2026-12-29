import type { ReactNode, Ref } from 'react';
import { cn } from '@/lib/utils';

interface PageHeaderProps {
  title: string;
  description?: string;
  badge?: ReactNode;
  actions?: ReactNode;
  className?: string;
  headingRef?: Ref<HTMLHeadingElement>;
}

/**
 * Shared workspace heading with readable titles, status, and contextual actions.
 */
export function PageHeader({
  title,
  description,
  badge,
  actions,
  className,
  headingRef,
}: PageHeaderProps) {
  return (
    <div
      className={cn(
        'workspace-page-header flex flex-wrap items-center justify-between gap-3 mb-5 font-sans',
        className,
      )}
    >
      <div className="min-w-0">
        <div className="flex flex-wrap items-center gap-2">
          <h1 ref={headingRef} tabIndex={headingRef ? -1 : undefined} className="workspace-page-title text-2xl font-semibold tracking-tight text-on-surface break-words">
            {title.charAt(0).toUpperCase() + title.slice(1)}
          </h1>
          {badge}
        </div>
        {description && (
          <p className="text-sm text-on-surface-variant max-w-prose mt-1.5">
            {description}
          </p>
        )}
      </div>
      {actions && <div className="flex flex-wrap items-center gap-2 min-w-0">{actions}</div>}
    </div>
  );
}
