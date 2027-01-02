import { useNavigate } from 'react-router-dom';
import { useDestinationGroups } from '@/components/desktop/use-destinations';
import type { Destination } from '@/components/desktop/destinations';
import { useDesktopPanes } from '@/components/desktop/panes';
import { useOpenDestination } from '@/components/desktop/use-open-destination';
import { openHelpTopic } from '@/components/help/open-help-topic';

const shortcuts = new Map([
  ['models', '/models'], ['currently configured models', '/models'], ['models i have configured', '/models'],
  ['configured models', '/models'], ['available models', '/models'], ['model providers', '/models'],
  ['models and providers', '/models'], ['my models', '/settings?tab=my-models'], ['personal models', '/settings?tab=my-models'],
  ['vault', '/secrets'], ['project home', '/'], ['home', '/'], ['desktop', '/'],
  ['setup guide', '/onboarding'], ['getting started', '/onboarding'],
  ['modelle', '/models'], ['konfigurierten modelle', '/models'], ['einstellungen', '/settings'],
]);

function label(text: string) {
  return text.toLowerCase().replace(/&/g, ' and ').replace(/[·_-]/g, ' ').replace(/\s+/g, ' ').trim();
}

/** Resolve a whole navigation request, never a mention in a longer task.
 * Only a catalog entry can supply the destination, including for literal paths. */
function resolve(text: string, entries: Destination[]): Destination | undefined {
  if (text.length > 300 || /[\r\n]/.test(text)) return;
  const command = text.trim().replace(/\s+/g, ' ').replace(/[.!?]+$/, '')
    .replace(/^(?:please |bitte )/i, '').replace(/^(?:can|could|would) you (?:please )?/i, '');
  const match = /^(?:open|\/open|show(?: me)?|go to|take me to|navigate to|bring up|pull up|switch to|öffne|zeige? mir) (.+)$/i.exec(command);
  if (!match) return;
  const target = match[1].replace(/,? (?:please|bitte)$/i, '').replace(/^(?:the|die|den|das) /i, '');
  if (target.startsWith('/')) return entries.find(entry => entry.href === target);
  const name = label(target.replace(/ (?:page|window|screen|tab)$/i, ''));
  const subject = name.replace(/^(?:my|meine|meinen) /, '');
  const unique = (choices: Destination[]) => new Set(choices.map(entry => entry.href)).size === 1 ? choices[0] : undefined;
  const path = shortcuts.get(name) ?? shortcuts.get(subject);
  if (path) return entries.find(entry => entry.href === path);
  const named = entries.filter(entry => label(entry.title) === name || label(entry.title) === label(target));
  if (named.length) return unique(named);
  if (/[:/\\?#]/.test(target)) return;
  const direct = entries.filter(entry => label(entry.id.replace(/^\//, '')) === subject ||
    label(entry.title) === subject || label(entry.href.slice(1)) === subject);
  if (direct.length) return unique(direct);
  // Only complete words, so “show me how to use models” stays a question.
  if (subject.includes(' ') || subject.length < 3) return;
  return unique(entries.filter(entry => {
    const words = new Set(label(`${entry.title} ${entry.aliases ?? ''}`).split(' '));
    return words.has(subject);
  }));
}

/** Called only by the submitting Companion composer. No chat history, model
 * output, background event or remote URL can trigger a window change. */
export function useCompanionPage() {
  const { groups, available } = useDestinationGroups();
  const desktop = useDesktopPanes();
  const reveal = useOpenDestination();
  const navigate = useNavigate();
  return (text: string) => {
    const entries = groups.flatMap(group => group.entries).filter(entry => !entry.contextOnly);
    entries.push(...[
      { id: 'home', title: 'Home', href: '/' },
      { id: 'onboarding', title: 'Getting started', href: '/onboarding' },
      { id: 'help', title: 'Help', href: '#help' },
    ].filter(available));
    const page = resolve(text, entries);
    if (!page) return false;
    if (page.href === '#help') openHelpTopic('');
    else if (!reveal(page.href)) {
      if (desktop?.canOpen(page.href) && desktop.capacity > 1) desktop.open(page.href);
      else navigate(page.href);
    }
    return true;
  };
}
