/**
 * Answers → the steps that set Octipus up (docs/ONBOARDING.md). Pure: the web
 * guide shows the list before anything happens, then runs it step by step
 * through the existing API routes with the person's own session, so every
 * check those routes make (admin only, valid paths, known roles) still applies.
 *
 * A step whose result is already in place is not done again (a model that
 * exists is not added again, an enabled role agent is not re-enabled): it is
 * listed as `done`, so the person sees it was found, not forgotten. The same
 * step asked for by two use cases appears once.
 */
import { cliModelName, EMBEDDING_MODELS, IMAGE_MODELS, KEY_PROVIDERS, keyAvailable, mediaKeyProvider, picked, sectionsFor, VOICE_ENGINES } from './use-cases';
import type { Answers, ApiCall, ConfiguredModel, ModelIdentity, OllamaModel, OnboardingState, PlanStep, UseCaseId } from './types';

/** The lanes `/topics/assign-all` binds (src/models/topics.ts TEXT_TOPIC_VALUES). */
export const TEXT_LANES = ['build', 'everyday', 'verify', 'research', 'background'];

export interface PlanOptions {
  /** A password for each login the guide creates; the browser passes a random one. */
  newPassword: () => string;
}

/** The model config name the guide uses for a provider's model. */
export function modelName(provider: string, modelId: string): string {
  return `${provider} ${modelId}`;
}

/**
 * A workspace slug for an area name: lowercase letters, digits and dashes, at
 * most 32 characters, starting and ending with a letter or digit (the
 * server's rule). A name with no Latin letters or digits gets `area-<hash>`,
 * so two such names do not collide.
 */
export function slugify(name: string): string {
  const base = name.toLowerCase().normalize('NFKD').replace(/[\u0300-\u036f]/g, '').replace(/[^a-z0-9]+/g, '-').slice(0, 32).replace(/^-+|-+$/g, '');
  if (base) return base;
  let h = 0;
  for (const ch of name) h = (Math.imul(h, 31) + (ch.codePointAt(0) ?? 0)) >>> 0;
  return `area-${h.toString(36)}`;
}

const str = (a: Answers, id: string): string => (typeof a[id] === 'string' ? (a[id] as string).trim() : '');
const yes = (a: Answers, id: string): boolean => a[id] === true;
const list = (a: Answers, id: string): string[] => {
  const v = a[id];
  const raw = Array.isArray(v) ? v : typeof v === 'string' ? v.split('\n') : [];
  return [...new Set(raw.map((x) => x.trim()).filter(Boolean))];
};

class Plan {
  private steps = new Map<string, PlanStep>();
  readonly bindings: Record<string, string> = {};
  readonly ollamaModels: Record<string, OllamaModel> = {};
  readonly modelConfigs: Record<string, ModelIdentity> = {};
  keptChatProbe?: OnboardingState['models']['connection'];
  add(step: PlanStep): void {
    if (!this.steps.has(step.id)) this.steps.set(step.id, step);
  }
  has(id: string): boolean {
    return this.steps.has(id);
  }
  api(id: string, title: string, call: ApiCall, extra: { detail?: string; dependsOn?: string[]; optional?: boolean; secret?: boolean; reveal?: string } = {}): void {
    this.add({ id, title, kind: 'api', call, ...extra });
  }
  /** Already in place: listed, never called. */
  done(id: string, title: string, detail?: string): void {
    this.add({ id, title, kind: 'done', ...(detail ? { detail } : {}) });
  }
  blocked(id: string, title: string, owner: 'admin' | 'user', detail: string, action?: { href: string; label: string }, dependsOn?: string[]): void {
    // A shared prerequisite can be requested by multiple roles. Manual review
    // must win over an earlier proposed write regardless of selection order.
    this.steps.set(id, { id, title, kind: 'blocked', owner, detail, action, dependsOn });
  }
  list(): PlanStep[] {
    return [...this.steps.values()];
  }
}

/** An enabled model must match the requested provider and ID and use a supported connection. */
export function matchesModelConfig(current: ConfiguredModel | undefined, expected: ModelIdentity): boolean {
  return current?.enabled === true && current.provider === expected.provider && current.modelId === expected.modelId && current.connectionOverride === false;
}

/** An enabled Ollama row must point at the same model and server that the guide will use. */
export function matchesOllamaModel(current: OllamaModel | undefined, expected: OllamaModel): boolean {
  return current?.enabled === true && current.modelId === expected.modelId && Boolean(current.endpoint)
    && current.endpoint?.replace(/\/+$/, '') === expected.endpoint?.replace(/\/+$/, '');
}

/** Add or reuse a verified model. A name conflict requires review before assignment. */
function ensureModel(plan: Plan, s: OnboardingState, name: string, body: ModelIdentity & { endpoint?: string } & Record<string, unknown>, title: string, dependsOn?: string[]): string | null {
  const { provider, modelId, endpoint } = body;
  const expected = { provider, modelId };
  const ollama = provider === 'ollama' && endpoint ? { modelId, endpoint, enabled: true } : undefined;
  const id = `model:${name}`;
  const exists = s.models.names.includes(name);
  if (exists && (!matchesModelConfig(s.models.modelConfigs?.[name], expected) || (ollama && !matchesOllamaModel(s.models.ollamaModels?.[name], ollama)))) {
    plan.blocked(`model:${name}`, `Review the existing model "${name}"`, 'admin',
      'The guide could not confirm an enabled model under this name with the selected provider, model ID and connection. Review it in Models, or rename the existing model. Then recheck setup.',
      { href: '/models', label: 'Models' });
    return null;
  }
  plan.modelConfigs[name] = expected;
  if (ollama) {
    plan.ollamaModels[name] = ollama;
    ollamaUrl(plan, s, ollama.endpoint);
  }
  if (exists) {
    plan.done(id, `The model "${name}" is already added`);
    return '';
  }
  plan.api(id, title, { method: 'POST', path: '/models', body: { name, ...body } }, { dependsOn });
  return id;
}

/** Bind `name` to `topic` after the comma-separated step ids in `after`. */
function bind(plan: Plan, s: OnboardingState, topic: string, name: string, after: string, title: string): void {
  plan.bindings[topic] = name;
  if (s.models.byTopic[topic] === name && !(TEXT_LANES.includes(topic) && plan.has('assign-all'))) {
    plan.done(`bind:${topic}`, `${title}: already set`);
    return;
  }
  const deps = after.split(',').filter(Boolean);
  plan.api(`bind:${topic}`, title, { method: 'PUT', path: `/topics/${topic}/binding`, body: { primaryModel: name } }, { dependsOn: deps.length ? deps : undefined });
}

function permission(plan: Plan, s: OnboardingState, toolId: 'tasks' | 'messaging', action: 'write' | 'send', why: string, reviewOnly = false): void {
  const current = toolId === 'tasks' ? s.permissions.tasksWrite : s.permissions.messagingSend;
  if (current === 'ALLOW') {
    plan.done(`perm:${toolId}/${action}`, `Agents may already ${why}`, `${toolId} → ${action} is Allow.`);
    return;
  }
  if (reviewOnly) {
    plan.blocked(`perm:${toolId}/${action}`, `Review permission to ${why}`, 'user',
      `The current permission is ${current}. Scheduled role tasks require Tasks → Write to be Allow. If an administrator manages this permission, ask them to review it.`,
      { href: '/permissions', label: 'Permissions' });
    return;
  }
  plan.api(`perm:${toolId}/${action}`, `Allow agents to ${why}`, { method: 'PUT', path: '/tools/permissions', body: { toolId, action, level: 'ALLOW' } }, {
    detail: `${toolId} → ${action} set to Allow. Background runs cannot ask you, so anything left on Ask is refused.`,
  });
}

/** Background agents need the server's heartbeat. */
function serverHeartbeat(plan: Plan, s: OnboardingState): string[] {
  const heartbeat = 'setting:heartbeat.enabled';
  if (s.heartbeat.serverEnabled) {
    plan.done('setting:heartbeat.enabled', 'The heartbeat already runs on this server');
  } else if (s.isAdmin) {
    plan.api('setting:heartbeat.enabled', 'Turn on the heartbeat for this server', { method: 'PUT', path: '/settings/heartbeat.enabled', body: { value: true } }, {
      detail: 'The regular check-in that background agents run on. A check that finds nothing costs nothing.',
    });
  } else {
    plan.blocked(heartbeat, 'Turn on the server heartbeat', 'admin', 'Ask your administrator to enable the heartbeat so scheduled work can run.');
  }
  return [heartbeat, ...(plan.has('assign-all') ? ['assign-all', 'test:main'] : [])];
}

function roleAgent(plan: Plan, s: OnboardingState, role: string, pipelineTemplate: string, title: string): void {
  const after = serverHeartbeat(plan, s);
  const existing = s.roleAgents.find((r) => r.role === role);
  const wanted = pipelineTemplate || null;
  permission(plan, s, 'tasks', 'write', 'work your to-do list', existing?.enabled === true);
  if (existing?.enabled && existing.pipelineTemplate === wanted) {
    plan.done(`role:${role}`, `The ${role} agent is already enabled`);
    return;
  }
  const template = s.pipelineTemplates.find((t) => t.id === pipelineTemplate);
  plan.api(`role:${role}`, title, { method: 'PUT', path: '/tasks/role-agents', body: { role, enabled: true, pipelineTemplate: wanted } }, {
    dependsOn: [...after, 'perm:tasks/write'], detail: template ? `Each task runs through the ${template.name} pipeline.` : 'It works each task itself.',
  });
}

function connectMailbox(plan: Plan, s: OnboardingState, provider: 'google' | 'microsoft', why: string): string {
  if (s.mailbox) {
    plan.done('connect:mailbox', `Your ${s.mailbox === 'google' ? 'Google' : 'Microsoft'} account is already connected`);
    return 'connect:mailbox';
  }
  if (!s.oauthClients[provider]) {
    const label = provider === 'google' ? 'Google' : 'Microsoft';
    plan.blocked(`todo:oauth-client:${provider}`, `Add a ${label} sign-in client`, 'admin',
      `Connecting a mailbox needs a ${label} OAuth client. ${s.isAdmin ? 'Add it in Secrets and recheck.' : 'Ask your administrator to add it.'}`,
      s.isAdmin ? { href: '/secrets', label: 'Secrets' } : undefined);
    return `todo:oauth-client:${provider}`;
  }
  plan.add({
    id: 'connect:mailbox',
    kind: 'connect',
    title: `Connect your ${provider === 'google' ? 'Google' : 'Microsoft'} account`,
    detail: why,
    start: { method: 'GET', path: `/auth/oauth/${provider}/authorize` },
    doneWhen: { mailbox: true },
  });
  return 'connect:mailbox';
}

function modelSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  if (!s.isAdmin) {
    if (!s.models.chatAssigned) plan.blocked('models:chat', 'Connect a model for chat', 'admin', 'Ask your administrator to assign a shared chat model, or connect and assign a personal model in My models.',
      { href: '/settings?tab=my-models', label: 'My models' });
    return;
  }
  const source = str(a, 'models.source');
  let main = '';
  let mainStep = '';
  let tested: OnboardingState['models']['connection'];
  const connection = s.models.connection;
  if (source === 'keep' && connection && !connection.apiKeyRef && (!connection.endpoint || connection.provider === 'ollama')) {
    tested = connection;
    plan.keptChatProbe = connection;
  }
  let keyStep: string[] | undefined;
  if (source === 'key') {
    const provider = str(a, 'models.provider');
    const modelId = str(a, 'models.modelId') || KEY_PROVIDERS.find((p) => p.id === provider)?.model || '';
    const key = str(a, 'models.key');
    if (!provider || !modelId) return;
    if (key) {
      plan.api('key:main', `Store your ${KEY_PROVIDERS.find((p) => p.id === provider)?.label ?? provider} API key`, {
        method: 'PUT', path: '/settings/batch', body: { settings: { [`${provider}.apiKey`]: key } },
      }, { secret: true, detail: 'Encrypted in the vault.' });
      keyStep = ['key:main'];
    }
    const name = modelName(provider, modelId);
    const step = ensureModel(plan, s, name, { provider, modelId }, `Add the model ${modelId}`, keyStep);
    if (step !== null) {
      tested = { provider, modelId };
      main = name;
      mainStep = step;
    }
  } else if (source === 'cli') {
    const tool = s.cliTools.find((t) => t.modelId === str(a, 'models.cliTool'));
    if (!tool) return;
    const name = cliModelName(tool.name);
    const step = ensureModel(plan, s, name, { provider: 'cli', modelId: tool.modelId }, `Add ${tool.name} as a model`);
    if (step !== null) {
      tested = { provider: 'cli', modelId: tool.modelId };
      main = name;
      mainStep = step;
    }
  } else if (source === 'ollama') {
    const url = str(a, 'models.ollamaUrl') || s.ollama.url;
    const modelId = str(a, 'models.ollamaModel');
    if (!modelId) return;
    const name = modelName('ollama', modelId);
    const step = ensureModel(plan, s, name, { provider: 'ollama', modelId, endpoint: url }, `Add the local model ${modelId}`);
    if (step !== null) {
      tested = { provider: 'ollama', modelId, endpoint: url };
      main = name;
      mainStep = step;
    }
  }

  if (tested) {
    plan.api('test:main', tested.provider === 'cli' ? 'Check that the coding CLI answers' : 'Check that the model answers', {
      method: 'POST', path: '/models/test', body: tested,
    }, { dependsOn: [...new Set([mainStep, ...(keyStep ?? [])].filter(Boolean))],
      detail: 'Sends a short test message through the selected connection. Provider usage charges may apply.' });
  }
  if (source === 'keep' && s.models.chatAssigned) plan.done('models:chat', 'A model is assigned to chat',
    tested ? undefined : 'This connection stays untested in the guide. Review it in Models.');
  if (source === 'keep' && s.models.textReady) plan.done('models:lanes', 'All five text lanes have a primary model');
  if (main) for (const lane of TEXT_LANES) plan.bindings[lane] = main;
  if (main && TEXT_LANES.every((t) => s.models.byTopic[t] === main)) plan.done('assign-all', `"${main}" is already assigned to all five text lanes`);
  else if (main) {
    plan.api('assign-all', 'Assign it to all five text lanes', { method: 'POST', path: '/topics/assign-all', body: { model: main } }, {
      dependsOn: tested ? ['test:main'] : mainStep ? [mainStep] : undefined,
      detail: 'Chat, coding, research, checking and background jobs. Give single jobs their own model later in Topic assignments.',
    });
  }

  // A separate checker, bound after assign-all (which binds verify to the main model too).
  const verify = str(a, 'models.verifyModelId');
  if (source === 'key' && tested && yes(a, 'models.verify') && verify && verify !== tested.modelId) {
    const name = modelName(tested.provider, verify);
    const step = ensureModel(plan, s, name, { provider: tested.provider, modelId: verify }, `Add ${verify} for checking work`, keyStep);
    if (step !== null) bind(plan, s, 'verify', name, [step, plan.has('assign-all') ? 'assign-all' : ''].filter(Boolean).join(','), `Use ${verify} to check work`);
  }

  const embedding = str(a, 'models.embedding');
  if (embedding === 'keep' && s.models.embeddingReady) plan.done('models:embedding', 'Document search already has a model');
  if (embedding === 'local' && !s.models.embeddingReady) {
    // A background download; the install binds the model only while the lane is still unbound.
    plan.api('local-embedding', `Install ${s.localEmbedding?.label ?? 'the local embedding model'} on this server`, { method: 'POST', path: '/local-engine/install', body: {} }, {
      detail: 'Downloads in the background. Follow progress in Topic assignments and recheck here.',
    });
  }
  if (embedding === 'ollama' || embedding === 'openai') {
    const m = EMBEDDING_MODELS[embedding];
    const url = str(a, 'models.ollamaUrl') || s.ollama.url;
    let deps: string[] | undefined;
    const key = str(a, 'models.embeddingKey');
    if (embedding === 'openai' && key) {
      plan.api('key:openai', 'Store your OpenAI API key for search', { method: 'PUT', path: '/settings/batch', body: { settings: { 'openai.apiKey': key } } }, { secret: true });
      deps = ['key:openai'];
    }
    const name = modelName(m.provider, m.modelId);
    const title = `Add ${m.modelId} for search`;
    const step = ensureModel(plan, s, name, { provider: m.provider, modelId: m.modelId, ...(embedding === 'ollama' ? { endpoint: url } : {}) }, title, deps);
    if (step !== null) bind(plan, s, 'embedding', name, step, 'Use it to search documents, notes and memories');
  }
}

/**
 * The key a media choice needs: stored from the answer, or already there, or
 * a to-do to add it (and the lane stays unbound). Returns the step ids the
 * media steps wait for, or null when there is no key to use.
 */
function mediaKey(plan: Plan, a: Answers, s: OnboardingState, provider: string, answer: string): string[] | null {
  const label = KEY_PROVIDERS.find((p) => p.id === provider)?.label ?? provider;
  const key = str(a, answer);
  if (key) {
    plan.api(`key:${provider}`, `Store your ${label} API key`, { method: 'PUT', path: '/settings/batch', body: { settings: { [`${provider}.apiKey`]: key } } }, { secret: true, detail: 'Encrypted in the vault.' });
    return [`key:${provider}`];
  }
  if (keyAvailable(a, s, provider)) return plan.has('key:main') && str(a, 'models.provider') === provider ? ['key:main'] : plan.has(`key:${provider}`) ? [`key:${provider}`] : [];
  plan.blocked(`todo:key:${provider}`, `Add your ${label} API key`, 'admin', 'Store the key in Secrets and recheck.', { href: '/secrets', label: 'Secrets' });
  return null;
}

/**
 * Images and audio (docs/MEDIA.md, docs/VOICE.md), admins only. Nothing is
 * planned unless chosen: the default answers skip both.
 */
function mediaSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  if (!s.isAdmin) return;
  const imageProvider = mediaKeyProvider(a, 'image');
  const image = IMAGE_MODELS.find((m) => m.provider === imageProvider);
  if (image) {
    const deps = mediaKey(plan, a, s, image.provider, 'media.imageKey');
    if (deps) {
      const name = modelName(image.provider, image.modelId);
      // An image model is not a chat model: it calls no tools and streams nothing.
      const step = ensureModel(plan, s, name, { provider: image.provider, modelId: image.modelId, supportsTools: false, supportsStreaming: false }, `Add ${image.modelId} for drawing images`, deps.length ? deps : undefined);
      const previous = s.models.byTopic.image_generation;
      if (step !== null && previous && previous !== name) {
        // A model already draws here: it stays, as the backup (nothing that worked stops working).
        plan.bindings.image_generation = name;
        plan.api('bind:image_generation', `Use ${image.modelId} to generate images (${previous} stays as backup)`,
          { method: 'PUT', path: '/topics/image_generation/binding', body: { primaryModel: name, backupModel: previous } }, { dependsOn: step ? [step] : undefined });
      } else if (step !== null) {
        bind(plan, s, 'image_generation', name, step, `Use ${image.modelId} to generate images`);
      }
    }
  }

  const voice = str(a, 'media.voice');
  if (voice !== 'local' && voice !== 'cloud') return;
  const provider = voice === 'cloud' ? mediaKeyProvider(a, 'voice') : 'local';
  if (provider !== 'local' && provider !== 'openai' && provider !== 'mistral') return;
  // A key entered for images serves voice too when it is the same provider.
  const deps = provider === 'local' ? [] : plan.has(`key:${provider}`) ? [`key:${provider}`] : mediaKey(plan, a, s, provider, 'media.voiceKey');
  if (!deps) return;
  // The engines come from the speech catalog (POST /voice/engines/use creates
  // the row and binds it primary; one it replaces stays as the backup). The
  // route is the Voice module's, turned on first (requiredModules).
  const after = [...deps, ...moduleDependency(s, 'voice')];
  const engines = VOICE_ENGINES[provider];
  for (const [direction, title] of [['stt', 'Hear you (speech to text)'], ['tts', 'Speak replies (text to speech)']] as const) {
    const engine = direction === 'stt' ? engines.stt : engines.tts;
    const size = 'size' in engine && engine.size ? { size: engine.size } : {};
    // A local engine has to be downloaded before it can run: registering it
    // alone left the lane "Off — not installed". The install runs on the
    // server in the background and binds the engine when it is done.
    const call: ApiCall = provider === 'local'
      ? { method: 'POST', path: '/voice/engines/install', body: { engine: engine.engine, ...size, makePrimary: true } }
      : { method: 'POST', path: '/voice/engines/use', body: { direction, engine: engine.engine, ...size, makePrimary: true } };
    const action = provider === 'local'
      ? `Start installing ${engine.name} for ${direction === 'stt' ? 'speech to text' : 'text to speech'}`
      : `${title} with ${engine.name}`;
    plan.api(`voice:${direction}`, action, call, {
      dependsOn: after.length ? after : undefined,
      detail: provider === 'local'
        ? 'Downloads to this server in the background (needs `uv`); follow it under Settings → Voice.'
        : 'Uses your API key; billed by the provider.',
    });
  }
}

function ollamaUrl(plan: Plan, s: OnboardingState, url: string): void {
  if (!url || url === s.ollama.url) return;
  plan.api('setting:ollama.url', `Point Octipus at Ollama on ${url}`, { method: 'PUT', path: '/settings/ollama.url', body: { value: url } });
}

function areaSteps(plan: Plan, a: Answers, s: OnboardingState, opts: PlanOptions): void {
  if (yes(a, 'areas.separate')) {
    const known = new Set(s.workspaces.flatMap((w) => [w.name.toLowerCase(), w.slug]));
    for (const name of list(a, 'areas.names')) {
      const slug = slugify(name);
      if (known.has(name.toLowerCase()) || known.has(slug)) {
        plan.done(`area:${slug}`, `The area "${name}" already exists`);
        continue;
      }
      known.add(slug);
      plan.api(`area:${slug}`, `Create the area "${name}"`, { method: 'POST', path: '/me/workspaces', body: { slug, name: name.slice(0, 120) } }, {
        detail: 'Its own chats, tasks, notes and documents. Switch to it at the top of the page.',
      });
    }
  }
  const space = str(a, 'areas.spaceName');
  const hasSpace = s.workspaces.some((w) => w.kind === 'shared' && w.name.toLowerCase() === space.toLowerCase());
  if (yes(a, 'areas.team') && space && hasSpace) plan.done('space', `The shared space "${space}" already exists`);
  if (yes(a, 'areas.team') && space && !hasSpace) {
    plan.api('space', `Create the shared space "${space}"`, { method: 'POST', path: '/spaces', body: { name: space.slice(0, 120) } }, {
      detail: 'Invite people from the space\'s settings.',
    });
  }
  if (s.isAdmin && yes(a, 'areas.logins')) {
    for (const username of list(a, 'areas.loginNames')) {
      const clean = username.toLowerCase().replace(/[^a-z0-9._-]/g, '');
      if (!clean) continue;
      const password = opts.newPassword();
      plan.api(`login:${clean}`, `Create the login "${clean}"`, { method: 'POST', path: '/admin/users', body: { username: clean, password } }, {
        secret: true,
        reveal: `Login ${clean}, password ${password}. Copy it now: it is not shown again. Sign in as ${clean} to connect that company's mailbox and run this guide for it.`,
      });
    }
  }
}

function chatSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  const channel = str(a, 'chat.channel');
  if (!channel || channel === 'none') return;
  const after = moduleDependency(s, 'channels');
  if (s.channels.linked.includes(channel)) {
    plan.done(`link:${channel}`, `Your ${channel === 'teams' ? 'Teams' : channel[0].toUpperCase() + channel.slice(1)} chat is already linked`);
    return;
  }
  if (channel === 'telegram') {
    const token = s.isAdmin ? str(a, 'chat.telegramToken') : '';
    if (token) {
      plan.api('setting:telegram.botToken', 'Start your Telegram bot', { method: 'PUT', path: '/settings/telegram.botToken', body: { value: token } }, { secret: true, dependsOn: after });
    }
    if (s.channels.configured.includes('telegram') || token) {
      plan.add({
        id: 'link:telegram',
        kind: 'code',
        title: 'Link your Telegram account',
        prompt: 'In Telegram, open a private chat with your bot and send /link. It answers with a 6-character code: type it here.',
        call: { method: 'POST', path: '/auth/link', field: 'code' },
        dependsOn: token ? [...after, 'setting:telegram.botToken'] : after,
      });
      return;
    }
  }
  const configured = s.channels.configured.includes(channel);
  plan.blocked(`todo:channel:${channel}`, `Connect ${channel === 'teams' ? 'Microsoft Teams' : channel[0].toUpperCase() + channel.slice(1)}`,
    configured ? 'user' : 'admin', configured
      // Mattermost and Discord keep a leading slash for their own commands.
      ? `Message the Octipus bot there and send ${channel === 'mattermost' || channel === 'discord' ? 'the word link' : '/link'}; enter the code under Settings → Channels.`
      : !s.isAdmin ? 'Ask your admin to connect it under Settings → Channels.'
        : channel === 'mattermost' ? 'Set the server address under Settings → Channels and the bot token under Secrets, then restart the backend.'
        : channel === 'discord' ? 'Set the bot token under Secrets, then restart the backend.'
          : 'Its app credentials go under Settings → Channels.',
    after.length === 0 && (configured || s.isAdmin) ? { href: '/settings?tab=channels', label: 'Channels' } : undefined, after);
}

function devSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  if (s.isAdmin) {
    const chosen = list(a, 'dev.cli').map((id) => s.cliTools.find((t) => t.modelId === id))
      .filter((tool): tool is OnboardingState['cliTools'][number] => tool?.available === true);
    for (const [index, tool] of chosen.entries()) {
      const name = cliModelName(tool.name);
      const step = ensureModel(plan, s, name, { provider: 'cli', modelId: tool.modelId }, `Add ${tool.name} for coding agents`);
      if (index === 0 && step !== null && yes(a, 'dev.cliForBuild')) {
        // After assign-all (models section), which binds build to the main model.
        bind(plan, s, 'build', name, [step, plan.has('assign-all') ? 'assign-all' : ''].filter(Boolean).join(','), `Use ${tool.name} for coding work`);
      }
    }
    const root = str(a, 'dev.root');
    if (root && root === s.workspaceRoot) plan.done('workspace-root', `Agents already work in ${root}`);
    if (root && root !== s.workspaceRoot) {
      plan.api('workspace-root', `Work in ${root}`, { method: 'PUT', path: '/workspace', body: { rootPath: root } }, { detail: 'Agents read and write code inside this folder.' });
    }
  }
  const token = str(a, 'dev.githubToken');
  if (token) {
    plan.api('vault:github_token', 'Store your GitHub token', { method: 'POST', path: '/vault', body: { name: 'github_token', value: token, credentialType: 'api_key' } }, { secret: true, optional: true });
  }
  if (yes(a, 'dev.roleAgent')) roleAgent(plan, s, 'coding', str(a, 'dev.pipeline'), 'Turn on the coding agent');
}

function trackerSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  // `github` needs no step of its own: the GitHub tool uses the gh sign-in or
  // the token from the development section. An answer saved before Jira and
  // Linear were removed (`jira`, `linear`) plans nothing.
  const tracker = str(a, 'tools.tracker');
  const url = str(a, 'tools.mcpUrl');
  const name = str(a, 'tools.mcpName') || 'tracker';
  if (tracker === 'mcp' && s.isAdmin && s.mcpServers.includes(name)) plan.done(`mcp:${name}`, `The MCP server "${name}" already exists`);
  else if (tracker === 'mcp' && s.isAdmin && url) {
    plan.api(`mcp:${name}`, `Add the MCP server "${name}"`, {
      method: 'POST', path: '/mcp/servers', body: { name, transport: 'streamable-http', sseUrl: url, isEnabled: true },
    }, { detail: url });
  }
}

/** The standing instructions the heartbeat reads, from the company answers. Pure. */
/** `chats`: the chat channels will be on, so `send_to_user` exists (docs/MODULES.md). */
export function standingInstructions(a: Answers, chats = true): string {
  const lines = ['# HEARTBEAT', ''];
  const name = str(a, 'company.name');
  const about = str(a, 'company.about');
  if (name || about) lines.push(`About ${name || 'the company'}: ${about || '(not described yet)'}`, '');
  if (yes(a, 'company.mail')) {
    lines.push('## Email');
    const urgent = str(a, 'company.urgent');
    if (urgent) lines.push(`- Tell me right away (${chats ? 'send_to_user' : 'in your final answer'}) about: ${urgent.replace(/\s*\n\s*/g, '; ')}`);
    lines.push('- Work that needs doing: add a task with the email as source.');
    lines.push('- Newsletters, notifications and receipts: no action.');
    lines.push(str(a, 'company.send') === 'send'
      ? '- Routine replies may be sent; anything about money, contracts or complaints is drafted for me instead.'
      : '- Never send email: save a reply draft and tell me it is there.');
    lines.push('');
  }
  if (yes(a, 'company.ideas')) {
    lines.push('## Ideas', '- Ideas on my list assigned to "general" are yours to work on: research first, then a short plan, then ask me before anything costs money.', '');
  }
  return lines.join('\n').trim();
}

function companySteps(plan: Plan, a: Answers, s: OnboardingState): void {
  const chats = moduleOnAfter(a, s, 'channels');
  const body = standingInstructions(a, chats);
  if (body.split('\n').length > 1) {
    plan.api('standing-instructions', s.standingInstructions ? 'Add to your standing instructions' : 'Write your standing instructions', {
      method: 'PUT', path: '/onboarding/standing-instructions', body: { body },
    }, { detail: 'The pinned "heartbeat" note every check-in reads. Edit it any time under Notes.' });
  }
  if (yes(a, 'company.mail')) {
    const provider = str(a, 'mailbox.provider') === 'microsoft' ? 'microsoft' : 'google';
    const connect = connectMailbox(plan, s, provider, 'Octipus reads new mail and saves drafts; it does not send unless you allow it.');
    const inbox = moduleDependency(s, 'inbox');
    const after = [connect, ...serverHeartbeat(plan, s), ...inbox];
    permission(plan, s, 'tasks', 'write', 'add tasks to your list');
    // The messaging tool is the `channels` module's (docs/MODULES.md).
    if (chats) permission(plan, s, 'messaging', 'send', 'message you in your chat');
    const interval = Number(str(a, 'company.interval')) || 15;
    // The inbox watch is the `inbox` module's (docs/MODULES.md).
    if (s.heartbeat.enabled && s.heartbeat.watchEmail && s.heartbeat.intervalMinutes === interval && inbox.length === 0 && s.mailbox && s.heartbeat.serverEnabled) {
      plan.done('heartbeat:me', `Your inbox watch is configured for every ${interval} minutes`);
    } else {
      plan.api('heartbeat:me', `Check your inbox every ${interval} minutes`, {
        method: 'PUT', path: '/heartbeat/me', body: { enabled: true, watchEmail: true, intervalMinutes: interval },
      }, { dependsOn: [...after, 'perm:tasks/write', ...(chats ? ['perm:messaging/send'] : [])], detail: 'Only mail that arrives from now on.' });
    }
  }
  if (yes(a, 'company.ideas')) roleAgent(plan, s, 'general', str(a, 'company.ideasPipeline'), 'Turn on an agent for your ideas (role "general")');
}

function productSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  if (yes(a, 'product.roleAgent')) roleAgent(plan, s, 'pm', str(a, 'product.pipeline'), 'Turn on the product agent (role "pm")');
  if (yes(a, 'product.calendar')) {
    const provider = str(a, 'mailbox.provider') === 'microsoft' ? 'microsoft' : 'google';
    const connect = connectMailbox(plan, s, provider, 'Octipus reads your calendar to prepare you for meetings.');
    const inbox = moduleDependency(s, 'inbox');
    const after = [connect, ...serverHeartbeat(plan, s), ...inbox];
    if (s.heartbeat.enabled && inbox.length === 0 && s.mailbox && s.heartbeat.serverEnabled) plan.done('heartbeat:me', 'Your heartbeat is already on');
    else if (!plan.has('heartbeat:me')) {
      plan.api('heartbeat:me', 'Turn on your heartbeat', { method: 'PUT', path: '/heartbeat/me', body: { enabled: true } }, {
        dependsOn: after,
      });
    }
  }
}

function researchSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  if (yes(a, 'research.roleAgent')) roleAgent(plan, s, 'research', str(a, 'research.pipeline'), 'Turn on the research agent');
}

/** The answer that holds the modules picked in the guide's review, when changed there. */
export const MODULES_PICKED = 'modules.picked';

/**
 * The modules the use cases bring: those of the use cases picked, and the
 * chat channels when a chat was picked to talk to Octipus from (Telegram,
 * Slack, …). What the guide's picker starts from.
 */
function defaultModules(a: Answers, s: OnboardingState): string[] {
  return [...broughtModules(a, s).keys()];
}

function broughtModules(a: Answers, s: OnboardingState): Map<string, string> {
  const wanted = new Map<string, string>();
  const useCases = (a._useCases as UseCaseId[] | undefined) ?? [];
  for (const useCase of useCases) for (const m of s.modules?.byUseCase[useCase] ?? []) wanted.set(m.id, m.title);
  const chatChannel = typeof a._chatChannel === 'string' ? a._chatChannel : '';
  if (chatChannel && chatChannel !== 'none') wanted.set('channels', 'Chat channels');
  return wanted;
}

/**
 * The modules the answers need, whatever is ticked: the chat channels for a
 * chat picked to talk from, the email inbox for mail and calendar work.
 */
function requiredModules(a: Answers): Map<string, string> {
  const required = new Map<string, string>();
  const chatChannel = typeof a._chatChannel === 'string' ? a._chatChannel : '';
  if (chatChannel && chatChannel !== 'none') required.set('channels', 'Chat channels');
  const useCases = (a._useCases as UseCaseId[] | undefined) ?? [];
  if ((useCases.includes('company') && yes(a, 'company.mail')) || (useCases.includes('product') && yes(a, 'product.calendar'))) required.set('inbox', 'Email inbox');
  // Voice chosen under Images & audio: its engines are set through the Voice module's routes.
  if (a._basicsOnly !== true && (str(a, 'media.voice') === 'local' || str(a, 'media.voice') === 'cloud')) required.set('voice', 'Voice and phone calls');
  return required;
}

/**
 * The modules this run turns on: what was picked in the review (the profile's
 * modules, ticked or unticked, plus any other), else what the use cases bring;
 * and always what the answers need.
 */
function wantedModules(a: Answers, s: OnboardingState): Map<string, string> {
  const picked = a[MODULES_PICKED];
  const required = requiredModules(a);
  if (!Array.isArray(picked)) return new Map([...broughtModules(a, s), ...required]);
  const titles = new Map((s.modules?.available ?? []).map((m) => [m.id, m.title]));
  for (const [id, title] of broughtModules(a, s)) if (!titles.has(id)) titles.set(id, title);
  return new Map([...picked.filter((id) => titles.has(id)).map((id): [string, string] => [id, titles.get(id) ?? id]), ...required]);
}

/** Modules that cannot be turned on yet, by id, with the reason (protection levels without a local model). */
function blockedModules(s: OnboardingState): Map<string, string> {
  return new Map((s.modules?.available ?? []).flatMap((m): Array<[string, string]> => m.blocked ? [[m.id, m.blocked]] : []));
}

/** Module `id` is on once the plan has run: on already, or turned on by its first step. */
function moduleOnAfter(a: Answers, s: OnboardingState, id: string): boolean {
  if (!s.modules) return true;
  return s.modules.enabled.includes(id) || (s.isAdmin && wantedModules(a, s).has(id) && !blockedModules(s).has(id));
}

/** A selected feature waits for the module step that owns its dependency. */
function moduleDependency(s: OnboardingState, id: string): string[] {
  if (!s.modules || s.modules.enabled.includes(id)) return [];
  return [s.isAdmin && !blockedModules(s).has(id) ? 'modules' : `modules:${id}`];
}

/**
 * The modules this run brings (docs/MODULES.md), switched on install-wide by
 * an admin. Only turned on, never off: a second run of the guide with fewer
 * use cases, or with a module unticked, leaves alone what is already on.
 */
function moduleSteps(plan: Plan, a: Answers, s: OnboardingState): void {
  // A server from before modules reports none: nothing to switch.
  const modules = s.modules;
  if (!modules) return;
  const wanted = wantedModules(a, s);
  if (wanted.size === 0) return;
  const blocked = blockedModules(s);
  const off = [...wanted].filter(([id]) => !modules.enabled.includes(id));
  for (const [id, title] of off) {
    const reason = blocked.get(id);
    if (reason || !s.isAdmin) plan.blocked(`modules:${id}`, `Turn on ${title}`, 'admin',
      `${reason ? `${reason} ` : ''}${s.isAdmin ? 'Resolve the prerequisite in Modules, then recheck.' : 'Ask your administrator to enable this module, then recheck.'}`,
      s.isAdmin ? { href: '/settings?tab=modules', label: 'Modules' } : undefined);
  }
  if (off.length === 0) {
    plan.done('modules', `Already on: ${[...wanted.values()].join(', ')}`);
    return;
  }
  const missing = off.filter(([id]) => s.isAdmin && !blocked.has(id));
  if (missing.length === 0) return;
  plan.api('modules', `Turn on ${missing.map(([, title]) => title).join(', ')}`, {
    method: 'POST', path: '/modules/enable', body: { ids: missing.map(([id]) => id) },
  }, { detail: 'For everyone on this install. Settings → Modules switches them off again; their data stays.' });
}

/** The answers as the plan reads them: with the use cases, and the chat picked when the chat section is asked. */
function planAnswers(useCases: readonly UseCaseId[], answers: Answers): Answers {
  const a: Answers = { ...answers, _useCases: [...useCases] };
  // A chat picked to talk from brings the chat channels (broughtModules).
  if (sectionsFor(useCases).some((s) => s.id === 'chat')) a._chatChannel = str(a, 'chat.channel');
  return a;
}

/** The modules the answers need: ticked in the guide's picker and not to be unticked. */
export function requiredModulesFor(useCases: readonly UseCaseId[], answers: Answers): string[] {
  return answers._basicsOnly === true ? [] : [...requiredModules(planAnswers(useCases, answers)).keys()];
}

/** The modules the guide's picker starts with for these use cases and answers. */
export function defaultModulesFor(useCases: readonly UseCaseId[], answers: Answers, state: OnboardingState): string[] {
  return answers._basicsOnly === true ? [] : defaultModules(planAnswers(useCases, answers), state);
}

/**
 * The plan for these use cases and answers, in the order it runs. Questions
 * of sections the use cases do not bring in are ignored, whatever their
 * saved answer.
 */
export function buildPlan(useCases: readonly UseCaseId[], answers: Answers, state: OnboardingState, opts: PlanOptions): PlanStep[] {
  const a = planAnswers(useCases, answers);
  const asked = new Set(sectionsFor(useCases, a._basicsOnly === true).map((s) => s.id));
  const plan = new Plan();
  // First: the later steps may use what a module brings.
  if (a._basicsOnly !== true) moduleSteps(plan, a, state);
  if (asked.has('models')) modelSteps(plan, a, state);
  if (asked.has('areas')) areaSteps(plan, a, state, opts);
  if (asked.has('chat')) chatSteps(plan, a, state);
  if (asked.has('media')) mediaSteps(plan, a, state);
  if (asked.has('dev')) devSteps(plan, a, state);
  if (asked.has('tools')) trackerSteps(plan, a, state);
  if (asked.has('company')) companySteps(plan, a, state);
  if (asked.has('product')) productSteps(plan, a, state);
  if (picked(a, 'research') && asked.has('research')) researchSteps(plan, a, state);
  plan.add({
    id: 'check:setup', kind: 'verify', title: 'Recheck the current setup',
    modules: a._basicsOnly === true ? [] : [...wantedModules(a, state)].map(([id, title]) => ({ id, title })),
    bindings: plan.bindings,
    documentSearch: state.isAdmin && ['keep', 'openai', 'ollama', 'local'].includes(str(a, 'models.embedding')),
    heartbeat: plan.has('setting:heartbeat.enabled'),
    tasksWrite: plan.has('perm:tasks/write'),
    messagingSend: plan.has('perm:messaging/send'),
    ollamaModels: plan.ollamaModels,
    modelConfigs: plan.modelConfigs,
    keptChatProbe: plan.keptChatProbe,
  });
  if (state.isAdmin && !state.setupComplete) {
    plan.api('setup-complete', 'Mark the setup as done', { method: 'POST', path: '/settings/setup-complete' }, { dependsOn: plan.list().filter((step) => step.kind !== 'api' || !step.optional).map((step) => step.id) });
  }
  return plan.list();
}
