/**
 * The project folder a terminal client starts its conversation in.
 *
 * The server gives a conversation its folder with the message that begins it
 * and refuses a later message that names another one, so the folder goes out
 * only until the server shows that it took a message. `chat.send` has no
 * answer "created": the first event carrying the message's `turnId` that is
 * not a refusal says so. Until then the folder may go out again; the same one
 * twice is allowed.
 */
import type { AgentSessionEvent } from './gateway-adapter';

/** `Message`: what the client keeps to give a refused message back to its author. */
interface Sent<Message> { sessionId: string; path: string | undefined; message: Message }

export interface Refusal<Message> {
  sessionId: string;
  /** The server's reason and what the user can do. */
  text: string;
  message: Message;
}

export class ConversationFolder<Message> {
  /** Conversations the server has: they keep the folder they have. */
  private readonly started = new Set<string>();
  /** Messages without an answer yet, by turn id. */
  private readonly sent = new Map<string, Sent<Message>>();
  /** The server does not let a conversation work in `path`. */
  private refused = false;

  /** `otherFolder`: how the user of this client chooses another folder. */
  constructor(private path: string | undefined, private readonly otherFolder: string) {}

  /** The folder a new conversation starts in; undefined for none. */
  get current(): string | undefined { return this.refused ? undefined : this.path; }

  choose(path: string): void { this.path = path; this.refused = false; }

  /** The conversation exists already (resumed). */
  resume(sessionId: string): void { this.started.add(sessionId); }

  /** The server does not know the conversation after all. */
  forget(sessionId: string): void { this.started.delete(sessionId); }

  hasStarted(sessionId: string): boolean { return this.started.has(sessionId); }

  /** The folder to name in a message to this conversation. */
  forMessage(sessionId: string): string | undefined { return this.hasStarted(sessionId) ? undefined : this.current; }

  /** A message went out with what `forMessage` said. */
  track(sessionId: string, turnId: string, message: Message): void {
    this.sent.set(turnId, { sessionId, path: this.forMessage(sessionId), message });
  }

  /** Learn from a gateway event; a refusal when the server did not take the message because of its folder. */
  handleEvent(event: AgentSessionEvent): Refusal<Message> | null {
    // What was on its way when the connection went gets no answer any more.
    if (event.kind === 'status' && event.status !== 'connected') this.sent.clear();
    if (event.kind !== 'sent' && event.kind !== 'message' && event.kind !== 'delivery' && event.kind !== 'chat.error' && event.kind !== 'error') return null;
    const sent = event.turnId === undefined ? undefined : this.sent.get(event.turnId);
    if (!sent || event.turnId === undefined) return null;
    this.sent.delete(event.turnId);
    if (event.kind !== 'error') {
      if (event.kind !== 'delivery' || event.outcome !== 'refused') this.started.add(sent.sessionId);
      return null;
    }
    const refusal = (next: string): Refusal<Message> => ({
      sessionId: sent.sessionId,
      message: sent.message,
      text: `${event.message.replace(`${event.code}: `, '')} The message was not sent; it is back in the composer. ${next}`,
    });
    switch (event.code) {
      case 'PROJECT_CONFLICT':
        this.started.add(sent.sessionId);
        return refusal('Send it again to go on in this conversation as it is.');
      case 'PROJECT_UNAVAILABLE':
        if (sent.path === this.path) this.refused = true;
        return refusal(`Send it again to go on without a project folder, or ${this.otherFolder}.`);
      default:
        return null;
    }
  }
}
