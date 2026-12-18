import type { ModuleDefinition } from '../shared/module-types';

export const mailModule: ModuleDefinition = {
  id: 'mail',
  title: 'Mail (IMAP, POP3, SMTP)',
  description: 'Mailboxes connected over IMAP or POP3, drafts, and sending over SMTP with approval: info@, a practice mailbox, the KIM address.',
  profiles: ['company'],
  dependsOn: [],
  routes: ['/api/mail'],
  pages: ['/mail'],
  tools: ['mail'],
  jobs: ['mail-sync'],
  caseEntities: ['mail'],
  docs: 'docs/MAIL.md',
};
