/**
 * A to-do line that could not be added after its input was gone: the
 * workspace it was typed in went away, or the user left the page. The next
 * input takes it. Kept in memory only.
 */
let line = '';
const waiting = new Set<() => void>();

export function keepUnsentLine(text: string): void {
  line = text;
  for (const take of waiting) take();
}

/** Hand a kept line to `give`, now or when there is one. Returns the way to stop. */
export function onUnsentLine(give: (text: string) => void): () => void {
  const take = () => {
    if (!line) return;
    const text = line;
    line = '';
    give(text);
  };
  waiting.add(take);
  const first = setTimeout(take, 0);
  return () => {
    clearTimeout(first);
    waiting.delete(take);
  };
}

/** Signing out: the next person here must not see it. */
export const forgetUnsentLine = () => { line = ''; };
