/**
 * To-do lines that could not be added. The next empty input takes one: the
 * one it was typed in, or a later one when that is gone (its workspace went
 * away, or the user left the page). Kept in memory, for the account that
 * typed it.
 */
let lines: { text: string; owner: string }[] = [];
const waiting = new Set<() => void>();

export function keepUnsentLine(text: string, owner: string): void {
  lines.push({ text, owner });
  for (const take of waiting) take();
}

/** Hand `owner`'s next kept line to `give`, now or when there is one. Returns the way to stop. */
export function onUnsentLine(owner: string, give: (text: string) => void): () => void {
  const stop = () => {
    clearTimeout(first);
    waiting.delete(take);
  };
  const take = () => {
    const line = lines.find((l) => l.owner === owner);
    if (!line) return;
    stop();
    lines = lines.filter((l) => l !== line);
    give(line.text);
  };
  waiting.add(take);
  const first = setTimeout(take, 0);
  return stop;
}

/** Signing out: nothing of the account stays. */
export const forgetUnsentLines = () => { lines = []; };
