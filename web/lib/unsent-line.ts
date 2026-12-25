/**
 * To-do lines that could not be added. A line goes back to the input it was
 * typed in, once that is empty, or to the next one when that input is gone
 * (its workspace went away, or the user left the page). Kept in memory, for
 * the account that typed it.
 */
export interface LineInput { here: boolean }

let lines: { text: string; owner: string; from: LineInput }[] = [];
const waiting = new Set<() => void>();
const offer = () => { for (const take of [...waiting]) take(); };

export function keepUnsentLine(text: string, owner: string, from: LineInput): void {
  lines.push({ text, owner, from });
  offer();
}

/** `input` is gone: what it was to get back is for the others. */
export function inputGone(input: LineInput): void {
  input.here = false;
  offer();
}

/** Hand `owner`'s next kept line to `give`, now or when there is one. Returns the way to stop. */
export function onUnsentLine(owner: string, input: LineInput, give: (text: string) => void): () => void {
  const stop = () => {
    clearTimeout(first);
    waiting.delete(take);
  };
  const take = () => {
    const line = lines.find((l) => l.owner === owner && (l.from === input || !l.from.here));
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
