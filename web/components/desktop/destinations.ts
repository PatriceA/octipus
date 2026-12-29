import { desktopAdminGroups } from '@/lib/admin-navigation';
import { desktopSettingsGroups } from '@/components/settings/settings-map';

export interface Destination {
  id: string;
  title: string;
  href: string;
  aliases?: string;
  alternatePath?: string;
  admin?: boolean;
  module?: string;
  adminWhenOff?: boolean;
  write?: boolean;
  space?: 'local' | 'personal' | 'rooms' | 'remote';
  parent?: string;
  section?: string;
  /** Detail views can have a context in the window without becoming launcher entries. */
  contextOnly?: boolean;
}

export interface DestinationGroup {
  title: string;
  description: string;
  entries: Destination[];
}

export const destinationGroups: DestinationGroup[] = [
  { title: 'Daily work', description: 'Today, sessions, to-dos and activity', entries: [
    { id: 'today', title: 'Today', href: '/today', aliases: 'agenda my day daily', space: 'local' },
    { id: 'sessions', title: 'Sessions', href: '/chat', aliases: 'chat conversations drafts', space: 'local' },
    { id: 'finance-example', title: 'Practice with sample figures', href: '/onboarding?view=examples&task=finance', space: 'personal', contextOnly: true },
    { id: 'todos', title: 'To-dos', href: '/tasks', aliases: 'tasks board lists todo todos' },
    { id: 'assigned', title: 'To-dos · Assigned to me', href: '/my-work', aliases: 'my work outputs tasks assignments all spaces', parent: 'todos' },
    { id: 'activity', title: 'Activity', href: '/notifications', aliases: 'notifications approvals inbox failures alerts waiting needs me' },
  ] },
  { title: 'Messages & calendar', description: 'Mail, calendar and rooms', entries: [
    { id: 'mail', title: 'Mail', href: '/mail', aliases: 'email inbox mailboxes', space: 'local' },
    { id: 'personal-inbox', title: 'Mail', href: '/email', space: 'personal', contextOnly: true },
    { id: 'calendar', title: 'Calendar', href: '/calendar', aliases: 'appointments events', space: 'personal' },
    { id: 'rooms', title: 'Rooms', href: '/rooms', aliases: 'shared remote messages', space: 'rooms' },
  ] },
  { title: 'Library', description: 'Notes, documents, prototypes and knowledge', entries: [
    { id: 'notes', title: 'Notes', href: '/notes', aliases: 'notebook daily note' },
    { id: 'graph', title: 'Notes · Graph', href: '/notes?view=graph', aliases: 'wiki links', parent: 'notes' },
    { id: 'documents', title: 'Documents', href: '/documents', aliases: 'files uploads' },
    { id: 'artifacts', title: 'Prototypes & apps', href: '/artifacts', aliases: 'artifacts', space: 'local' },
    { id: 'artifact-new', title: 'Create a prototype', href: '/artifacts/new', aliases: 'new create artifact app', parent: 'artifacts', write: true },
    { id: 'artifact-view', title: 'Prototype', href: '/artifacts/view', parent: 'artifacts', contextOnly: true },
    { id: 'knowledge', title: 'Knowledge', href: '/knowledge', aliases: 'indexing sources' },
  ] },
  { title: 'Agents & automation', description: 'Runs, goals, skills and triggers', entries: [
    { id: 'agents', title: 'Mission control', href: '/agents', aliases: 'agents runs approvals blocked' },
    { id: 'agent-history', title: 'Mission control · History', href: '/agents/history', aliases: 'past runs', parent: 'agents' },
    { id: 'agent-view', title: 'Agent details', href: '/agents/view', parent: 'agents', contextOnly: true },
    { id: 'run-trace', title: 'Run trace', href: '/runs/view', parent: 'agents', contextOnly: true },
    { id: 'goals', title: 'Goals & reports', href: '/companion', aliases: 'companion coordinator supervision', space: 'personal' },
    { id: 'workspace-setup', title: 'Workspace setup', href: '/workspace-setup', aliases: 'instructions repositories project folder', space: 'personal' },
    { id: 'roster', title: 'Agent roster', href: '/agents/roster', aliases: 'agent roles' },
    { id: 'skills', title: 'Skills', href: '/skills', aliases: 'instructions capabilities' },
    { id: 'skill-suggestions', title: 'Skills · Suggestions', href: '/skills/proposals', aliases: 'proposals', parent: 'skills' },
    { id: 'triggers', title: 'Triggers', href: '/agents/triggers', aliases: 'automation starts' },
    { id: 'hooks', title: 'Schedules & hooks', href: '/hooks', aliases: 'cron webhooks', parent: 'triggers' },
    { id: 'periodic-checks', title: 'Periodic checks', href: '/settings?tab=heartbeat', aliases: 'heartbeat triggers automation', parent: 'triggers' },
    { id: 'pipelines', title: 'Pipelines', href: '/pipelines', aliases: 'workflows gates' },
  ] },
  { title: 'Business', description: 'Cases, contacts and records', entries: [
    { id: 'cases', title: 'Cases', href: '/cases', aliases: 'matters' },
    { id: 'contacts', title: 'Contacts', href: '/contacts', aliases: 'people organizations' },
    { id: 'records', title: 'Records & forms', href: '/records', aliases: 'database entries' },
  ] },
];

export const settingsDestinations: Destination[] = [
  { id: 'settings', title: 'All settings', href: '/settings', aliases: 'preferences' },
  ...desktopSettingsGroups.flatMap(group => group.entries.map((entry): Destination => ({
      id: entry.href === '/recall' ? 'recall' : entry.tab ?? entry.href!,
      title: entry.title,
      href: entry.href ?? `/settings?tab=${entry.tab}`,
      aliases: `${group.name} ${entry.keywords}`,
      section: group.name,
      admin: entry.admin,
      module: entry.module,
      adminWhenOff: entry.adminWhenOff,
      space: entry.tab === 'mailboxes' ? 'local' : undefined,
    }))),
  { id: 'remote-spaces', title: 'Spaces on other installations', href: '/settings?tab=remote-spaces', aliases: 'remote federation team', section: 'Connections' },
];

const adminDestinationIds: Record<string, string> = {
  '/admin/orgs/sso': 'sso',
  '/admin/plugins/marketplace': 'marketplace',
  '/admin/plugins/updates': 'updates',
  '/settings?tab=health': 'health',
  '/settings?tab=configuration': 'configuration',
  '/eval/compare': 'evaluation-compare',
};

export const adminDestinations: Destination[] = [
  { id: 'admin', title: 'Administration', href: '/admin', admin: true },
  ...desktopAdminGroups.flatMap(group => group.entries.map(entry => ({
    id: adminDestinationIds[entry.href] ?? entry.href, title: entry.title, href: entry.href,
    aliases: `${group.name} ${entry.description} ${entry.keywords ?? ''}`, admin: true, section: group.name,
  }))),
  { id: 'evaluation-result', title: 'Result', href: '/eval/view', parent: '/eval', admin: true, contextOnly: true },
];

export const spaceDestinations: Destination[] = [
  { id: 'remote-files', title: 'Remote files', href: '/spaces/remote', aliases: 'space files host', space: 'remote' },
  { id: 'join-space', title: 'Join remote space', href: '/spaces/join-remote', contextOnly: true },
];

/** Match the most specific permitted catalog entry without discarding the actual route. */
export function destinationForLocation(entries: readonly Destination[], href: string): Destination | undefined {
  if (!href.startsWith('/') || href.startsWith('//')) return undefined;
  const base = 'https://octipus.invalid';
  const url = new URL(href, base);
  if (url.origin !== base || url.searchParams.has('new')) return undefined;
  let match: Destination | undefined;
  let specificity = -1;
  for (const entry of entries) {
    const candidate = new URL(entry.href, base);
    const installedPage = candidate.pathname.startsWith('/plugins/') && url.pathname.startsWith(`${candidate.pathname}/`);
    if (candidate.pathname !== url.pathname && entry.alternatePath !== url.pathname && !installedPage) continue;
    // The Settings index must not act as a fallback for a hidden or unknown tab.
    if (candidate.pathname === '/settings' && url.searchParams.has('tab') && !candidate.searchParams.has('tab')) continue;
    const params = [...candidate.searchParams];
    const score = candidate.pathname.length + params.length;
    if (score > specificity && params.every(([key, value]) => url.searchParams.get(key) === value)) {
      match = entry;
      specificity = score;
    }
  }
  return match;
}
