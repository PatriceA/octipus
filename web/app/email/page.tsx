'use client';

import Link from 'next/link';
import { EmailClient } from '@/components/mail/email-client';
import { usePageOn } from '@/lib/modules';
import { useWorkspace } from '@/lib/workspace-context';

export default function EmailPage() {
  const { activeWorkspace, isLoading } = useWorkspace();
  const pageOn = usePageOn();
  if (isLoading) return <p className="p-6 text-on-surface-variant">Loading mail…</p>;
  if (activeWorkspace?.kind === 'shared' || activeWorkspace?.kind === 'remote') {
    return <div className="space-y-2 p-6 text-sm text-on-surface-variant">
      <p>Connected Gmail and Outlook accounts are personal. Switch to a personal workspace to read them.</p>
      {activeWorkspace.kind === 'shared' && pageOn('/mail') && <Link href="/mail" className="text-primary underline">Open shared Mail</Link>}
    </div>;
  }
  return <EmailClient />;
}
