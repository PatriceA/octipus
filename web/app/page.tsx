'use client';
import { useRouter } from 'next/navigation';
import { useEffect } from 'react';
import { useLocation } from 'react-router-dom';
import { ProjectHome } from '@/components/dashboard/project-home';
import { DesktopHome } from '@/components/desktop/desktop-home';
import { useHomeView } from '@/hooks/useHomeView';

export default function DashboardPage() {
  const { view, resolving } = useHomeView();
  const router = useRouter();
  // Old links to the budgets, which moved to the settings.
  const budgets = useLocation().hash === '#budgets';
  useEffect(() => { if (budgets) router.replace('/settings?tab=usage'); }, [budgets, router]);
  if (budgets || resolving) return <p role="status" className="sr-only">Loading your workspace…</p>;
  return view === 'project' ? <ProjectHome /> : <DesktopHome />;
}
