import { Activity, BellRing, Building2, Cpu, FlaskConical, Gauge, GitCompare, KeyRound, MessagesSquare, Network, Puzzle, ScrollText, Settings2, Users, Wrench, type LucideIcon } from 'lucide-react';

export const ADMIN_GROUPS = ['People & access', 'Connections & extensions', 'Usage & oversight'] as const;
export const ADMIN_SECTIONS = [
  { href: '/admin/users', title: 'Users', description: 'Accounts, roles and access to this installation.', group: 'People & access', icon: Users },
  { href: '/admin/orgs', title: 'Organizations', description: 'Organizations, membership and sign-in settings.', group: 'People & access', icon: Building2 },
  { href: '/admin/plugins', title: 'Plugin packages', description: 'Install, review and manage workspace extensions.', group: 'Connections & extensions', icon: Puzzle },
  { href: '/admin/destinations', title: 'Notification destinations', description: 'Where installation notifications are delivered.', group: 'Connections & extensions', icon: BellRing },
  { href: '/admin/group-channels', title: 'Group channels', description: 'Channel enrollments and their owners.', group: 'Connections & extensions', icon: MessagesSquare },
  { href: '/admin/federation', title: 'Federation', description: 'Trust and connections with other Octipus installations.', group: 'Connections & extensions', icon: Network },
  { href: '/admin/quotas', title: 'Quotas & budgets', description: 'Resource limits and spending controls.', group: 'Usage & oversight', icon: Gauge },
  { href: '/admin/audit', title: 'Audit log', description: 'Review recorded administrative actions.', group: 'Usage & oversight', icon: ScrollText },
] as const;

interface AdminDestination {
  href: string;
  title: string;
  description: string;
  keywords?: string;
  icon: LucideIcon;
}

function adminSection(href: typeof ADMIN_SECTIONS[number]['href']): AdminDestination {
  return ADMIN_SECTIONS.find(section => section.href === href)!;
}

export const desktopAdminGroups: Array<{
  id: string;
  name: string;
  description: string;
  icon: LucideIcon;
  entries: AdminDestination[];
}> = [
  { id: 'people', name: 'People & access', description: 'Users, organizations and sign-in policy', icon: Users, entries: [
    adminSection('/admin/users'),
    adminSection('/admin/orgs'),
    { href: '/admin/orgs/sso', title: 'Single sign-on', description: 'Configure organization sign-in and provisioning.', keywords: 'sso scim identity', icon: KeyRound },
  ] },
  { id: 'connections', name: 'Connections', description: 'Notification delivery, channels and federation', icon: Network, entries: [
    adminSection('/admin/destinations'),
    adminSection('/admin/group-channels'),
    adminSection('/admin/federation'),
  ] },
  { id: 'extensions', name: 'Extensions', description: 'Installed packages, marketplace and updates', icon: Puzzle, entries: [
    adminSection('/admin/plugins'),
    { href: '/admin/plugins/marketplace', title: 'Plugin marketplace', description: 'Browse packages and registries.', icon: Puzzle },
    { href: '/admin/plugins/updates', title: 'Plugin updates', description: 'Review available package updates.', icon: Puzzle },
  ] },
  { id: 'models-tools', name: 'Models & tools', description: 'Model routing, tool inventory and evaluations', icon: Cpu, entries: [
    { href: '/topics', title: 'Topic assignments', description: 'Route types of work to models.', keywords: 'defaults providers model routing', icon: Cpu },
    { href: '/tools', title: 'Tool inventory', description: 'Review installation tools and availability.', keywords: 'capabilities', icon: Wrench },
    { href: '/eval', title: 'Evaluations', description: 'Browse test suites and results.', keywords: 'eval tests benchmarks', icon: FlaskConical },
    { href: '/eval/compare', title: 'Compare results', description: 'Choose evaluation runs and compare their outcomes.', icon: GitCompare },
    { href: '/eval/red-team', title: 'Red team', description: 'Run the specialist evaluation view.', icon: FlaskConical },
  ] },
  { id: 'system', name: 'System', description: 'Spending limits, audit, health and configuration', icon: Settings2, entries: [
    adminSection('/admin/quotas'),
    adminSection('/admin/audit'),
    { href: '/settings?tab=health', title: 'Health', description: 'Check the installation and its feature status.', keywords: 'diagnostics services version', icon: Activity },
    { href: '/settings?tab=configuration', title: 'Advanced configuration', description: 'Manage installation settings.', keywords: 'gateway logging API', icon: Settings2 },
  ] },
];
