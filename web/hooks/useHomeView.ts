import { usePathname, useSearchParams } from 'next/navigation';
import { useWorkspace } from '@/lib/workspace-context';

/**
 * What the start page `/` shows: the desktop, or the project home. A personal
 * workspace other than the default opens on its project home; every other one
 * has it at `/?view=project`.
 */
export function useHomeView() {
  const pathname = usePathname();
  const asked = useSearchParams().get('view') === 'project';
  const { activeWorkspace, isLoading } = useWorkspace();
  const startsHere = activeWorkspace?.kind === 'personal' && !activeWorkspace.isDefault;
  const view = asked || startsHere ? 'project' as const : 'desktop' as const;
  return {
    view,
    /** The workspace is not known yet, so neither is the view. */
    resolving: !asked && !activeWorkspace && isLoading,
    /** On `/`, showing the desktop behind the windows. */
    onDesktop: pathname === '/' && view === 'desktop',
    onProjectHome: pathname === '/' && view === 'project',
    /** The project home is the start page here, so there is nothing to close it to. */
    startsHere,
  };
}
