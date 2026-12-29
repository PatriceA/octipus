import type { WorkspaceAccess } from '@/lib/workspace-context';
import { destinationForLocation, type Destination } from '../desktop/destinations';
import { helpTopics, type HelpTopic } from './topics';

export interface AvailableHelpTopic {
  topic: HelpTopic;
  links: readonly Destination[];
}

export function availableHelpTopics(entries: readonly Destination[], access: WorkspaceAccess): AvailableHelpTopic[] {
  const destinations = new Map(entries.map(entry => [entry.id, entry]));
  return helpTopics.flatMap(topic => {
    const [main, ...related] = topic.destinations;
    const primary = destinations.get(main);
    if (!primary || (topic.write && !access.canWrite)) return [];
    if (topic.owner && access.role !== null && access.role !== 'owner') return [];
    return [{ topic, links: [primary, ...related.flatMap(id => destinations.get(id) ?? [])] }];
  });
}

export function helpDestination(entries: readonly Destination[], href: string): Destination | undefined {
  const base = 'https://octipus.invalid';
  const url = new URL(href, base);
  if (url.origin !== base) return undefined;
  url.searchParams.delete('new');
  return destinationForLocation(entries, `${url.pathname.replace(/\/$/, '') || '/'}${url.search}`);
}

const questionWords = new Set(['a', 'an', 'are', 'can', 'could', 'do', 'does', 'for', 'how', 'i',
  'in', 'is', 'it', 'me', 'my', 'of', 'on', 'the', 'this', 'to', 'what', 'when', 'where', 'why', 'with']);

function words(value: string) {
  return value.toLowerCase().replace(/['’]s\b/g, '').match(/[\p{L}\p{N}]+/gu) ?? [];
}

function includesWord(words: readonly string[], query: string) {
  return words.some(word => word === query || (query.length >= 3 && word.startsWith(query))
    || (query.endsWith('s') && query.length >= 4 && word === query.slice(0, -1)));
}

/** Filter the permitted articles and prefer matches in their titles and keywords. */
export function searchHelpTopics(topics: readonly AvailableHelpTopic[], query: string): AvailableHelpTopic[] {
  const terms = [...new Set(words(query).filter(word => !questionWords.has(word)))];
  if (terms.length === 0) return [];

  return topics.flatMap(result => {
    const { topic, links } = result;
    const title = words(topic.title);
    const keywords = words(topic.keywords);
    const content = words([topic.summary, ...topic.steps, topic.example, topic.recovery,
      ...links.map(link => link.title)].join(' '));
    const matches = terms.map(term => includesWord(title, term) ? 4 : includesWord(keywords, term) ? 2 : includesWord(content, term) ? 1 : 0);
    return matches.includes(0) ? [] : [{ result, score: matches.reduce<number>((total, match) => total + match, 0) }];
  }).sort((a, b) => b.score - a.score).map(({ result }) => result);
}
