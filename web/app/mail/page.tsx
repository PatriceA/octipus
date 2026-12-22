'use client';

import { EmailClient } from '@/components/mail/email-client';
import { usePageOn } from '@/lib/modules';
import { useWorkspace } from '@/lib/workspace-context';

/** Shared spaces and Mail-only installs show IMAP / POP3. A personal workspace can also show its connected accounts. */
export default function MailPage() {
  const pageOn = usePageOn();
  const { activeWorkspace } = useWorkspace();
  return <EmailClient imapOnly={activeWorkspace?.kind !== 'personal' || !pageOn('/email')} />;
}
