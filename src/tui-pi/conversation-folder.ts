/**
 * What a terminal client knows about its messages until the server took them,
 * and the project folder its conversation starts in.
 *
 * The server gives a conversation its folder with the message that begins it
 * and refuses a later message that names another one, so the folder goes out
 * only until the server shows that it took a message. `chat.send` has no
 * answer "created": the first event carrying the message's `turnId` that is
 * not a refusal says so. Until then the folder may go out again; the same one
 * twice is allowed. An `error` frame before that event, whatever its code
 * (rate limit, no access, a failed lookup …), means that nothing was stored.
 */
import type { AgentSessionEvent } from './gateway-adapter';

/** `Message`: what the client keeps to give a refused message back to its author. */
interface Sent<Message> { sessionId: string; path: string | undefined; message: Message; order: number }

/** A message the server did not take. */
export interface Refusal<Message> {
  sessionId: string;
  /** The server's reason. */
  reason: string;
  /** What the user can do, once the message is back with them. */
  next: string;
  message: Message;
  /** Its place among the messages sent: answers can arrive in any order. */
  order: number;
}

export class ConversationFolder<Message> {
  /** Conversations the server has, which keep their folder: null for none, undefined while it is not known here. */
  private readonly started = new Map<string, string | null | undefined>();
  /** Messages without an answer yet, by turn id. */
  private readonly sent = new Map<string, Sent<Message>>();
  private count = 0;
  /** The server does not let a conversation work in `path`. */
  private refused = false;

  /** `otherFolder`: how the user of this client chooses another folder. */
  constructor(private path: string | undefined, private readonly otherFolder: string) {}

  /** The folder a new conversation starts in; undefined for none. */
  private get current(): string | undefined { return this.refused ? undefined : this.path; }

  choose(path: string): void { this.path = path; this.refused = false; }

  /** The conversation exists already (resumed). */
  resume(sessionId: string): void { if (!this.started.has(sessionId)) this.started.set(sessionId, undefined); }

  /** The server does not know the conversation after all. */
  forget(sessionId: string): void { this.started.delete(sessionId); }

  /** What the server says the folder of a conversation is. */
  learn(sessionId: string, folder: string | null): void { this.started.set(sessionId, folder); }

  hasStarted(sessionId: string): boolean { return this.started.has(sessionId); }

  /** The folder this conversation works in or will start in: null for none, undefined while it is not known. */
  of(sessionId: string): string | null | undefined { return this.hasStarted(sessionId) ? this.started.get(sessionId) : this.current ?? null; }

  /** The folder to name in a message to this conversation. */
  forMessage(sessionId: string): string | undefined { return this.hasStarted(sessionId) ? undefined : this.current; }

  /** A message went out with what `forMessage` said; its place among the messages sent. */
  track(sessionId: string, turnId: string, message: Message): number {
    const order = ++this.count;
    this.sent.set(turnId, { sessionId, path: this.forMessage(sessionId), message, order });
    return order;
  }

  /** The user has this message back already. */
  drop(turnId: string): void { this.sent.delete(turnId); }

  /** Learn from a gateway event; a refusal when the server did not take a message. `open`: the conversation on screen. */
  handleEvent(event: AgentSessionEvent, open: string): Refusal<Message> | null {
    // What was on its way when the connection went gets no answer any more.
    if (event.kind === 'status' && event.status !== 'connected') this.sent.clear();
    if (event.kind !== 'sent' && event.kind !== 'message' && event.kind !== 'delivery' && event.kind !== 'chat.error' && event.kind !== 'error') return null;
    const sent = event.turnId === undefined ? undefined : this.sent.get(event.turnId);
    if (!sent || event.turnId === undefined) return null;
    this.sent.delete(event.turnId);
    const { sessionId, path, message, order } = sent;
    // These two end a turn, which the server had taken.
    if (event.kind !== 'error' || event.code === 'CHAT_ERROR' || event.code === 'CHAT_CANCELLED') {
      if ((event.kind !== 'delivery' || event.outcome !== 'refused') && !this.hasStarted(sessionId)) this.started.set(sessionId, path ?? null);
      return null;
    }
    const said = event.message.replace(`${event.code}: `, '');
    const refusal = (next: string): Refusal<Message> => ({ sessionId, message, order, next, reason: /[.!?]$/.test(said) ? said : `${said}.` });
    switch (event.code) {
      case 'PROJECT_CONFLICT':
        this.started.set(sessionId, undefined);
        return refusal('Send it again to go on in this conversation as it is.');
      case 'PROJECT_UNAVAILABLE':
        // Told about another conversation, the user has not decided anything for this one.
        if (sessionId === open && path === this.path) this.refused = true;
        return refusal(`Send it again to go on without a project folder, or ${this.otherFolder}.`);
      default:
        return refusal('Send it again to try once more.');
    }
  }
}
