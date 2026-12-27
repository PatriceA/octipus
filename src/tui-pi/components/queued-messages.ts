/**
 * Messages typed while a turn runs, shown in the sticky rows above the
 * composer until they run. The server keeps most of them (`kept`, steering
 * v2 S7c): they run after the turn even when this terminal closes, and the
 * browser shows them too. The rest wait here (`items`): a message typed while
 * disconnected, or one with images, goes out when the turn ends.
 *
 * Each one can be taken back into the composer to edit or remove it before
 * it goes out: click its row, or the `app.queue.edit` key (the newest one).
 * The same rows carry a short hint ("Esc again clears the draft").
 */
import { type Component, displayLine, truncateToWidth, type TuiMouseEvent, type TuiMouseEventResult } from '@/tui-kit';
import { chalk, getPalette } from '../theme/defaults';

export interface QueuedMessage<Extra = unknown> {
  text: string;
  /** What else travels with the message (its image attachments). */
  extra: Extra;
}

/** A message the server keeps for this session, as a row. */
export interface KeptRow {
  text: string;
  /** It was running when the server restarted; it never runs again by itself. */
  interrupted?: boolean;
}

export class QueuedMessages<Extra = unknown> implements Component {
  private items: QueuedMessage<Extra>[] = [];
  /** The server's rows, drawn first: they run before what waits here. */
  kept: readonly KeptRow[] = [];
  private hint: string | null = null;
  private hintTimer: ReturnType<typeof setTimeout> | null = null;
  /** A queued row was clicked: its index counts the server's rows first. */
  onEdit?: (index: number) => void;
  /** The hint went away by itself; the screen should be redrawn. */
  onExpire?: () => void;
  /** The keys shown in the help row. */
  constructor(private readonly editKey: () => string = () => 'Alt+E') {}

  /** What waits here, not counting the server's rows. */
  get size(): number { return this.items.length; }
  /** Every row: the server's and the ones here. */
  get total(): number { return this.kept.length + this.items.length; }
  all(): readonly QueuedMessage<Extra>[] { return this.items; }
  push(item: QueuedMessage<Extra>): void { this.items.push(item); }
  /** Put a message back at the front (it could not be sent). */
  unshift(item: QueuedMessage<Extra>): void { this.items.unshift(item); }
  /** What the queue waits for, for its help row: the running turn, or the connection. */
  waitingFor: 'turn' | 'connection' = 'turn';
  /** The next message to send, removed from the queue. */
  shift(): QueuedMessage<Extra> | undefined { return this.items.shift(); }
  /** Remove and return one message (to edit it); the newest when no index is given. */
  take(index = this.items.length - 1): QueuedMessage<Extra> | undefined {
    if (index < 0 || index >= this.items.length) return undefined;
    return this.items.splice(index, 1)[0];
  }
  /** Remove and return every message, oldest first. */
  drain(): QueuedMessage<Extra>[] { const all = this.items; this.items = []; return all; }

  /** A one-line hint under the queue, gone after `ms` (or with the next hint). */
  setHint(text: string | null, ms = 1500): void {
    if (this.hintTimer) clearTimeout(this.hintTimer);
    this.hintTimer = null;
    this.hint = text;
    if (text === null) return;
    this.hintTimer = setTimeout(() => { this.hint = null; this.hintTimer = null; this.onExpire?.(); }, ms);
    this.hintTimer.unref?.();
  }
  getHint(): string | null { return this.hint; }
  /** A line that stays until it is taken away: what the composer is doing now. */
  notice: string | null = null;
  /** Steers of the running turn not read yet (S7b). */
  steerNote: string | null = null;
  dispose(): void { this.setHint(null); }

  render(width: number): string[] {
    const p = getPalette();
    const all = [...this.kept, ...this.items.map(item => ({ text: item.text, interrupted: false }))];
    const rows = all.map((item, index) => {
      const label = item.interrupted ? '⚠ not run (server restart) · ' : `⧗ queued ${index + 1} · `;
      return truncateToWidth(chalk.hex(item.interrupted ? p.warn : p.accent)(label) + chalk.hex(p.fg)(displayLine(item.text)), width, '…');
    });
    if (all.length) {
      rows.push(truncateToWidth(chalk.hex(p.dim)(this.waitingFor === 'connection'
        ? `  not connected: sent when the connection is back · ${this.editKey()} or click: edit or remove`
        : `  sent when the turn ends · ${this.editKey()} or click: edit or remove · Esc: stop the turn`), width, ''));
    }
    if (this.steerNote) rows.push(truncateToWidth(chalk.hex(p.dim)(this.steerNote), width, '…'));
    if (this.notice) rows.push(truncateToWidth(chalk.hex(p.accent)(this.notice), width, '…'));
    if (this.hint) rows.push(truncateToWidth(chalk.hex(p.warn)(this.hint), width, ''));
    return rows;
  }

  handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
    if (event.button !== 'left' || event.y >= this.kept.length + this.items.length) return undefined;
    if (event.type === 'click') { this.onEdit?.(event.y); return { handled: true }; }
    return event.type === 'press' || event.type === 'release' ? { handled: true } : undefined;
  }

  invalidate(): void {}
}
