'use client';

import { useSearchParams } from 'next/navigation';
import { PreferencesIndex } from '@/components/settings/preferences-index';
import { usePageOn } from '@/lib/modules';
import { desktopAdminGroups } from '@/lib/admin-navigation';

export default function AdministrationPage() {
  const pageOn = usePageOn();
  const groupId = useSearchParams().get('group');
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
