'use client';

import { EmailClient } from '@/components/mail/email-client';
import { usePageOn } from '@/lib/modules';
import { useWorkspace } from '@/lib/workspace-context';
import { useWorkspaceLayout } from '@/lib/workspace-layout';

/** IMAP / POP3 mailboxes in the same mail window as the Email page; there for installs with the Mail module alone. */
export default function MailPage() {
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const pageOn = usePageOn();
  const { activeWorkspace } = useWorkspace();
  return <EmailClient imapOnly={!desktop || activeWorkspace?.kind !== 'personal' || !pageOn('/email')} />;
}
