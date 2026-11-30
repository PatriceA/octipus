/**
 * The global agent cap under concurrent spawns (parallel pipeline lanes): the
 * check and the slot it grants are one synchronous step, so N spawns racing
 * for one free slot cannot all pass; a lane's spawn never takes the last slot.
 */
import { afterEach, describe, expect, test, vi } from 'vitest';
import { getConfig } from '@/config';
import { isConcurrencyLimitError } from '@/core/errors/concurrency-limit';

const { AgentManager } = await import('./agent-manager');
type Options = Parameters<InstanceType<typeof AgentManager>['spawn']>[0];
const options = (extra: Partial<Options> = {}) => ({ sessionId: 's', userId: 'system', workspaceId: null, space: null, trigger: 'user', funding: 'own', ...extra }) as Options;

describe('agent slots', () => {
  const max = getConfig().agent.maxConcurrentAgents;
  afterEach(() => {
    getConfig().agent.maxConcurrentAgents = max;
    vi.restoreAllMocks();
  });

  test('two spawns racing for the last slot: one gets it, the other is refused', async () => {
    getConfig().agent.maxConcurrentAgents = 1;
    const mgr = new AgentManager();
    // Stands in for the long async part of a spawn (routing, skills, DB) between check and registration.
    vi.spyOn(mgr as unknown as { spawnReserved: () => Promise<unknown> }, 'spawnReserved')
      .mockImplementation(() => new Promise(resolve => setTimeout(() => resolve({}), 20)));
    const results = await Promise.allSettled([mgr.spawn(options()), mgr.spawn(options())]);
    expect(results.map(r => r.status).sort()).toEqual(['fulfilled', 'rejected']);
    expect(isConcurrencyLimitError((results.find(r => r.status === 'rejected') as PromiseRejectedResult).reason)).toBe(true);
  });

  test('a lane spawn keeps one slot for chat; a chat spawn may take it', async () => {
    getConfig().agent.maxConcurrentAgents = 2;
    const mgr = new AgentManager();
    vi.spyOn(mgr as unknown as { spawnReserved: () => Promise<unknown> }, 'spawnReserved').mockResolvedValue({});
    expect(mgr.freeLaneSlots()).toBe(1);
    await expect(mgr.spawn(options({ keepChatSlot: true }))).resolves.toEqual({});
    getConfig().agent.maxConcurrentAgents = 1;
    expect(mgr.freeLaneSlots()).toBe(0);
    await expect(mgr.spawn(options({ keepChatSlot: true }))).rejects.toThrow(/Maximum concurrent agents/);
    await expect(mgr.spawn(options())).resolves.toEqual({});
  });
});
