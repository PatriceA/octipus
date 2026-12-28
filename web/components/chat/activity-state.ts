import type { ChatDeliveryMessage, GatewayEvent } from '../../../src/shared/gateway-protocol';
import type { SessionActivity } from './activity-strip';

const queueDetail = (ahead: number) => `${ahead} ahead of your new turn`;

export function deliveryActivity(previous: SessionActivity | undefined, message: ChatDeliveryMessage): SessionActivity | undefined {
  // A command is answered at once, next to whatever runs. A parked message
  // joins the starting turn, and one that turn refused later only changes its
  // own card: neither is a turn of its own to wait for.
  if (message.control || message.parked || message.unparked) return previous;
  if (message.outcome === 'refused') return { status: 'failed', detail: message.reason };
  if (message.outcome === 'queued' && (message.ahead ?? 0) > 0) {
    return { ...previous, status: 'queued', ahead: message.ahead, detail: queueDetail(message.ahead!), turnId: message.turnId };
  }
  // The turn ended just as it took the message: nothing is running to wait for.
  if (message.outcome === 'steered' && message.reason) return { status: 'stopped', detail: message.reason };
  if (message.outcome === 'steered' && previous?.status === 'queued') return previous;
  return { ...previous, status: 'working', detail: undefined, turnId: message.outcome === 'steered' ? previous?.turnId : message.turnId };
}

/** HTTP and socket success envelopes may still report that the turn failed. */
export function responseActivity(result: { outcome?: unknown; response?: unknown; notStarted?: unknown } | undefined): SessionActivity | undefined {
  if (result?.outcome === 'cancelled') return { status: 'stopped' };
  if (result?.outcome === 'failed' || result?.notStarted === true) {
    return { status: 'failed', detail: typeof result.response === 'string' ? result.response : undefined };
  }
  return undefined;
}

export function updateActivity(previous: SessionActivity | undefined, event: GatewayEvent): SessionActivity | undefined {
  const payload = (event.payload ?? {}) as Record<string, unknown>;
  switch (event.type) {
    case 'chat.response':
    case 'chat.error': {
      // A command's own answer (`/status`) ends no turn.
      if (payload.control === true) return previous;
      // A completion ahead of the latest queued turn moves it forward.
      // An acknowledgement carrying our turn ID is authoritative even if
      // some preceding events were missed.
      if (previous?.status === 'queued' && (!previous.turnId || previous.turnId !== payload.turnId)) {
        const ahead = (previous.ahead ?? 1) - 1;
        return ahead > 0
          ? { ...previous, ahead, detail: queueDetail(ahead), waits: undefined }
          : { status: 'working', turnId: previous.turnId };
      }
      if (previous?.turnId && typeof payload.turnId === 'string' && previous.turnId !== payload.turnId) return previous;
      if (event.type === 'chat.response') {
        return responseActivity(payload.response as Parameters<typeof responseActivity>[0]);
      }
      return payload.cancelled === true
        ? { status: 'stopped' }
        : { status: 'failed', detail: typeof payload.error === 'string' ? payload.error : undefined };
    }
    case 'session.stopped':
      return { status: 'stopped' };
    case 'agent.blocked': {
      if (typeof payload.agentId !== 'string' || typeof payload.reason !== 'string' || !payload.reason.trim()) return previous;
      const reason = payload.reason.trim();
      return { ...previous, waits: { ...previous?.waits, [payload.agentId]: reason[0].toUpperCase() + reason.slice(1) } };
    }
    case 'agent.action':
    case 'agent.iteration':
    case 'agent.completed':
    case 'chat.delta': {
      const agentId = payload.agentId ?? payload.workerId;
      const id = typeof agentId === 'string' ? agentId : '';
      const waits = previous?.waits;
      if (!waits || !Object.hasOwn(waits, id)) {
        return event.type === 'chat.delta' && previous?.status !== 'queued' && previous?.status !== 'working'
          ? { status: 'working' } : previous;
      }
      const next = { ...waits };
      delete next[id];
      return { ...previous, waits: next };
    }
    case 'rootAgent.status':
      return previous?.status === 'working' || previous?.status === 'queued'
        ? previous : { status: 'working' };
    default:
      return previous;
  }
}
