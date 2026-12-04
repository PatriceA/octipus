/**
 * `OCTIPUS_CHANNELS=off` (./interface.ts): no outside chat adapter connects,
 * at boot or on reload, and the delivery retry loop never reads its table.
 * Webchat still runs. Discovery, config and the boot-time relays are mocked.
 */
import { afterEach, beforeEach, describe, expect, test, vi } from 'vitest';

const made = vi.hoisted(() => {
  const channel = (type: string) => ({
    type,
    interactive: true,
    isEnabled: () => true,
    connect: vi.fn(async () => {}),
    disconnect: vi.fn(async () => {}),
    isConnected: () => false,
    on: vi.fn(),
    removeAllListeners: vi.fn(),
  });
  return { telegram: channel('telegram'), email: channel('email'), webchat: channel('webchat'), getDb: vi.fn() };
});

vi.mock('./discovery', () => ({
  discoverChannels: async () => [made.telegram, made.email, made.webchat].map((channel) => ({ folder: channel.type, channel })),
}));
vi.mock('@/core/modules/registry', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/core/modules/registry')>()),
  isModuleOn: () => true,
}));
vi.mock('@/config', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/config')>()),
  getConfig: () => ({ media: {} }),
}));
vi.mock('@/security/permissions', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/security/permissions')>()),
  getPermissionManager: () => ({ onRequest: vi.fn(), onResolved: vi.fn() }),
}));
vi.mock('./approval-prompts', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./approval-prompts')>()),
  startApprovalPrompts: async () => {},
}));
vi.mock('./taken-task-notices', () => ({ startTakenTaskNotices: () => {} }));
vi.mock('./group-bridge', () => ({ startGroupBridgeRelay: () => {} }));
vi.mock('@/db/postgres', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/db/postgres')>()),
  getDb: made.getDb,
}));

const { initializeChannels, reinitializeChannel } = await import('./index');
const { startDeliveryQueue } = await import('./delivery-queue');
const { getUMI } = await import('./interface');

function reset(): void {
  for (const type of ['telegram', 'email', 'webchat'] as const) {
    if (getUMI().getChannel(type)) getUMI().unregister(type);
    made[type].connect.mockClear();
  }
  made.getDb.mockReset();
}

describe('OCTIPUS_CHANNELS switch', () => {
  beforeEach(reset);
  afterEach(() => {
    vi.unstubAllEnvs();
    reset();
  });

  test('off: boot connects webchat only', async () => {
    vi.stubEnv('OCTIPUS_CHANNELS', ' OFF ');
    await initializeChannels();
    expect(made.telegram.connect).not.toHaveBeenCalled();
    expect(made.email.connect).not.toHaveBeenCalled();
    expect(made.webchat.connect).toHaveBeenCalledOnce();
    expect(getUMI().getChannel('telegram')).toBeUndefined();
  });

  test('off: a settings reload connects no outside chat', async () => {
    vi.stubEnv('OCTIPUS_CHANNELS', 'off');
    await reinitializeChannel('telegram');
    await reinitializeChannel('email');
    expect(made.telegram.connect).not.toHaveBeenCalled();
    expect(made.email.connect).not.toHaveBeenCalled();
  });

  test('off: the delivery retry loop never touches the database', async () => {
    vi.stubEnv('OCTIPUS_CHANNELS', 'off');
    const stop = startDeliveryQueue(5);
    await new Promise((resolve) => setTimeout(resolve, 30));
    stop();
    expect(made.getDb).not.toHaveBeenCalled();
  });

  test('unset or any other value: outside chats connect as before', async () => {
    await reinitializeChannel('telegram');
    expect(made.telegram.connect).toHaveBeenCalledOnce();
    reset();
    vi.stubEnv('OCTIPUS_CHANNELS', 'on');
    await reinitializeChannel('email');
    expect(made.email.connect).toHaveBeenCalledOnce();
  });
});
