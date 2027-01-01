/** Canonical destinations; search and overview cards share this list. Legacy tab URLs stay valid. */
export interface SettingsEntry {
  title: string; tab?: string; href?: string; keywords: string; admin?: boolean; module?: string;
  /** While its module is off an admin still sees the entry: its panel says the module is off and turns it on. */
  adminWhenOff?: boolean;
}
export type PreferenceScope = 'Device' | 'Account' | 'Space' | 'Installation';
type DesktopSettingsEntry = SettingsEntry & { scope: PreferenceScope | readonly PreferenceScope[] };

export const desktopSettingsGroups: Array<{
  id: string;
  name: string;
  description: string;
  icon: string;
  entries: DesktopSettingsEntry[];
}> = [
  { id: 'personal', name: 'Personal', description: 'Profile, appearance, alerts and devices', icon: 'user', entries: [
    { title: 'Profile', tab: 'general', scope: 'Account', keywords: 'account username email skill distil offer time zone timezone' },
    { title: 'Appearance', tab: 'appearance', scope: 'Device', keywords: 'theme dark light mode display colors desktop launcher wallpaper ocean full pink pixel city fire jade forest basic monochrome black white terminal' },
    { title: 'Notifications', tab: 'notifications', scope: ['Account', 'Device'], keywords: 'alerts sound' },
    { title: 'Voice & calls', tab: 'voice', scope: ['Account', 'Device'], keywords: 'Voice & Calls speech microphone dictation transcription hear speak engine whisper kokoro voices phone telephony', module: 'voice', adminWhenOff: true },
    { title: 'Mobile app', tab: 'mobile', scope: 'Device', keywords: 'Mobile App phone android' },
  ] },
  { id: 'companion', name: 'Companion', description: 'Identity, presence and what the companion remembers', icon: 'spark', entries: [
    { title: 'Identity & presence', href: '/persona', scope: ['Account', 'Device'], keywords: 'Companion appearance name persona personality instructions' },
    { title: 'Memory', href: '/memory', scope: 'Account', keywords: 'remember recall' },
    { title: 'People profiles', href: '/profiles', scope: 'Account', keywords: 'People & profiles people contacts profiles' },
    { title: 'Recall rules', href: '/recall', scope: ['Account', 'Installation'], keywords: 'knowledge context retrieval hooks tests usage' },
  ] },
  { id: 'models', name: 'Models', description: 'Available providers and personal model choices', icon: 'cpu', entries: [
    { title: 'Available models & providers', href: '/models', scope: ['Installation', 'Account'], keywords: 'Models & providers ollama openrouter default local API' },
    { title: 'My models', tab: 'my-models', scope: 'Account', keywords: 'personal models keys' },
  ] },
  { id: 'connections', name: 'Connections', description: 'Connected accounts, mailboxes, channels and tools', icon: 'connect', entries: [
    { title: 'Accounts & services', tab: 'integrations', scope: 'Account', keywords: 'oauth google github appwrite integrations' },
    { title: 'Mailboxes', tab: 'mailboxes', scope: ['Account', 'Space'], keywords: 'email imap smtp multiple inbox calendar', module: 'mail' },
    { title: 'Internet & browser', tab: 'internet-browser', scope: ['Installation', 'Device'], keywords: 'web search mwmbl brave duckduckgo searxng public pages fetch javascript chrome chromium browser extension docker native automation screenshots' },
    { title: 'Calendar feed', tab: 'calendar-feed', scope: 'Account', keywords: 'ics ical icalendar subscribe link todos goals schedules google apple outlook' },
    { title: 'Channels', tab: 'channels', scope: ['Account', 'Installation'], keywords: 'telegram teams slack discord mattermost whatsapp', module: 'channels' },
    { title: 'MCP servers', href: '/mcp', scope: 'Installation', keywords: 'extensions plugins tools', admin: true },
    { title: 'Relay', tab: 'relay', scope: 'Installation', keywords: 'hosted relay enroll invite telegram push webhook ingress tunnel', admin: true },
  ] },
  { id: 'access', name: 'Access', description: 'Folders, environments, credentials and recovery', icon: 'shield', entries: [
    { title: 'Workspace folders', tab: 'folders', scope: 'Installation', keywords: 'paths project roots directories files' },
    { title: 'Environments', tab: 'environments', scope: ['Account', 'Space'], keywords: 'Environments & Access host sandbox ssh gh oc tea CLI workstation installed programs' },
    { title: 'CLI tools', tab: 'cli-tools', scope: ['Installation', 'Account'], keywords: 'environments access command line executable gh oc tea', admin: true },
    { title: 'Permissions', href: '/permissions', scope: ['Account', 'Space'], keywords: 'Permissions & exceptions allow deny approvals scoped' },
    { title: 'Secrets', href: '/secrets', scope: 'Account', keywords: 'vault credentials keys' },
    { title: 'API tokens', tab: 'api-tokens', scope: 'Account', keywords: 'API Tokens tokens authentication' },
    { title: 'Security & recovery', tab: 'security', scope: ['Account', 'Device'], keywords: 'Recovery & security uncertain outcome auto approve two factor' },
  ] },
  { id: 'usage', name: 'Usage & features', description: 'Available features, personal usage and spending', icon: 'settings', entries: [
    { title: 'Modules', tab: 'modules', scope: 'Installation', keywords: 'Features & modules enable disable modules' },
    { title: 'Usage & budgets', tab: 'usage', scope: ['Account', 'Space'], keywords: 'cost tokens cache limits spend' },
    { title: 'Session token budget', tab: 'session-budget', scope: 'Installation', admin: true, keywords: 'session tokens cumulative limit agent.maxTokenBudget unlimited' },
    { title: 'My plugin usage', tab: 'plugin-usage', scope: 'Account', keywords: 'plugins packages usage runs cancel background' },
  ] },
];

/** Deep links to panels listed under another destination group. */
export const settingsPanelsOutsideIndex: DesktopSettingsEntry[] = [
  { title: 'Periodic checks', tab: 'heartbeat', scope: ['Account', 'Space'], keywords: 'heartbeat periodic check background todos' },
  { title: 'Spaces on other installations', tab: 'remote-spaces', scope: 'Account', keywords: 'remote federation team' },
  { title: 'Health', tab: 'health', scope: 'Installation', keywords: 'status services providers', admin: true },
  { title: 'Advanced configuration', tab: 'configuration', scope: 'Installation', keywords: 'gateway logging API settings', admin: true },
];
