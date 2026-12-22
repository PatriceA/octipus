'use client';
import { useSearchParams } from 'next/navigation';
import { ProjectDesk } from '@/components/dashboard/project-desk';
import { DesktopHome } from '@/components/desktop/desktop-home';

export default function DashboardPage() {
  const project = useSearchParams().get('view') === 'project';
  return !project && window.location.hash !== '#budgets' ? <DesktopHome /> : <ProjectDesk />;
}
