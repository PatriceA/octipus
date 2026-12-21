'use client';

import Link from 'next/link';
import { ArrowUpRight } from 'lucide-react';
import { useSearchParams } from 'next/navigation';
import { PreferencesIndex } from '@/components/settings/preferences-index';
import { usePageOn } from '@/lib/modules';
import { ADMIN_GROUPS, ADMIN_SECTIONS, desktopAdminGroups } from '@/lib/admin-navigation';
import { useWorkspaceLayout } from '@/lib/workspace-layout';

export default function AdministrationPage() {
  const pageOn = usePageOn();
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const groupId = useSearchParams().get('group');
  if (desktop) {
    const groups = desktopAdminGroups.map(group => ({
      ...group,
      entries: group.entries.filter(entry => pageOn(entry.href)).map(entry => ({
        ...entry,
        scope: 'Installation' as const,
      })),
    }));
    return <PreferencesIndex
      href="/admin"
      groupId={groupId}
      groups={groups}
      searchLabel="Find an administration setting"
      backLabel="All administration"
    />;
  }

  return <div className="admin-overview">{ADMIN_GROUPS.map(group => {
    const sections = ADMIN_SECTIONS.filter(section => section.group === group && pageOn(section.href));
    if (!sections.length) return null;
    return <section key={group} className="admin-overview-group" aria-label={group}>
      <h2>{group}</h2>
      <div className="admin-overview-links">{sections.map(({ href, title, description, icon: Icon }) =>
        <Link href={href} key={href} className="admin-overview-link">
          <span className="admin-overview-icon"><Icon size={20} aria-hidden /></span>
          <span><h3>{title}</h3><p>{description}</p></span>
          <ArrowUpRight size={16} aria-hidden />
        </Link>
      )}</div>
    </section>;
  })}</div>;
}
