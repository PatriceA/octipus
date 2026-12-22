'use client';
import { useSearchParams } from 'next/navigation';
import { ProjectDesk } from '@/components/dashboard/project-desk';
import { DesktopHome } from '@/components/desktop/desktop-home';
import { useWorkspaceLayout } from '@/lib/workspace-layout';

export default function DashboardPage() {
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const project = useSearchParams().get('view') === 'project';
  return desktop && !project && window.location.hash !== '#budgets' ? <DesktopHome /> : <ProjectDesk />;
}
