import { Cpu, Network, Puzzle, Settings2, Users, type LucideIcon } from 'lucide-react';

interface AdminDestination {
  href: string;
  title: string;
  description: string;
  keywords?: string;
}

export const desktopAdminGroups: Array<{
  id: string;
  name: string;
  description: string;
  icon: LucideIcon;
  entries: AdminDestination[];
}> = [
  { id: 'people', name: 'People & access', description: 'Users, organizations and sign-in policy', icon: Users, entries: [
    { href: '/admin/users', title: 'Users', description: 'Accounts, roles and access to this installation.' },
    { href: '/admin/orgs', title: 'Organizations', description: 'Organizations, membership and sign-in settings.' },
    { href: '/admin/orgs/sso', title: 'Single sign-on', description: 'Configure organization sign-in and provisioning.', keywords: 'sso scim identity' },
  ] },
  { id: 'connections', name: 'Connections', description: 'Notification delivery, channels and federation', icon: Network, entries: [
    { href: '/admin/destinations', title: 'Notification destinations', description: 'Where installation notifications are delivered.' },
    { href: '/admin/group-channels', title: 'Group channels', description: 'Channel enrollments and their owners.' },
    { href: '/admin/federation', title: 'Federation', description: 'Trust and connections with other Octipus installations.' },
    { href: '/settings?tab=relay', title: 'Hosted relay', description: 'Enroll with the optional relay, see its status or leave.', keywords: 'relay invite telegram push webhook tunnel' },
  ] },
  { id: 'extensions', name: 'Extensions', description: 'Installed packages, marketplace and updates', icon: Puzzle, entries: [
    { href: '/admin/plugins', title: 'Plugin packages', description: 'Install, review and manage workspace extensions.' },
    { href: '/admin/plugins/marketplace', title: 'Plugin marketplace', description: 'Browse packages and registries.' },
    { href: '/admin/plugins/updates', title: 'Plugin updates', description: 'Review available package updates.' },
  ] },
  { id: 'models-tools', name: 'Models & tools', description: 'Model routing, tool inventory and evaluations', icon: Cpu, entries: [
    { href: '/topics', title: 'Topic assignments', description: 'Route types of work to models.', keywords: 'defaults providers model routing' },
    { href: '/tools', title: 'Tool inventory', description: 'Review installation tools and availability.', keywords: 'capabilities' },
    { href: '/eval', title: 'Evaluations', description: 'Browse test suites and results.', keywords: 'eval tests benchmarks' },
    { href: '/eval/compare', title: 'Compare results', description: 'Choose evaluation runs and compare their outcomes.' },
    { href: '/eval/red-team', title: 'Red team', description: 'Run the specialist evaluation view.' },
  ] },
  { id: 'system', name: 'System', description: 'Spending limits, audit, health and configuration', icon: Settings2, entries: [
    { href: '/admin/quotas', title: 'Quotas & budgets', description: 'Resource limits and spending controls.' },
    { href: '/admin/audit', title: 'Audit log', description: 'Review recorded administrative actions.' },
    { href: '/settings?tab=health', title: 'Health', description: 'Check the installation and its feature status.', keywords: 'diagnostics services version' },
    { href: '/settings?tab=configuration', title: 'Advanced configuration', description: 'Manage installation settings.', keywords: 'gateway logging API' },
  ] },
];
