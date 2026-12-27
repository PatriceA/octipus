'use client';

import Link from 'next/link';
import { WorkspaceSetup } from '@/components/dashboard/workspace-setup';
import { PageHeader } from '@/components/ui/page-header';
import { useWorkspace } from '@/lib/workspace-context';

export default function WorkspaceSetupPage() {
  const { activeWorkspace } = useWorkspace();
  if (activeWorkspace?.kind === 'personal') return <WorkspaceSetup key={activeWorkspace.id} workspaceId={activeWorkspace.id} name={activeWorkspace.name} />;
  if (!activeWorkspace) return <p role="status" className="sr-only">Loading your workspace…</p>;
  return <div className="project-home workspace-setup"><PageHeader title="Workspace setup" description={`Only your own workspaces have a setup. ${activeWorkspace.name} is shared.`} />
    <Link className="desk-secondary" href="/">Go to the start page</Link></div>;
}
