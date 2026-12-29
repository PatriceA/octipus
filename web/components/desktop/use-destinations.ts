import { useAuth } from '@/lib/auth-context';
import { useModules, usePageOn } from '@/lib/modules';
import { pluginDashboardHref, pluginPageHref, usePluginDashboards, usePluginPages } from '@/lib/plugin-pages';
import { useWorkspace } from '@/lib/workspace-context';
import { adminDestinations, destinationGroups, settingsDestinations, spaceDestinations, type Destination, type DestinationGroup } from './destinations';

export function useDestinationGroups() {
  const { user } = useAuth();
  const { activeWorkspace, access } = useWorkspace();
  const pageOn = usePageOn();
  const moduleQuery = useModules();
  const modules = moduleQuery.data;
  const pages = usePluginPages(!!user && activeWorkspace?.kind !== 'remote');
  const dashboards = usePluginDashboards(!!user && activeWorkspace?.kind !== 'remote');
  const kind = activeWorkspace?.kind;
  const space = activeWorkspace?.kind === 'shared' ? `/spaces/${encodeURIComponent(activeWorkspace.id)}` : null;
  const spaceEntries: Destination[] = [
    ...spaceDestinations,
    ...(space && access.role === 'owner' ? [{ id: 'manage-space', title: 'Manage this space', href: `${space}/settings`, aliases: 'invite member shared space budgets archive' }] : []),
    ...(space && (access.role === 'owner' || access.role === 'editor') ? [{ id: 'space-changes', title: 'Changes to approve', href: `${space}/changes`, aliases: 'proposed changes approve connections' }] : []),
  ];

  function available(entry: Destination) {
    if (entry.admin && !user?.isAdmin) return false;
    if (entry.write && !access.canWrite) return false;
    if (entry.module && !modules?.enabled.includes(entry.module) && !(entry.adminWhenOff && user?.isAdmin && modules)) return false;
    if (entry.space === 'rooms' && kind !== 'shared' && kind !== 'remote') return false;
    if (entry.space === 'personal' && kind !== 'personal') return false;
    if (entry.space === 'local' && (!kind || kind === 'remote')) return false;
    if (entry.space === 'remote' && kind !== 'remote') return false;
    return pageOn(entry.href);
  }

  const groups: DestinationGroup[] = [
    ...destinationGroups.map(item => ({
      ...item,
      entries: item.entries.map(entry => entry.space || ['todos', 'activity', 'notes'].includes(entry.id)
        ? entry : { ...entry, space: 'local' as const }),
    })),
    { title: 'Apps', description: 'Installed pages and dashboards', entries: kind === 'remote' ? [] : [
      ...(pages.data ?? []).map(page => ({ id: pluginPageHref(page), title: page.title, href: pluginPageHref(page), aliases: page.plugin })),
      ...(dashboards.data ?? []).map(dashboard => ({ id: pluginDashboardHref(dashboard), title: dashboard.title, href: pluginDashboardHref(dashboard), aliases: dashboard.plugin })),
    ] },
    { title: 'Space', description: 'Current space and remote files', entries: spaceEntries },
    { title: 'Settings', description: 'Preferences, models, connections and access', entries: settingsDestinations },
    { title: 'Administration', description: 'Installation settings and access', entries: adminDestinations },
  ].map(group => ({
    ...group,
    entries: group.entries
      .map(entry => entry.id === 'mail' && kind === 'personal' && pageOn('/email')
        ? { ...entry, href: '/email', alternatePath: pageOn('/mail') ? '/mail' : undefined }
        : entry)
      .filter(available),
  })).filter(group => group.entries.length);

  const catalogReady = !!kind && !moduleQuery.isPending && (kind === 'remote' || !pages.isPending && !dashboards.isPending);
  return { groups, available, catalogReady };
}
