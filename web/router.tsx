/**
 * The route table, one entry per page module.
 *
 * Generated from the directory layout the file-router used, so the URLs are
 * unchanged. Pages are lazy so the initial bundle is the shell rather than all
 * forty-four screens.
 */
import { Suspense } from 'react';
import * as Pages from './page-views';
import { createBrowserRouter, Navigate, Outlet, RouterProvider, useParams, useRouteError } from 'react-router-dom';
import { AppShell } from '@/components/app-shell';
import { Providers } from './app/providers';
import AdminLayout from './app/admin/layout';
import AdminPluginsLayout from './app/admin/plugins/layout';

function LegacyArtifactRedirect() {
  const { id } = useParams();
  return <Navigate replace to={`/artifacts/view?id=${encodeURIComponent(id ?? '')}`} />;
}

/** Lazy imports can fail when a tab still references a previous build. */
function RouteError() {
  const error = useRouteError();
  const message = error instanceof Error ? error.message : String(error);
  const assetFailure = /dynamically imported module|module script|ChunkLoadError|Loading chunk|preload CSS/i.test(message);
  return <main className="min-h-screen bg-surface text-on-surface flex items-center justify-center p-6">
    <section role="alert" className="max-w-lg space-y-4">
      <h1 className="text-xl font-semibold">{assetFailure ? 'This page could not be loaded' : 'Something went wrong'}</h1>
      <p>{assetFailure
        ? 'Octipus may have updated while this tab was open, or the connection was interrupted. Reload to try the current version.'
        : 'The page encountered an error. Reload to try again.'}</p>
      <button onClick={() => window.location.reload()} className="rounded-xs bg-primary text-on-primary px-4 py-2">Reload page</button>
    </section>
  </main>;
}

function Loading() {
  return <div className="p-8 font-mono text-on-surface-variant">loading…</div>;
}

/**
 * The shell wraps every route. `Providers` sits outside the router's outlet so
 * the query client, auth and workspace contexts survive navigation instead of
 * remounting on each one.
 */
function Shell() {
  return (
    <Providers>
      <AppShell>
        <Suspense fallback={<Loading />}>
          <Outlet />
        </Suspense>
      </AppShell>
    </Providers>
  );
}

/** `/admin/*` renders inside the admin gate, as it did under the file router. */
function AdminShell() {
  return (
    <AdminLayout>
      <Outlet />
    </AdminLayout>
  );
}

const router = createBrowserRouter([
  // The desktop's desk pet is a window of its own: no shell, sign-in or
  // connection (`components/desk-pet/pet.tsx`).
  {
    path: '/desk-pet',
    element: <Suspense><Pages.DeskPetPage /></Suspense>,
    errorElement: <RouteError />,
  },
  {
    path: '/',
    element: <Shell />,
    errorElement: <RouteError />,
    children: [
      { index: true, element: <Pages.Home /> },
      { path: 'agents', element: <Pages.AgentsPage /> },
      { path: 'agents/view', element: <Pages.AgentsViewPage /> },
      { path: 'agents/history', element: <Pages.AgentsHistoryPage /> },
      { path: 'agents/triggers', element: <Pages.AgentsTriggersPage /> },
      { path: 'agents/roster', element: <Pages.AgentsRosterPage /> },
      { path: 'artifacts', element: <Pages.ArtifactsPage /> },
      { path: 'artifacts/new', element: <Pages.ArtifactsNewPage /> },
      { path: 'artifacts/view', element: <Pages.ArtifactsViewPage /> },
      { path: 'artifacts/:id', element: <LegacyArtifactRedirect /> },
      { path: 'chat', element: <Pages.ChatPage /> },
      { path: 'companion', element: <Pages.CompanionPage /> },
      { path: 'quick-ask', element: <Pages.QuickAskPage /> },
      { path: 'onboarding', element: <Pages.OnboardingPage /> },
      { path: 'documents', element: <Pages.DocumentsPage /> },
      { path: 'email', element: <Pages.EmailPage /> },
      { path: 'mail', element: <Pages.MailPage /> },
      { path: 'calendar', element: <Pages.CalendarPage /> },
      { path: 'eval', element: <Pages.EvalPage /> },
      { path: 'eval/compare', element: <Pages.EvalComparePage /> },
      { path: 'eval/red-team', element: <Pages.EvalRedTeamPage /> },
      { path: 'eval/view', element: <Pages.EvalViewPage /> },
      { path: 'graph', element: <Pages.GraphPage /> },
      { path: 'hooks', element: <Pages.HooksPage /> },
      { path: 'join/:token', element: <Pages.JoinPage /> },
      { path: 'knowledge', element: <Pages.KnowledgePage /> },
      { path: 'link-account', element: <Pages.LinkAccountPage /> },
      { path: 'mcp', element: <Pages.McpPage /> },
      { path: 'memory', element: <Pages.MemoryPage /> },
      { path: 'recall', element: <Pages.RecallPage /> },
      { path: 'models', element: <Pages.ModelsPage /> },
      { path: 'notes', element: <Pages.NotesPage /> },
      { path: 'notifications', element: <Pages.NotificationsPage /> },
      { path: 'permissions', element: <Pages.PermissionsPage /> },
      { path: 'persona', element: <Pages.PersonaPage /> },
      { path: 'pipelines', element: <Pages.PipelinesPage /> },
      { path: 'plugins/:name/*', element: <Pages.PluginPage /> },
      { path: 'dashboards/:name/:id', element: <Pages.PluginDashboardPage /> },
      { path: 'profiles', element: <Pages.ProfilesPage /> },
      { path: 'rooms', element: <Pages.RoomsPage /> },
      { path: 'runs/view', element: <Pages.RunsViewPage /> },
      { path: 'secrets', element: <Pages.SecretsPage /> },
      { path: 'settings', element: <Pages.SettingsPage /> },
      { path: 'setup', element: <Pages.SetupPage /> },
      { path: 'skills', element: <Pages.SkillsPage /> },
      { path: 'skills/proposals', element: <Pages.SkillsProposalsPage /> },
      { path: 'spaces/:id/settings', element: <Pages.SpaceSettingsPage /> },
      { path: 'spaces/:id/changes', element: <Pages.SpaceChangesPage /> },
      { path: 'spaces/join-remote', element: <Pages.JoinRemoteSpacePage /> },
      { path: 'spaces/remote', element: <Pages.RemoteSpacePage /> },
      { path: 'workspace-setup', element: <Pages.WorkspaceSetupPage /> },
      { path: 'tasks', element: <Pages.TasksPage /> },
      { path: 'today', element: <Pages.TodayPage /> },
      { path: 'cases', element: <Pages.CasesPage /> },
      { path: 'contacts', element: <Pages.ContactsPage /> },
      { path: 'records', element: <Pages.RecordsPage /> },
      { path: 'forms/:token', element: <Pages.PublicFormPage /> },
      { path: 'guest', element: <Pages.GuestPage /> },
      { path: 'my-work', element: <Pages.MyWorkPage /> },
      { path: 'tools', element: <Pages.ToolsPage /> },
      { path: 'topics', element: <Pages.TopicsPage /> },
      { path: 'login', element: <Pages.LoginPage /> },
      {
        path: 'admin',
        element: <AdminShell />,
        children: [
        { index: true, element: <Pages.AdminPage /> },
        { path: 'audit', element: <Pages.AdminAuditPage /> },
        { path: 'destinations', element: <Pages.AdminDestinationsPage /> },
        { path: 'federation', element: <Pages.AdminFederationPage /> },
        { path: 'group-channels', element: <Pages.AdminGroupChannelsPage /> },
        { path: 'orgs', element: <Pages.AdminOrgsPage /> },
        { path: 'orgs/sso', element: <Pages.AdminOrgsSsoPage /> },
        {
          path: 'plugins',
          element: <AdminPluginsLayout><Outlet /></AdminPluginsLayout>,
          children: [
            { index: true, element: <Pages.AdminPluginsPage /> },
            { path: 'marketplace', element: <Pages.AdminPluginsMarketplacePage /> },
            { path: 'updates', element: <Pages.AdminPluginsUpdatesPage /> },
            // The old Browse page: the registries are on the Marketplace tab now.
            { path: 'browse', element: <Navigate replace to="/admin/plugins/marketplace" /> },
          ],
        },
        { path: 'quotas', element: <Pages.AdminQuotasPage /> },
        { path: 'users', element: <Pages.AdminUsersPage /> },
        ],
      },
    ],
  },
]);

export function Router() {
  return <RouterProvider router={router} />;
}
