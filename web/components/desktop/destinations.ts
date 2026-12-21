import { ADMIN_SECTIONS } from '@/lib/admin-navigation';
import { settingsGroups } from '@/components/settings/settings-map';

export interface Destination {
  id: string;
  title: string;
  href: string;
  aliases?: string;
  admin?: boolean;
  module?: string;
  adminWhenOff?: boolean;
  space?: 'local' | 'personal' | 'rooms' | 'remote';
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
    { id: 'todos', title: 'To-dos', href: '/tasks', aliases: 'tasks board lists todo todos' },
    { id: 'assigned', title: 'To-dos · Assigned to me', href: '/my-work', aliases: 'my work outputs tasks assignments all spaces' },
    { id: 'activity', title: 'Activity', href: '/notifications', aliases: 'notifications approvals inbox failures alerts waiting needs me' },
  ] },
  { title: 'Messages & calendar', description: 'Mail, calendar and rooms', entries: [
    { id: 'mail', title: 'Mail', href: '/email', aliases: 'email inbox mailboxes', space: 'personal' },
    { id: 'calendar', title: 'Calendar', href: '/calendar', aliases: 'appointments events', space: 'personal' },
    { id: 'rooms', title: 'Rooms', href: '/rooms', aliases: 'shared remote messages', space: 'rooms' },
    { id: 'remote-files', title: 'Remote files', href: '/spaces/remote', aliases: 'space files host', space: 'remote' },
  ] },
  { title: 'Library', description: 'Notes, documents, prototypes and knowledge', entries: [
    { id: 'notes', title: 'Notes', href: '/notes', aliases: 'notebook daily note' },
    { id: 'graph', title: 'Notes · Graph', href: '/notes?view=graph', aliases: 'wiki links' },
    { id: 'documents', title: 'Documents', href: '/documents', aliases: 'files uploads' },
    { id: 'artifacts', title: 'Prototypes & apps', href: '/artifacts', aliases: 'artifacts', space: 'local' },
    { id: 'knowledge', title: 'Knowledge', href: '/knowledge', aliases: 'indexing sources' },
  ] },
  { title: 'Agents & automation', description: 'Runs, goals, skills and triggers', entries: [
    { id: 'agents', title: 'Mission control', href: '/agents', aliases: 'agents runs approvals blocked' },
    { id: 'agent-history', title: 'Mission control · History', href: '/agents/history', aliases: 'past runs' },
    { id: 'goals', title: 'Goals & reports', href: '/companion', aliases: 'companion coordinator supervision', space: 'personal' },
    { id: 'roster', title: 'Agent roster', href: '/agents/roster', aliases: 'agent roles' },
    { id: 'skills', title: 'Skills', href: '/skills', aliases: 'instructions capabilities' },
    { id: 'skill-suggestions', title: 'Skills · Suggestions', href: '/skills/proposals', aliases: 'proposals' },
    { id: 'triggers', title: 'Triggers', href: '/agents/triggers', aliases: 'automation starts' },
    { id: 'hooks', title: 'Schedules & hooks', href: '/hooks', aliases: 'cron webhooks' },
    { id: 'periodic-checks', title: 'Periodic checks', href: '/settings?tab=heartbeat', aliases: 'heartbeat triggers automation' },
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
  ...settingsGroups.flatMap(group => group.entries
    // Also discoverable from their primary launcher group.
    .filter(entry => entry.tab !== 'heartbeat' && !['/companion', '/pipelines', '/hooks', '/skills', '/knowledge', '/admin'].includes(entry.href ?? ''))
    .map(entry => ({
      id: entry.tab ?? entry.href!,
      title: entry.title,
      href: entry.href ?? `/settings?tab=${entry.tab}`,
      aliases: `${group.name} ${entry.keywords}`,
      admin: entry.admin,
      module: entry.module,
      adminWhenOff: entry.adminWhenOff,
    }))),
  { id: 'cli-tools', title: 'CLI tools', href: '/settings?tab=cli-tools', aliases: 'environments access command line' },
  { id: 'recall', title: 'Recall rules', href: '/recall', aliases: 'knowledge memory context' },
];

export const adminDestinations: Destination[] = [
  { id: 'admin', title: 'Administration', href: '/admin', admin: true },
  ...ADMIN_SECTIONS.map(entry => ({
    id: entry.href, title: entry.title, href: entry.href, aliases: entry.description, admin: true,
  })),
  { id: 'sso', title: 'Single sign-on', href: '/admin/orgs/sso', aliases: 'organizations sso', admin: true },
  { id: 'marketplace', title: 'Plugin marketplace', href: '/admin/plugins/marketplace', admin: true },
  { id: 'updates', title: 'Plugin updates', href: '/admin/plugins/updates', admin: true },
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
    if (candidate.pathname !== url.pathname) continue;
    // The Settings index must not act as a fallback for a hidden or unknown tab.
    if (candidate.pathname === '/settings' && url.searchParams.has('tab') && !candidate.searchParams.has('tab')) continue;
    const params = [...candidate.searchParams];
    if (params.length > specificity && params.every(([key, value]) => url.searchParams.get(key) === value)) {
      match = entry;
      specificity = params.length;
    }
  }
  return match;
}
