import { matchRoutes } from 'react-router-dom';
import * as Pages from '@/page-views';

const pages = {
  '/today': Pages.TodayPage,
  '/settings': Pages.SettingsPage,
  '/models': Pages.ModelsPage,
  '/chat': Pages.ChatPage,
  '/tasks': Pages.TasksPage,
  '/my-work': Pages.MyWorkPage,
  '/notifications': Pages.NotificationsPage,
  '/email': Pages.EmailPage,
  '/mail': Pages.MailPage,
  '/calendar': Pages.CalendarPage,
  '/rooms': Pages.RoomsPage,
  '/notes': Pages.NotesPage,
  '/documents': Pages.DocumentsPage,
  '/artifacts': Pages.ArtifactsPage,
  '/artifacts/view': Pages.ArtifactsViewPage,
  '/knowledge': Pages.KnowledgePage,
  '/agents': Pages.AgentsPage,
  '/agents/history': Pages.AgentsHistoryPage,
  '/agents/view': Pages.AgentsViewPage,
  '/runs/view': Pages.RunsViewPage,
  '/companion': Pages.CompanionPage,
  '/agents/roster': Pages.AgentsRosterPage,
  '/skills': Pages.SkillsPage,
  '/skills/proposals': Pages.SkillsProposalsPage,
  '/agents/triggers': Pages.AgentsTriggersPage,
  '/hooks': Pages.HooksPage,
  '/pipelines': Pages.PipelinesPage,
  '/cases': Pages.CasesPage,
  '/contacts': Pages.ContactsPage,
  '/records': Pages.RecordsPage,
  '/plugins/:name/*': Pages.PluginPage,
  '/dashboards/:name/:id': Pages.PluginDashboardPage,
  '/spaces/remote': Pages.RemoteSpacePage,
} as const;

const routes = Object.entries(pages).map(([path, View]) => ({ path, Component: View }));
const baseUrl = 'https://octipus.invalid';

export function windowLocation(href: string) {
  if (!href.startsWith('/') || href.startsWith('//')) return undefined;
  const url = new URL(href, baseUrl);
  if (url.origin !== baseUrl) return undefined;
  const matches = matchRoutes(routes, url.pathname);
  if (!matches?.length) return undefined;
  const [match] = matches;
  const path = url.pathname.replace(/\/$/, '');
  const key = path === '/chat' ? 'session' : ['/agents/view', '/runs/view', '/artifacts/view'].includes(path) ? 'id' : null;
  const value = key && url.searchParams.get(key);
  const identity = path === '/email' ? '/mail' : key && value ? `${path}?${new URLSearchParams({ [key]: value })}` : path;
  const catalogHref = path === '/chat' ? path : href;
  return { url, matches, View: match.route.Component, identity, catalogHref };
}

export function isFullBleedPage(path: string) {
  return ['/chat', '/rooms', '/email', '/mail', '/notes', '/tasks', '/today'].includes(path) || path.startsWith('/plugins/');
}
