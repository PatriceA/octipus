/**
 * What the sensitivity asked for attached files means (docs/PROTECTION-LEVELS.md),
 * in the words the web composer and the terminal app both use.
 */
import type { ProtectionStatus } from './modules';
import type { ProtectionLevel } from './protection';

export const SENSITIVITY_EXAMPLES: Readonly<Record<ProtectionLevel, string>> = {
  1: 'may be published',
  2: 'for the business, not personal',
  3: 'personal data',
  4: 'health, HR, legal, bank data',
};

/** Whether files at `level` would be refused: confidential and up needs a local model, and there is none. */
export const lacksLocalModel = (level: ProtectionLevel, status: ProtectionStatus | undefined): boolean =>
  level >= 3 && !!status?.missing;

/** What happens to files at `level`: who reads them and what leaves this install. */
export function sensitivityConsequence(level: ProtectionLevel, status: ProtectionStatus | undefined): string {
  const local = status?.localModel ?? 'a local model';
  if (level === 1) return 'Any model may read these files.';
  if (level === 2) return 'An external API model gets the text with names and other identifying details replaced; the answer shows the real ones. Images and CLI agents are not covered: they get the files as they are.';
  if (level === 3 && status?.externalConfidential) {
    return `${local} first replaces names and other identifying details, then your API model answers and the real ones are put back. Images stay on local models. If the chat runs on a CLI agent, ${local} answers instead.`;
  }
  return `${local} answers instead of an external model, for the rest of this conversation.`;
}
