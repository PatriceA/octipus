/**
 * What Octipus tells people about vendor CLIs that run on a subscription login
 * (docs/CLI-AGENTS.md, "Subscription logins and provider terms"). Information
 * only: nothing here blocks a choice or changes which model runs.
 */

export const PROVIDER_TERMS_URL =
  'https://github.com/PatriceA/octipus/blob/main/docs/CLI-AGENTS.md#subscription-logins-and-provider-terms';

export interface SubscriptionLogin {
  cli: string;
  provider: string;
  /** The provider's terms were read and do not allow sharing an account. */
  sharingRuledOut: boolean;
}

/** GLM and Kimi are absent on purpose: they run on a key set in Octipus. */
const LOGINS: Array<SubscriptionLogin & { modelIds: string[] }> = [
  { cli: 'Claude Code', provider: 'Anthropic', sharingRuledOut: true, modelIds: ['cli/claude', 'cli/claude-code'] },
  { cli: 'Codex CLI', provider: 'OpenAI', sharingRuledOut: true, modelIds: ['cli/codex', 'cli/codex-cli'] },
  { cli: 'Antigravity', provider: 'Google', sharingRuledOut: true, modelIds: ['cli/antigravity', 'cli/agy', 'cli/gemini', 'cli/gemini-cli'] },
  { cli: 'Copilot', provider: 'GitHub', sharingRuledOut: true, modelIds: ['cli/copilot', 'cli/github-copilot'] },
  { cli: 'Mistral Vibe', provider: 'Mistral', sharingRuledOut: false, modelIds: ['cli/vibe', 'cli/mistral-vibe'] },
  { cli: 'Muse Code', provider: 'Meta', sharingRuledOut: false, modelIds: ['cli/muse'] },
  { cli: 'Grok Build', provider: 'xAI', sharingRuledOut: false, modelIds: ['cli/grok-build', 'cli/grok'] },
];

interface ModelRow {
  provider?: string;
  modelId?: string;
  isEnabled?: boolean;
  metadata?: { cliAgent?: { inheritApiKeys?: boolean; signIn?: string } } | null;
}

/** How an Antigravity model signs in, as its form offers it. */
export type AntigravitySignIn = 'google-account' | 'api-key' | 'google-cloud';

export function antigravitySignIn(cliAgent: { inheritApiKeys?: boolean; signIn?: string }): AntigravitySignIn {
  if (cliAgent.signIn === 'google-cloud') return 'google-cloud';
  return cliAgent.inheritApiKeys === true ? 'api-key' : 'google-account';
}

/** The login an install CLI model runs on, or null for an API model and a CLI that runs on API keys or cloud credentials. */
export function subscriptionLogin(model: ModelRow | undefined): SubscriptionLogin | null {
  const cliAgent = model?.metadata?.cliAgent;
  if (model?.provider !== 'cli' || cliAgent?.inheritApiKeys === true || cliAgent?.signIn === 'google-cloud') return null;
  return LOGINS.find((login) => login.modelIds.includes(model.modelId ?? '')) ?? null;
}

/** The logins behind a list of install models, one entry per CLI. */
export function subscriptionLogins(models: ModelRow[]): SubscriptionLogin[] {
  const found = models.filter((m) => m.isEnabled !== false).map(subscriptionLogin);
  return LOGINS.filter((login) => found.includes(login));
}

interface AccountRow { isActive: boolean; isAdmin: boolean; installModels: boolean }

/** Whether more than one active account may run on the install's models. */
export function installIsShared(accounts: AccountRow[]): boolean {
  return accounts.filter((a) => a.isActive && (a.isAdmin || a.installModels)).length > 1;
}

const list = (words: string[]) => new Intl.ListFormat('en').format(words);

/** What the providers of these logins say about sharing one, in one or two sentences. */
export function sharingTerms(logins: SubscriptionLogin[]): string {
  const ruledOut = logins.filter((l) => l.sharingRuledOut).map((l) => l.provider);
  const unread = logins.filter((l) => !l.sharingRuledOut).map((l) => l.provider);
  return [
    ruledOut.length > 0 &&
      `The terms of ${list(ruledOut)} do not allow making a personal account available to others, and mention no exception for families. The provider can suspend the account.`,
    unread.length > 0 && `Check whether the terms of ${list(unread)} allow this.`,
  ].filter(Boolean).join(' ');
}

/** What a personal CLI model takes as its credential (routes/models_me.rs accepts these two CLIs). */
export function personalCliCredential(modelId: string): { label: string; note: string } {
  const cli = subscriptionLogin({ provider: 'cli', modelId: modelId.trim() })?.cli;
  if (cli === 'Claude Code') {
    return {
      label: 'Claude token or Anthropic API key',
      note: 'Paste the token that “claude setup-token” prints, or an Anthropic API key. Octipus stores it encrypted on this server. Anthropic’s terms say sign-in should go through its own flow. An API key avoids the question.',
    };
  }
  if (cli === 'Codex CLI') {
    return {
      label: 'OpenAI API key',
      note: 'Codex takes an OpenAI API key here. A ChatGPT subscription cannot be added as a personal model.',
    };
  }
  return {
    label: 'CLI token or API key',
    note: 'A personal CLI model can be Claude Code (cli/claude-code) or Codex (cli/codex).',
  };
}
