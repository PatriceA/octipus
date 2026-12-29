import type { Destination } from './destinations';

const commonWords = new Set(['a', 'an', 'the', 'to', 'do', 'i', 'me', 'my', 'where', 'what', 'how', 'can', 'from', 'for', 'in']);

export function matches(entry: Destination, query: string) {
  const tokenize = (value: string) => value.toLowerCase().split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  const words = tokenize(`${entry.title} ${entry.aliases ?? ''}`);
  const queryWords = tokenize(query);
  const meaningful = queryWords.filter(word => !commonWords.has(word));
  // Match a literal term when the query consists of common words, e.g. “me”.
  const terms = meaningful.length ? meaningful : queryWords;
  return !!terms.length && terms.every(term => words.some(word => word.startsWith(term)));
}
