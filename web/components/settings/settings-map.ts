/** Canonical destinations; search and overview cards share this list. Legacy tab URLs stay valid. */
export interface SettingsEntry {
  title: string; tab?: string; href?: string; keywords: string; admin?: boolean; module?: string;
  /** While its module is off an admin still sees the entry: its panel says the module is off and turns it on. */
  adminWhenOff?: boolean;
}
export const settingsGroups: Array<{ name: string; description: string; icon: string; entries: SettingsEntry[] }> = [
  { name: 'You & your workspace', description: 'Your profile, preferences, and devices.', icon: 'user', entries: [
    { title: 'Appearance', tab: 'appearance', keywords: 'theme dark light mode display colors desktop preview launcher workspace layout' },
    { title: 'Profile', tab: 'general', keywords: 'account username email skill distil offer time zone timezone' },
    { title: 'Companion appearance', href: '/persona', keywords: 'name persona personality instructions' },
    { title: 'Notifications', tab: 'notifications', keywords: 'alerts sound' },
    { title: 'Voice & Calls', tab: 'voice', keywords: 'speech microphone dictation transcription hear speak engine whisper kokoro voices phone telephony', module: 'voice', adminWhenOff: true },
    { title: 'Mobile App', tab: 'mobile', keywords: 'phone android' },
    { title: 'People & profiles', href: '/profiles', keywords: 'people contacts profiles' },
    { title: 'Spaces on other installs', tab: 'remote-spaces', keywords: 'remote federation team' },
  ] },
  { name: 'Companion & automation', description: 'Models, supervision, and when work runs.', icon: 'spark', entries: [
    { title: 'Companion model & supervision', href: '/companion', keywords: 'companion model budget autonomy goals' },
    { title: 'Heartbeat', tab: 'heartbeat', keywords: 'periodic check background todos' },
    { title: 'Pipelines', href: '/pipelines', keywords: 'plans stages review' },
    { title: 'Schedules & hooks', href: '/hooks', keywords: 'triggers automation' },
    { title: 'Recovery & security', tab: 'security', keywords: 'uncertain outcome auto approve two factor' },
  ] },
  { name: 'Models & knowledge', description: 'Intelligence, instructions, and context.', icon: 'cpu', entries: [
    { title: 'Models & providers', href: '/models', keywords: 'ollama openrouter default local API' },
    { title: 'My models', tab: 'my-models', keywords: 'personal models keys' },
    { title: 'Topic assignments', href: '/topics', keywords: 'roles routing models', admin: true },
    { title: 'Skills', href: '/skills', keywords: 'instructions capabilities' },
    { title: 'Memory', href: '/memory', keywords: 'remember recall' },
    { title: 'Knowledge', href: '/knowledge', keywords: 'indexing sources embeddings documents code index cocoindex' },
  ] },
  { name: 'Connected accounts', description: 'Services, mailboxes, and messaging.', icon: 'connect', entries: [
    { title: 'Accounts & services', tab: 'integrations', keywords: 'oauth google github appwrite integrations' },
    { title: 'Mailboxes', tab: 'mailboxes', keywords: 'email imap smtp multiple inbox calendar', module: 'mail' },
    { title: 'Channels', tab: 'channels', keywords: 'telegram teams slack whatsapp', module: 'channels' },
    { title: 'MCP servers', href: '/mcp', keywords: 'extensions plugins tools' },
  ] },
  { name: 'Machines & access', description: 'Where work runs and what it can reach.', icon: 'shield', entries: [
    { title: 'Workspace folders', tab: 'folders', keywords: 'paths project roots directories files' },
    { title: 'Environments & Access', tab: 'environments', keywords: 'host sandbox ssh gh oc tea CLI workstation installed programs' },
    { title: 'Permissions & exceptions', href: '/permissions', keywords: 'allow deny approvals scoped' },
    { title: 'Secrets', href: '/secrets', keywords: 'vault credentials keys' },
    { title: 'API Tokens', tab: 'api-tokens', keywords: 'tokens authentication' },
  ] },
  { name: 'System', description: 'Usage, diagnostics, and installation controls.', icon: 'settings', entries: [
    { title: 'Features & modules', tab: 'modules', keywords: 'enable disable modules' },
    { title: 'Usage & budgets', tab: 'usage', keywords: 'cost tokens cache limits spend' },
    { title: 'My plugin usage', tab: 'plugin-usage', keywords: 'plugins packages usage runs cancel background' },
    { title: 'Health & diagnostics', tab: 'health', keywords: 'status services providers', admin: true },
    { title: 'Advanced configuration', tab: 'configuration', keywords: 'gateway logging API settings', admin: true },
    { title: 'Tools', href: '/tools', keywords: 'tool inventory', admin: true },
    { title: 'Evaluations', href: '/eval', keywords: 'tests benchmarks', admin: true },
    { title: 'Administration', href: '/admin', keywords: 'users accounts roles organizations quotas budgets plugins audit federation admin', admin: true },
  ] },
];

export type PreferenceScope = 'Device' | 'Account' | 'Space' | 'Installation';
type DesktopSettingsEntry = SettingsEntry & { scope: PreferenceScope | readonly PreferenceScope[] };

const classicEntries = settingsGroups.flatMap(group => group.entries);

function setting(key: string, scope: DesktopSettingsEntry['scope'], title?: string): DesktopSettingsEntry {
  const entry = classicEntries.find(item => (item.tab ?? item.href) === key);
  if (!entry) throw new Error(`Unknown setting: ${key}`);
  return { ...entry, scope, title: title ?? entry.title, keywords: `${entry.title} ${entry.keywords}` };
}

export const desktopSettingsGroups: Array<{
  id: string;
  name: string;
  description: string;
  icon: string;
  entries: DesktopSettingsEntry[];
}> = [
  { id: 'personal', name: 'Personal', description: 'Profile, appearance, alerts and devices', icon: 'user', entries: [
    setting('general', 'Account'),
    setting('appearance', 'Device'),
    setting('notifications', ['Account', 'Device']),
    setting('voice', ['Account', 'Device'], 'Voice & calls'),
    setting('mobile', 'Device', 'Mobile app'),
  ] },
  { id: 'companion', name: 'Companion', description: 'Identity, presence and what the companion remembers', icon: 'spark', entries: [
    setting('/persona', ['Account', 'Device'], 'Identity & presence'),
    setting('/memory', 'Account'),
    setting('/profiles', 'Account', 'People profiles'),
    { title: 'Recall rules', href: '/recall', scope: ['Account', 'Installation'], keywords: 'knowledge context retrieval hooks tests usage' },
  ] },
  { id: 'models', name: 'Models', description: 'Available providers and personal model choices', icon: 'cpu', entries: [
    setting('/models', ['Installation', 'Account'], 'Available models & providers'),
    setting('my-models', 'Account'),
  ] },
  { id: 'connections', name: 'Connections', description: 'Connected accounts, mailboxes, channels and tools', icon: 'connect', entries: [
    setting('integrations', 'Account'),
    setting('mailboxes', ['Account', 'Space']),
    setting('channels', ['Account', 'Installation']),
    { ...setting('/mcp', 'Installation'), admin: true },
  ] },
  { id: 'access', name: 'Access', description: 'Folders, environments, credentials and recovery', icon: 'shield', entries: [
    setting('folders', 'Installation'),
    setting('environments', ['Account', 'Space'], 'Environments'),
    { title: 'CLI tools', tab: 'cli-tools', scope: ['Installation', 'Account'], keywords: 'environments access command line executable gh oc tea', admin: true },
    setting('/permissions', ['Account', 'Space'], 'Permissions'),
    setting('/secrets', 'Account'),
    setting('api-tokens', 'Account', 'API tokens'),
    setting('security', ['Account', 'Device'], 'Security & recovery'),
  ] },
  { id: 'usage', name: 'Usage & features', description: 'Available features, personal usage and spending', icon: 'settings', entries: [
    setting('modules', 'Installation', 'Modules'),
    setting('usage', ['Account', 'Space']),
    setting('plugin-usage', 'Account'),
  ] },
];
