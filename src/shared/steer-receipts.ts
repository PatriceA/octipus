/**
 * Steering v2 (S7): the read receipts of steered messages, shared by the web
 * composer and the TUI. The server publishes a root's receipts as
 * `chat.steering` events (`docs/architecture/gateway.md`).
 */

/**
 * Matches the root's receipts (`chat.steering`) to this tab's steered
 * messages, oldest first. A CLI names the batch it took (`submitted` with
 * `id` and `count`) and later says it read that batch (`read` with `id`);
 * the built-in loop says how many it read (`read` with `count`). A receipt
 * can arrive before the delivery answer it belongs to: it waits for it.
 */
export class SteerReceipts {
  private unassigned: string[] = [];
  private batches = new Map<string, string[]>();
  /** Batches named before their messages were known: id → how many are missing. */
  private early: Array<{ id: string; missing: number; read: boolean }> = [];
  /** Reads by count before their messages were known. */
  private earlyReads = 0;

  /** A steered message (its `turnId`). Returns it if it is already read. */
  steered(turnId: string): string[] {
    if (this.earlyReads > 0) {
      this.earlyReads--;
      return [turnId];
    }
    const pending = this.early[0];
    if (pending) {
      const batch = this.batches.get(pending.id) ?? [];
      batch.push(turnId);
      this.batches.set(pending.id, batch);
      if (--pending.missing === 0) {
        this.early.shift();
        if (pending.read) {
          this.batches.delete(pending.id);
          return batch;
        }
      }
      return [];
    }
    this.unassigned.push(turnId);
    return [];
  }

  /** `submitted`: the next `count` steers are batch `id`. Returns the known ones (their `turnId`s). */
  submitted(id: string, count: number): string[] {
    const taken = this.unassigned.splice(0, count);
    this.batches.set(id, taken);
    if (taken.length < count) this.early.push({ id, missing: count - taken.length, read: false });
    return [...taken];
  }

  /** A CLI took the steer of `turnId` (its batch was submitted) and has not said it read it. */
  isHanded(turnId: string): boolean {
    for (const batch of this.batches.values()) if (batch.includes(turnId)) return true;
    return false;
  }

  /** `read`: the messages now read (their `turnId`s). */
  read(receipt: { id?: string; count?: number }): string[] {
    if (receipt.id !== undefined) {
      const early = this.early.find((entry) => entry.id === receipt.id);
      if (early) {
        early.read = true;
        const known = this.batches.get(receipt.id) ?? [];
        this.batches.set(receipt.id, []);
        return known;
      }
      const batch = this.batches.get(receipt.id);
      this.batches.delete(receipt.id);
      // A batch this tab never saw submitted (a CLI without `submitted`): the oldest one.
      return batch ?? this.unassigned.splice(0, 1);
    }
    const count = receipt.count ?? 1;
    const taken = this.unassigned.splice(0, count);
    this.earlyReads += count - taken.length;
    return taken;
  }

  /**
   * The steer of `turnId` was never read and went back to the queue (S8):
   * no receipt counts for it any more.
   */
  forget(turnId: string): void {
    this.unassigned = this.unassigned.filter((t) => t !== turnId);
    for (const [id, batch] of this.batches) {
      const at = batch.indexOf(turnId);
      if (at >= 0) batch.splice(at, 1);
      if (!batch.length && !this.early.some((entry) => entry.id === id)) this.batches.delete(id);
    }
  }

  /** Every message still waiting to be read; the tracker is empty after. */
  drain(): string[] {
    const out = [...this.unassigned, ...[...this.batches.values()].flat()];
    this.unassigned = [];
    this.batches.clear();
    this.early = [];
    this.earlyReads = 0;
    return out;
  }
}
