import { describe, expect, test } from 'vitest';
import { type AgentSessionEvent, decodeGatewayEvent } from './gateway-adapter';

function single(events: AgentSessionEvent[]): AgentSessionEvent {
  expect(events.length).toBe(1);
  return events[0];
}

describe('decodeGatewayEvent', () => {
  test('durable progress is an intermediate assistant message, ephemeral status stays out of history', () => {
    expect(decodeGatewayEvent({ type: 'rootAgent.status', payload: { message: 'Found the cause.', messageId: 'm1' } }))
      .toEqual([{ kind: 'message', role: 'assistant', content: 'Found the cause.', messageId: 'm1', progress: true }]);
    expect(decodeGatewayEvent({ type: 'rootAgent.status', payload: { message: 'Connecting' } })).toEqual([]);
  });
  test('a line of the server is a system line, not progress of the assistant', () => {
    expect(decodeGatewayEvent({ type: 'rootAgent.status', payload: { message: 'The skill "x" is missing.', messageId: 'm2', role: 'system' } }))
      .toEqual([{ kind: 'message', role: 'system', content: 'The skill "x" is missing.', messageId: 'm2' }]);
  });
  test('permission.request → detail uses path when available', () => {
    const out = decodeGatewayEvent({
      type: 'permission.request',
      payload: { requestId: 'req-1', toolName: 'write_file', args: { path: '/tmp/x' } },
    });
    const event = single(out);
    expect(event.kind).toBe('permission');
    if (event.kind !== 'permission') return;
    expect(event.requestId).toBe('req-1');
    expect(event.toolName).toBe('write_file');
    expect(event.detail).toBe('write_file → /tmp/x');
  });

  test('permission.request → command truncates beyond 80 chars', () => {
    const long = 'a'.repeat(120);
    const event = single(decodeGatewayEvent({
      type: 'permission.request',
      payload: { toolName: 'bash', args: { command: long } },
    }));
    if (event.kind !== 'permission') throw new Error('expected permission');
    expect(event.detail.endsWith('...')).toBe(true);
    expect(event.detail.length).toBeLessThanOrEqual('bash → '.length + 80);
  });

  test('permission.request → falls back when no args', () => {
    const event = single(decodeGatewayEvent({ type: 'permission.request', payload: { toolName: 'foo' } }));
    if (event.kind !== 'permission') throw new Error('expected permission');
    expect(event.detail).toBe('foo');
  });

  test('agent.spawned → emits agent.start + system message', () => {
    const out = decodeGatewayEvent({
      type: 'agent.spawned',
      payload: { role: 'planner', model: 'claude-opus' },
    });
    expect(out.length).toBe(2);
    expect(out[0].kind).toBe('agent.start');
    expect(out[1].kind).toBe('message');
    if (out[0].kind !== 'agent.start' || out[1].kind !== 'message') return;
    expect(out[0].role).toBe('planner');
    expect(out[0].model).toBe('claude-opus');
    expect(out[1].content).toBe('Agent spawned: planner (claude-opus)');
  });

  test('agent.spawned → reads nested data when top-level missing', () => {
    const out = decodeGatewayEvent({
      type: 'agent.spawned',
      payload: { data: { role: 'worker', model: 'sonnet' } },
    });
    expect(out[0].kind).toBe('agent.start');
    if (out[0].kind === 'agent.start') {
      expect(out[0].role).toBe('worker');
      expect(out[0].model).toBe('sonnet');
    }
  });

  test('agent.completed → reads stats and emits agent.end + system message', () => {
    const out = decodeGatewayEvent({
      type: 'agent.completed',
      payload: { stats: { totalTokens: 1234, totalCostUsd: 0.05, durationMs: 800 } },
    });
    expect(out.length).toBe(2);
    expect(out[0].kind).toBe('agent.end');
    if (out[0].kind === 'agent.end') {
      expect(out[0].stats.tokens).toBe(1234);
      expect(out[0].stats.cost).toBeCloseTo(0.05);
      expect(out[0].stats.durationMs).toBe(800);
    }
  });

  test('agent.completed → handles snake_case keys', () => {
    const out = decodeGatewayEvent({
      type: 'agent.completed',
      payload: { data: { total_tokens: 7, total_cost_usd: 1.5 } },
    });
    if (out[0].kind === 'agent.end') {
      expect(out[0].stats.tokens).toBe(7);
      expect(out[0].stats.cost).toBe(1.5);
    }
  });

  test('agent.action → tool_call emits pending', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: { data: { type: 'tool_call', toolName: 'edit' } },
    });
    const event = single(out);
    if (event.kind !== 'tool') throw new Error('expected tool');
    expect(event.tool.state).toBe('pending');
    expect(event.tool.name).toBe('edit');
  });

  test('agent.action → cli_tool_result emits completed with preview', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: { data: { type: 'cli_tool_result', toolName: 'bash', output: 'first\nsecond' } },
    });
    const event = single(out);
    if (event.kind !== 'tool') throw new Error('expected tool');
    expect(event.tool.state).toBe('completed');
    expect(event.tool.preview).toBe('first');
  });

  test('agent.action → tool_result with error flag emits error state', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: { data: { type: 'tool_result', toolName: 'edit', isError: true } },
    });
    const event = single(out);
    if (event.kind !== 'tool') throw new Error('expected tool');
    expect(event.tool.state).toBe('error');
  });

  test('agent.action → tool_call_complete uses the rich title + structured result', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: {
        data: {
          type: 'tool_call_complete',
          name: 'filesystem__read_file',
          title: 'Read poem.md (3 lines)',
          status: 'ok',
          role: 'writing',
          durationMs: 200,
          result: { kind: 'text', text: 'roses are red\nviolets are blue' },
        },
      },
    });
    const toolEvent = out.find((e) => e.kind === 'tool');
    if (!toolEvent || toolEvent.kind !== 'tool') throw new Error('expected tool');
    expect(toolEvent.tool.state).toBe('completed');
    // Row identity is now the human title, not the raw tool name.
    expect(toolEvent.tool.name).toBe('Read poem.md (3 lines)');
    expect(toolEvent.tool.preview).toBe('roses are red');
    // The tool group shows the full text and the duration; no separate narration line repeats them.
    expect(toolEvent.tool).toMatchObject({ toolName: 'filesystem__read_file', title: 'Read poem.md (3 lines)', durationMs: 200, output: 'roses are red\nviolets are blue' });
    expect(out.filter((e) => e.kind === 'message')).toEqual([]);
  });

  test('calls and results carry the call id, the arguments and the full output', () => {
    const call = single(decodeGatewayEvent({ type: 'agent.action', payload: { data: { type: 'cli_tool_use', id: 'c1', toolName: 'Bash', args: { command: 'ls' } } } }));
    const result = single(decodeGatewayEvent({ type: 'agent.action', payload: { data: { type: 'cli_tool_result', id: 'c1', toolName: 'Bash', output: 'a\nb\nc' } } }));
    if (call.kind !== 'tool' || result.kind !== 'tool') throw new Error('expected tool events');
    expect(call.tool).toMatchObject({ state: 'pending', callId: 'c1', args: { command: 'ls' } });
    expect(result.tool).toMatchObject({ state: 'completed', callId: 'c1', output: 'a\nb\nc', preview: 'a' });
    const edit = single(decodeGatewayEvent({ type: 'agent.action', payload: { data: {
      type: 'tool_call_complete', toolCallId: 't9', name: 'edit_file', status: 'ok', durationMs: 40,
      title: 'Edited a.ts (+1 −1)', input: { kind: 'path', value: 'a.ts' }, result: { kind: 'diff', patch: '-old\n+new', added: 1, removed: 1 },
    } } }));
    if (edit.kind !== 'tool') throw new Error('expected tool');
    expect(edit.tool).toMatchObject({ callId: 't9', toolName: 'edit_file', diff: '-old\n+new', input: 'a.ts', durationMs: 40 });
  });

  test('agent.action → tool_call_complete falls back to name + resultPreview (old server)', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: {
        data: { type: 'tool_call_complete', name: 'read_file', status: 'ok', resultPreview: 'legacy preview' },
      },
    });
    const toolEvent = out.find((e) => e.kind === 'tool');
    if (!toolEvent || toolEvent.kind !== 'tool') throw new Error('expected tool');
    expect(toolEvent.tool.name).toBe('read_file');
    expect(toolEvent.tool.preview).toBe('legacy preview');
  });

  test('agent.action → propagates mcpServer badge when present', () => {
    const out = decodeGatewayEvent({
      type: 'agent.action',
      payload: { data: { type: 'tool_call', toolName: 'search', mcpServer: 'serpapi' } },
    });
    const event = single(out);
    if (event.kind !== 'tool') throw new Error('expected tool');
    expect(event.tool.mcpServer).toBe('serpapi');
  });

  test('chat.response is decoded after session filtering', () => {
    const out = decodeGatewayEvent({ type: 'chat.response', payload: { response: 'hi' } });
    expect(out).toEqual([{ kind: 'message', role: 'assistant', content: 'hi' }]);
    // The send's turn id, echoed by message-handler.ts, rides along.
    expect(decodeGatewayEvent({ type: 'chat.response', payload: { response: { response: 'hi', outcome: 'success' }, turnId: 't-1' } }))
      .toEqual([{ kind: 'message', role: 'assistant', content: 'hi', turnId: 't-1' }]);
    expect(decodeGatewayEvent({ type: 'chat.error', payload: { error: 'boom', cancelled: true, turnId: 't-1' } }))
      .toEqual([{ kind: 'chat.error', message: 'boom', cancelled: true, turnId: 't-1' }]);
    expect(decodeGatewayEvent({ type: 'agent.stopped', payload: { agentId: 'root-1', stoppedBy: 'u', root: true } }))
      .toEqual([{ kind: 'agent.stopped', agentId: 'root-1', root: true }]);
  });

  test('unknown event type produces no events', () => {
    const out = decodeGatewayEvent({ type: 'mystery', payload: { foo: 1 } });
    expect(out.length).toBe(0);
  });
});

describe('agent.blocked — a quiet worker says what it waits on', () => {
  test('renders the reason and how long it has been waiting', () => {
    const event = single(decodeGatewayEvent({
      type: 'agent.blocked',
      payload: { agentId: 'a1', reason: 'waiting on model ornith:35b', blockedForMs: 42_000 },
    }));
    expect(event.kind).toBe('message');
    if (event.kind !== 'message') return;
    expect(event.role).toBe('system');
    expect(event.content).toBe('Waiting: waiting on model ornith:35b (42.0s)');
  });

  test('a missing duration still renders the reason', () => {
    const event = single(decodeGatewayEvent({
      type: 'agent.blocked',
      payload: { agentId: 'a1', reason: 'awaiting child result' },
    }));
    if (event.kind !== 'message') throw new Error('expected message');
    expect(event.content).toBe('Waiting: awaiting child result');
  });

  test('no reason means nothing to say — emit nothing rather than "Waiting: undefined"', () => {
    expect(decodeGatewayEvent({ type: 'agent.blocked', payload: { agentId: 'a1' } })).toEqual([]);
  });

  test('session.stats → authoritative totals + context fill', () => {
    const event = single(decodeGatewayEvent({
      type: 'session.stats',
      payload: {
        totalTokens: 84_200, totalCostUsd: 0.31, requestCount: 12,
        contextTokens: 41_000, contextWindow: 100_000,
      },
    }));
    expect(event.kind).toBe('session.stats');
    if (event.kind !== 'session.stats') return;
    expect(event.stats).toEqual({
      tokens: 84_200, cost: 0.31, requests: 12,
      contextTokens: 41_000, contextWindow: 100_000,
    });
  });

  test('session.stats → context fields stay undefined before any turn ran', () => {
    const event = single(decodeGatewayEvent({
      type: 'session.stats',
      payload: { totalTokens: 0, totalCostUsd: 0, requestCount: 0 },
    }));
    if (event.kind !== 'session.stats') throw new Error('wrong kind');
    expect(event.stats.contextTokens).toBeUndefined();
    expect(event.stats.contextWindow).toBeUndefined();
  });

  test('a tool call carries the agent that ran it, so a subagent can be folded away', () => {
    const events = decodeGatewayEvent({
      type: 'agent.action',
      payload: { agentId: 'child-7', type: 'tool_call', toolName: 'websearch', args: { query: 'x' } },
    });
    const tool = events.find((e) => e.kind === 'tool');
    expect(tool).toBeDefined();
    if (tool?.kind !== 'tool') throw new Error('wrong kind');
    expect(tool.agentId).toBe('child-7');
    expect(tool.tool.name).toBe('websearch');
  });

  test('a swarm spawn is flagged as a subagent; the root spawn is not', () => {
    const child = decodeGatewayEvent({
      type: 'swarm.node_spawned',
      payload: { kind: 'agent', nodeId: 'child-7', role: 'research', model: 'ornith:35b' },
    }).find((e) => e.kind === 'agent.start');
    if (child?.kind !== 'agent.start') throw new Error('wrong kind');
    expect(child.subagent).toBe(true);
    expect(child.nodeId).toBe('child-7');

    const root = decodeGatewayEvent({
      type: 'agent.spawned',
      payload: { agentId: 'root-1', role: 'general', root: true },
    }).find((e) => e.kind === 'agent.start');
    if (root?.kind !== 'agent.start') throw new Error('wrong kind');
    expect(root.subagent).toBeUndefined();
    expect(root.root).toBe(true);
  });

  // The shapes root-runner.ts and worker-spawner.ts emit (`worker_spawned` /
  // `worker_completed`): a worker is `workerId`, never `agentId`, and only the
  // root says `root: true`.
  test('a worker spawned and completed decodes with its workerId and as no root', () => {
    const start = decodeGatewayEvent({ type: 'agent.spawned', payload: { workerId: 'w-1', role: 'research', model: 'm', parentAgentId: 'root-1' } })[0];
    expect(start).toMatchObject({ kind: 'agent.start', nodeId: 'w-1', root: false, subagent: true });
    const end = decodeGatewayEvent({ type: 'agent.completed', payload: { workerId: 'w-1', role: 'research', result: 'r', iterations: 3, durationMs: 4000, totalTokens: 1500 } })[0];
    expect(end).toMatchObject({ kind: 'agent.end', nodeId: 'w-1', root: false, stats: { tokens: 1500, durationMs: 4000, iterations: 3 } });
  });

  test('the root completed decodes as the root, by the workerId it carries', () => {
    const end = decodeGatewayEvent({ type: 'agent.completed', payload: { workerId: 'root-1', role: 'general', root: true, result: '', totalTokens: 900, iterations: 2 } })[0];
    expect(end).toMatchObject({ kind: 'agent.end', nodeId: 'root-1', root: true, stats: { tokens: 900 } });
  });

  test.each(['root', 'rootAgent'])('does not announce a %s swarm node as a delegated agent', (kind) => {
    for (const type of ['swarm.node_spawned', 'swarm.node_completed']) {
      expect(decodeGatewayEvent({
        type,
        payload: { kind, depth: 0, nodeId: 'root-1', role: 'general', model: 'sample-model', usedTokens: 100 },
      })).toEqual([]);
    }
  });
});

describe('decodeGatewayEvent — steering acknowledgement', () => {
  test.each(['approved', 'denied', 'expired'])('decodes a permission resolved as %s', status => {
    expect(decodeGatewayEvent({ type: 'permission.resolved', payload: { requestId: 'request-1', status } })).toEqual([
      { kind: 'permission.resolved', requestId: 'request-1', status },
    ]);
  });
  test('ignores an invalid permission resolution', () => {
    expect(decodeGatewayEvent({ type: 'permission.resolved', payload: { requestId: 'request-1', status: 'pending' } })).toEqual([]);
    expect(decodeGatewayEvent({ type: 'permission.resolved', payload: { status: 'approved' } })).toEqual([]);
  });
  test('an injected chat.message says the running turn was steered', () => {
    const out = decodeGatewayEvent({ type: 'chat.message', payload: { role: 'user', content: 'also X', injected: true } });
    expect(out).toEqual([{ kind: 'message', role: 'system', content: 'Steering the running turn with your message.' }]);
  });
  test('a steer from another sender shows its text (S9)', () => {
    const out = decodeGatewayEvent({ type: 'chat.message', payload: { role: 'user', content: 'use the other file', injected: true, from: 'telegram', messageId: 'm7' } });
    expect(out).toEqual([
      { kind: 'message', role: 'user', content: 'use the other file', messageId: 'm7' },
      { kind: 'message', role: 'system', content: 'Steering the running turn with your message from telegram.' },
    ]);
  });
  test('a promoted chat.message answers its own sender that it steered', () => {
    const out = decodeGatewayEvent({ type: 'chat.message', payload: { role: 'user', content: 'use staging', injected: true, promoted: true, turnId: 't-3' } });
    expect(out[0]).toEqual({ kind: 'delivery', outcome: 'steered', turnId: 't-3' });
    expect(out.at(-1)).toEqual({ kind: 'message', role: 'system', content: 'Steering the running turn with your message.' });
  });

  test('an ordinary chat.message echo is ignored (the TUI already shows the user line)', () => {
    expect(decodeGatewayEvent({ type: 'chat.message', payload: { role: 'user', content: 'hi' } })).toEqual([]);
  });
});

describe('decodeGatewayEvent — streamed reply', () => {
  test('chat.delta becomes a delta event with its iteration', () => {
    expect(decodeGatewayEvent({ type: 'chat.delta', payload: { agentId: 'a', delta: 'Hel', iteration: 2 } }))
      .toEqual([{ kind: 'delta', delta: 'Hel', iteration: 2 }]);
  });
  test('an empty delta is dropped', () => {
    expect(decodeGatewayEvent({ type: 'chat.delta', payload: { delta: '' } })).toEqual([]);
  });
});
