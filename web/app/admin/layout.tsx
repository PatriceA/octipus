'use client';

import { ArrowLeft } from 'lucide-react';
import { usePathname, useRouter } from 'next/navigation';
import Link from 'next/link';
import { useEffect, type ReactNode } from 'react';
import { PageHeader } from '@/components/ui/page-header';
import { useAuth } from '@/lib/auth-context';
import { desktopAdminGroups } from '@/lib/admin-navigation';
import './admin-workspace.css';

/**
 * Admin layout — Phase 2c.
 *
 * Gates the entire `/admin/*` tree behind `principal.isAdmin === true`.
 * Non-admin users are redirected to `/`. The check runs on every
 * navigation (the auth context might tell us "loading" first, then
 * "not admin" — we wait for `isLoading` to settle before redirecting).
 *
 * The server-side admin routes already enforce the check (see
 * `src/api/routes/admin.ts`); this redirect is purely UX so a
 * non-admin doesn't land on a page where every API call returns 403.
 */
export default function AdminLayout({ children }: { children: ReactNode }) {
  const { user, isAuthenticated, isLoading } = useAuth();
  const router = useRouter();
  const pathname = usePathname();

  useEffect(() => {
    if (isLoading) return;
    if (!isAuthenticated) { router.replace('/login'); return; }
    if (!user?.isAdmin) router.replace('/');
  }, [isLoading, isAuthenticated, user, router]);

  if (isLoading || !user?.isAdmin) {
    return <div className="p-8 text-on-surface-variant font-sans">checking permissions…</div>;
  }

  const group = desktopAdminGroups.find(group => group.entries.some(entry => entry.href === pathname));
  return <div className="admin-workspace">
    {pathname === '/admin' ? <PageHeader title="Administration" /> : <div className="mb-5 flex flex-wrap items-center justify-between gap-3 text-sm">
      <Link href={group ? `/admin?group=${group.id}` : '/admin'} className="inline-flex items-center gap-2 text-primary hover:underline">
        <ArrowLeft size={16} aria-hidden />{group?.name ?? 'All administration'}
      </Link>
      <span className="text-xs text-on-surface-variant">Installation</span>
    </div>}
    <div className="admin-content">{children}</div>
  </div>;
}
