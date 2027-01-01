'use client';
import { ArrowLeft, ArrowRight, Cpu, Link2, Settings, Shield, ShieldCheck, Sparkles, User, type LucideIcon } from 'lucide-react';
import Link from 'next/link';
import { useSearchParams } from 'next/navigation';
import { useModules, usePageOn } from '@/lib/modules';
import { useAuth } from '@/lib/auth-context';
import { useWorkspace } from '@/lib/workspace-context';
import { PageHeader } from '@/components/ui/page-header';
import { ApiTokensTab } from '@/components/settings/api-tokens-tab';
import { CalendarFeedTab } from '@/components/settings/calendar-feed-tab';
import { EnvironmentsTab } from '@/components/settings/environments-tab';
import { CliToolsTab } from '@/components/settings/cli-tools-tab';
import { ChannelsTab } from '@/components/settings/channels-tab';
import { ConfigurationTab } from '@/components/settings/configuration-tab';
import { AppearanceTab } from '@/components/settings/appearance-tab';
import { GeneralTab } from '@/components/settings/general-tab';
import { HeartbeatTab } from '@/components/settings/heartbeat-tab';
import { IntegrationsTab } from '@/components/settings/integrations-tab';
import { InternetBrowserTab } from '@/components/settings/internet-browser-tab';
import { MobileTab } from '@/components/settings/mobile-tab';
import { MailboxManager } from '@/components/mail/mailbox-manager';
import { EmailIndexSetting } from '@/components/mail/email-index-setting';
import { ModulesTab } from '@/components/settings/modules-tab';
import { MyModelsTab } from '@/components/settings/my-models-tab';
import { NotificationsTab } from '@/components/settings/notifications-tab';
import { RelayTab } from '@/components/settings/relay-tab';
import { RemoteSpacesTab } from '@/components/settings/remote-spaces-tab';
import { SecurityTab } from '@/components/settings/security-tab';
import { VoiceTab } from '@/components/settings/voice-tab';
import { PluginUsageTab } from '@/components/settings/plugin-usage-tab';
import { desktopSettingsGroups, settingsPanelsOutsideIndex, type SettingsEntry } from '@/components/settings/settings-map';
import { PreferencesIndex, ScopeLabel } from '@/components/settings/preferences-index';
import { BudgetsCard } from '@/components/dashboard/budgets-card';
import { UsageSummary } from '@/components/dashboard/usage-summary';
import { UsageChart } from '@/components/dashboard/usage-chart';
import { FeatureStatus } from '@/components/dashboard/feature-status';

const icons: Record<string, LucideIcon> = { user: User, spark: Sparkles, cpu: Cpu, connect: Link2, shield: Shield, settings: Settings };

export default function SettingsPage() {
  const params = useSearchParams();
  const tab = params.get('tab');
  const { user } = useAuth();
  const modules = useModules();
  const pageOn = usePageOn();
  const { activeWorkspace } = useWorkspace();
  const mailEnabled = modules.data?.enabled.includes('mail');
  const emailIndexAvailable = activeWorkspace?.kind === 'personal' && pageOn('/email');
  const canOpen = (entry: SettingsEntry) => (
    (!entry.admin || user?.isAdmin)
    && (!entry.module || modules.data?.enabled.includes(entry.module) || (entry.adminWhenOff && user?.isAdmin && modules.data))
    && (!entry.href || pageOn(entry.href))
  );
  const panels: Record<string, React.ReactNode> = {
    'session-budget': <ConfigurationTab budgetOnly />,
    appearance: <AppearanceTab />, general: <GeneralTab />, modules: <ModulesTab />, configuration: <ConfigurationTab />, environments: <EnvironmentsTab />,
    integrations: <>{emailIndexAvailable && !mailEnabled && <EmailIndexSetting />}<IntegrationsTab /></>,
    'internet-browser': <InternetBrowserTab isAdmin={user?.isAdmin === true} />,
    folders: <IntegrationsTab foldersOnly />, 'cli-tools': <CliToolsTab />,
    mailboxes: <>{emailIndexAvailable && <EmailIndexSetting />}<MailboxManager /></>,
    channels: <ChannelsTab />, relay: <RelayTab />, 'calendar-feed': <CalendarFeedTab />, security: <SecurityTab />, 'api-tokens': <ApiTokensTab />,
    'my-models': <MyModelsTab />, 'remote-spaces': <RemoteSpacesTab />, voice: <VoiceTab />, notifications: <NotificationsTab />,
    heartbeat: <HeartbeatTab />, mobile: <MobileTab />, 'plugin-usage': <PluginUsageTab />, usage: <div className="space-y-5"><UsageSummary /><BudgetsCard /><UsageChart /></div>,
    health: <div className="space-y-5"><GeneralTab section="health" /><FeatureStatus /></div>,
  };

  if (!tab) {
    const groups = desktopSettingsGroups.map(group => ({
      ...group,
      icon: icons[group.icon],
      entries: group.entries.filter(canOpen).map(entry => ({
        ...entry,
        href: entry.href ?? `/settings?tab=${entry.tab}`,
      })),
    }));
    return <div className="settings-workspace">
      <PageHeader title="Settings" />
      <PreferencesIndex
        href="/settings"
        groupId={params.get('group')}
        groups={groups}
        searchLabel="Find a setting"
        backLabel="All settings"
        footer={user?.isAdmin && <Link href="/admin" className="inline-flex items-center gap-2 text-sm text-primary hover:underline">
          <ShieldCheck size={16} aria-hidden />Administration<ArrowRight size={14} aria-hidden />
        </Link>}
      />
    </div>;
  }

  const group = desktopSettingsGroups.find(group => group.entries.some(entry => entry.tab === tab));
  const panel = group?.entries.find(entry => entry.tab === tab) ?? settingsPanelsOutsideIndex.find(entry => entry.tab === tab);
  const entry = panel && canOpen(panel) ? panel : undefined;
  const adminPanel = entry?.admin && !group;
  const related = tab === 'notifications' && pageOn('/notifications') ? ['/notifications', 'Open Activity']
    : tab === 'environments' && user?.isAdmin ? ['/settings?tab=cli-tools', 'CLI tools']
    : tab === 'cli-tools' ? ['/settings?tab=environments', 'Environments']
    : tab === 'my-models' && pageOn('/models') ? ['/models', 'Available models & providers']
    : null;
  return <div className="settings-workspace">
    <div className="mb-4 flex flex-wrap items-center justify-between gap-3 text-sm">
      <Link href={adminPanel ? '/admin?group=system' : group ? `/settings?group=${group.id}` : '/settings'} className="inline-flex items-center gap-2 text-primary hover:underline">
        <ArrowLeft size={16} aria-hidden />{adminPanel ? 'System administration' : group?.name ?? 'All settings'}
      </Link>
      {entry && <ScopeLabel scope={entry.scope} />}
      {entry && related && <Link href={related[0]} className="text-primary hover:underline">{related[1]}</Link>}
    </div>
    <div className="settings-detail" key={tab}>
      {entry ? panels[tab] : <p>This section is unavailable or you do not have access. <Link href="/settings">Browse available settings.</Link></p>}
    </div>
  </div>;
}
