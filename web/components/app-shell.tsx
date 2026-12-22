'use client';

import { Loader2 } from 'lucide-react';
import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { useEffect } from 'react';
import { useLocation } from 'react-router-dom';
import { loginPathReturningTo } from '../../src/shared/return-to';
import { useAuth } from '@/lib/auth-context';
import { isPublicPath } from '@/lib/public-routes';
import { cn } from '@/lib/utils';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { GlobalPermissionBanner } from './global-permission-banner';
import { Header } from './header';
import { WorkNavigation } from './work-navigation';
import { ImpersonationBanner } from './impersonation-banner';
import { ModuleGate } from './module-gate';
import { SpendBudgetBanner } from './spend-budget-banner';
import { Sidebar } from './sidebar';
import { WorkspaceBanner } from './workspace-banner';
import { QuickAddTodo } from './todos/quick-add-dialog';
import { TimezoneSync } from './todos/timezone-sync';
import { WorkspaceDock } from './desktop/launcher';
import { DesktopPaneGrid, DesktopPanesProvider } from './desktop/panes';
import { DesktopCompanion } from './desktop/companion';
import { isFullBleedPage } from './desktop/window-pages';
import { ChatMemoryProvider } from './chat/use-session-value';

export function AppShell({ children }: { children: React.ReactNode }) {
  const pathname = usePathname();
  const { hash } = useLocation();
  const router = useRouter();
  const params = useSearchParams();
  const search = params.toString();
  const desktopHome = pathname === '/' && params.get('view') !== 'project' && hash !== '#budgets';
  const { isAuthenticated, isLoading, user } = useAuth();
  const isPublicRoute = isPublicPath(pathname);
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');

  useEffect(() => {
    if (!isLoading && !isAuthenticated && !isPublicRoute) {
      // Come back to the page that was asked for once signed in.
      router.replace(loginPathReturningTo(`${pathname}${search ? `?${search}` : ''}${hash}`));
    }
  }, [isLoading, isAuthenticated, isPublicRoute, router, pathname, search, hash]);

  if (isPublicRoute) {
    return <>{children}</>;
  }

  if (isLoading || !isAuthenticated) {
    // TUI-style boot splash: prompt + spinner.
    return (
      <div className="flex h-screen items-center justify-center bg-background font-sans">
        <div className="flex items-center gap-3 text-on-surface-variant text-[13px]">
          <Loader2 className="w-4 h-4 animate-spin text-primary" />
          <span className="text-primary">❯</span>
          <span>booting octipus<span className="term-caret" /></span>
        </div>
      </div>
    );
  }

  // Full-bleed pages manage their own layout/scroll edge-to-edge (no page
  // padding, no entrance wrapper) — chat, rooms, email, the notes workspace, the to-dos and Today.
  if (desktop && (pathname === '/onboarding' || pathname === '/link-account')) return <>{children}</>;
  const fullBleed = (desktop && desktopHome) || isFullBleedPage(pathname);

  const page = (
    <main
      tabIndex={pathname === '/chat' ? undefined : 0}
      aria-label="Page content"
      className={cn(
        'flex-1 overflow-hidden bg-background',
        fullBleed ? 'p-0' : desktop ? 'overflow-y-auto p-3 sm:p-5' : 'overflow-y-auto p-6',
        desktop && desktopHome && 'overflow-y-auto'
      )}
    >
      {fullBleed ? (
        // Keyed by the path like the padded pages: going from one
        // full-bleed page to another (notes → to-dos) must unmount the
        // first at once, not keep it alive while the next page's chunk
        // loads, or a late save there still thinks it is on screen.
        <ModuleGate key={pathname} pathname={pathname}>{children}</ModuleGate>
      ) : (
        // Reset page-local state on navigation; the shared menu retains its state.
        <div key={pathname}>
          <ModuleGate pathname={pathname}>{children}</ModuleGate>
        </div>
      )}
    </main>
  );

  const shell = (
    <div className={cn("flex flex-col bg-background text-on-surface overflow-hidden font-sans", desktop ? "h-dvh" : "h-screen")}>
      <ImpersonationBanner />
      <SpendBudgetBanner />
      <WorkspaceBanner />
      <div className="flex flex-1 min-h-0">
        {!desktop && <Sidebar />}
        <div className="flex flex-col flex-1 min-w-0 bg-background">
          <Header desktop={desktop} />
          {!desktop && <WorkNavigation />}
          {desktop ? <DesktopPaneGrid>{page}</DesktopPaneGrid> : page}
        </div>
        {/* Full-bleed pages (chat, notes) render their own UI edge-to-edge;
            the floating permission banner would leave a gap, so skip it. */}
        {!fullBleed && <GlobalPermissionBanner />}
      </div>
      {desktop && <><WorkspaceDock /><DesktopCompanion /></>}
      {/* Q opens quick capture from any page. */}
      <QuickAddTodo />
      <TimezoneSync />
    </div>
  );
  return <ChatMemoryProvider key={user?.id}>
    {desktop ? <DesktopPanesProvider>{shell}</DesktopPanesProvider> : shell}
  </ChatMemoryProvider>;
}
