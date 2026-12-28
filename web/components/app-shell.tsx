'use client';

import { Loader2 } from 'lucide-react';
import { usePathname, useRouter, useSearchParams } from 'next/navigation';
import { useEffect } from 'react';
import { useLocation } from 'react-router-dom';
import { loginPathReturningTo } from '../../src/shared/return-to';
import { useHomeView } from '@/hooks/useHomeView';
import { useAuth } from '@/lib/auth-context';
import { isPublicPath } from '@/lib/public-routes';
import { cn } from '@/lib/utils';
import { GlobalPermissionBanner } from './global-permission-banner';
import { Header } from './header';
import './desktop/workspace.css';
import { ImpersonationBanner } from './impersonation-banner';
import { ModuleGate } from './module-gate';
import { QuickAskOpener } from './quick-ask/opener';
import { DeepLinkOpener } from './deep-link-opener';
import { SpendBudgetBanner } from './spend-budget-banner';
import { WorkspaceGate } from './workspace-gate';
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
  const { onDesktop: desktopHome, onProjectHome } = useHomeView();
  const { isAuthenticated, isLoading, user } = useAuth();
  const isPublicRoute = isPublicPath(pathname);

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
  if (pathname === '/onboarding' || pathname === '/link-account') return <>{children}</>;
  const fullBleed = desktopHome || isFullBleedPage(pathname);

  const page = <WorkspaceGate>
    <main
      tabIndex={pathname === '/chat' ? undefined : 0}
      aria-label="Page content"
      className={cn(
        'flex-1 overflow-hidden',
        fullBleed ? 'p-0' : 'overflow-y-auto p-3 sm:p-5',
        desktopHome && 'overflow-y-auto'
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
  </WorkspaceGate>;

  const shell = (
    <div className="workspace-shell flex h-dvh flex-col overflow-hidden font-sans text-on-surface">
      <ImpersonationBanner />
      <SpendBudgetBanner />
      <WorkspaceBanner />
      <div className="flex flex-1 min-h-0">
        <div className="workspace-surface flex flex-col flex-1 min-w-0">
          <Header />
          <DesktopPaneGrid>{page}</DesktopPaneGrid>
        </div>
        {/* Full-bleed pages (chat, notes) render their own UI edge-to-edge;
            the floating permission banner would leave a gap, so skip it. */}
        {!fullBleed && <GlobalPermissionBanner />}
      </div>
      <WorkspaceDock />
      {/* The project home has the conversation itself. */}
      {!onProjectHome && <DesktopCompanion />}
      {/* Q opens quick capture from any page. */}
      <QuickAddTodo />
      <TimezoneSync />
      <QuickAskOpener />
      <DeepLinkOpener />
    </div>
  );
  return <ChatMemoryProvider key={user?.id} userId={user?.id}>
    <DesktopPanesProvider>{shell}</DesktopPanesProvider>
  </ChatMemoryProvider>;
}
