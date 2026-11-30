/**
 * Agent management tools — spawn, monitor, message, and stop agents.
 */

import type { McpServer } from '@modelcontextprotocol/sdk/server/mcp.js';
import { z } from 'zod';
import type { OctiClient } from '../client.js';
import { clientRequestIdSchema, retryKey, retryNotice } from './retry-key.js';

export function registerAgentTools(server: McpServer, client: OctiClient): void {
  server.tool(
    'octipus_get_agent_activity',
    'Read durable execution and provider-attempt history, including failed or collected children. UI agent prefixes must be unambiguous. Access remains scoped to the authenticated workspace and authorized sessions.',
    { session_id: z.string(), agent_id: z.string().optional(), dispatch_id: z.string().optional(),
      after_agent_id: z.string().optional(), after_event_id: z.number().int().min(0).optional(),
      include_events: z.boolean().optional(), limit: z.number().int().min(1).max(100).optional() },
    async ({ session_id, agent_id, dispatch_id, after_agent_id, after_event_id, include_events, limit }) => {
      try {
        const result = await client.getAgentActivity({ sessionId: session_id, agentId: agent_id, dispatchId: dispatch_id,
          afterAgentId: after_agent_id, afterEventId: after_event_id, includeEvents: include_events, limit });
        return { content: [{ type: 'text' as const, text: JSON.stringify(result) }] };
      } catch {
        return { isError: true, content: [{ type: 'text' as const, text: 'Agent history could not be retrieved. Check session/workspace authorization and diagnostic availability.' }] };
      }
    },
  );

  server.tool(
    'octipus_list_agents',
    'List all running agents with their status, model, and topic.',
    {},
    async () => {
      try {
        const agents = await client.listAgents();
        return {
          content: [
            {
              type: 'text' as const,
              text: agents.length > 0
                ? JSON.stringify(agents, null, 2)
                : 'No agents currently running.',
            },
          ],
        };
      } catch (error) {
        return {
          content: [{ type: 'text' as const, text: `Failed to list agents: ${(error as Error).message}` }],
          isError: true,
        };
      }
    },
  );

  server.tool(
    'octipus_spawn_agent',
    'Spawn a new agent to handle a task. The agent runs autonomously with access to tools (web search, filesystem, shell, etc.).',
    {
      message: z.string().describe('The task or question for the agent'),
      model: z.string().optional().describe('Model to use (e.g., "qwen3:14b", "gemma3:12b"). Uses default if not specified.'),
      topic: z.string().optional().describe('Topic hint for routing (e.g., "research", "coding", "review")'),
      clientRequestId: clientRequestIdSchema,
    },
    async ({ message, model, topic, clientRequestId }) => {
      const key = retryKey(clientRequestId);
      try {
        const agent = await client.spawnAgent(message, model, topic, key);
        return {
          content: [
            {
              type: 'text' as const,
              text: JSON.stringify({
                agentId: agent.id,
                sessionId: agent.sessionId,
                model: agent.model,
                topic: agent.topic,
                status: agent.status,
                message: `Agent spawned. Use octipus_get_agent_events with agentId "${agent.id}" to monitor progress.`,
              }, null, 2),
            },
          ],
        };
      } catch (error) {
        const notice = retryNotice(error, 'octipus_spawn_agent', key);
        if (notice) return { content: [{ type: 'text' as const, text: notice }], isError: true };
        return {
          content: [{ type: 'text' as const, text: `Failed to spawn agent: ${(error as Error).message}` }],
          isError: true,
        };
      }
    },
  );

  server.tool(
    'octipus_stop_agent',
    'Stop a running agent by its ID.',
    {
      agent_id: z.string().describe('The agent ID to stop'),
    },
    async ({ agent_id }) => {
      try {
        await client.stopAgent(agent_id);
        return {
          content: [{ type: 'text' as const, text: `Agent ${agent_id} stopped.` }],
        };
      } catch (error) {
        return {
          content: [{ type: 'text' as const, text: `Failed to stop agent: ${(error as Error).message}` }],
          isError: true,
        };
      }
    },
  );

  server.tool(
    'octipus_send_agent_message',
    'Send a task to an idle or completed agent. Returns an acceptance receipt while processing; inspect agent events for the outcome. A busy agent is reported as an error.',
    {
      agent_id: z.string().describe('The agent ID to message'),
      message: z.string().describe('Message to send'),
    },
    async ({ agent_id, message }) => {
      try {
        const result = await client.sendMessage(agent_id, message);
        return {
          content: [{ type: 'text' as const, text: 'response' in result
            ? result.response
            : `Message accepted for agent ${agent_id} (processing). Use octipus_get_agent_events with agent_id "${agent_id}" to inspect its progress and outcome.` }],
        };
      } catch (error) {
        return {
          content: [{ type: 'text' as const, text: `Failed to message agent: ${(error as Error).message}` }],
          isError: true,
        };
      }
    },
  );

  server.tool(
    'octipus_get_agent_events',
    'Get events from an agent (tool calls, thoughts, results). Use `after_seq` for incremental polling.',
    {
      agent_id: z.string().describe('The agent ID'),
      after_seq: z.number().optional().describe('Only return events after this sequence number (for polling)'),
    },
    async ({ agent_id, after_seq }) => {
      try {
        const events = await client.getAgentEvents(agent_id, after_seq);
        return {
          content: [
            {
              type: 'text' as const,
              text: events.length > 0
                ? JSON.stringify(events, null, 2)
                : 'No new events.',
            },
          ],
        };
      } catch (error) {
        return {
          content: [{ type: 'text' as const, text: `Failed to get events: ${(error as Error).message}` }],
          isError: true,
        };
      }
    },
  );
}
