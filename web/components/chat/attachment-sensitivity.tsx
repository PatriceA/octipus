'use client';

import Link from 'next/link';
import { useId } from 'react';
import type { ProtectionStatus } from '@/lib/modules';
import { PROTECTION_LEVELS, PROTECTION_LEVEL_LABELS, type ProtectionLevel } from '../../../src/shared/protection';

const EXAMPLES: Readonly<Record<ProtectionLevel, string>> = {
  1: 'may be published',
  2: 'for the business, not personal',
  3: 'personal data',
  4: 'health, HR, legal, bank data',
};

/** Confidential and up: only a local model may read it as it is. */
const needsLocal = (level: ProtectionLevel) => level >= 3;

/** What happens to files at `level`: who reads them and what leaves this install. */
function consequence(level: ProtectionLevel, status: ProtectionStatus | undefined): string {
  const local = status?.localModel ?? 'a local model';
  if (level === 1) return 'Any model may read these files.';
  if (level === 2) return 'An external API model gets the text with names and other identifying details replaced; the answer shows the real ones. Images and CLI agents are not covered: they get the files as they are.';
  if (level === 3 && status?.externalConfidential) {
    return `${local} first replaces names and other identifying details, then your API model answers and the real ones are put back. Images stay on local models. If the chat runs on a CLI agent, ${local} answers instead.`;
  }
  return `${local} answers instead of an external model, for the rest of this conversation.`;
}

/**
 * How sensitive the attached files are, asked while protection levels are on
 * (docs/PROTECTION-LEVELS.md). A level this install has no local model for
 * cannot be picked: the turn would be refused.
 */
export function AttachmentSensitivity({ level, onChange, status, disabled }: {
  level: ProtectionLevel | '';
  onChange: (level: ProtectionLevel | '') => void;
  status: ProtectionStatus | undefined;
  disabled?: boolean;
}) {
  const id = useId();
  const missing = status?.missing ?? null;
  return (
    <div className="mb-3 space-y-1 text-xs">
      <label htmlFor={id} className="block font-medium text-on-surface">Attachment sensitivity</label>
      <select id={id} value={level} aria-describedby={`${id}-help`}
        onChange={event => onChange(PROTECTION_LEVELS.find(l => String(l) === event.target.value) ?? '')}
        disabled={disabled} className="w-full rounded-lg border border-outline-variant/40 bg-surface-container-high px-3 py-2 text-on-surface">
        <option value="">Choose sensitivity before sending</option>
        {PROTECTION_LEVELS.map(l => (
          <option key={l} value={l} disabled={missing !== null && needsLocal(l)}>
            {PROTECTION_LEVEL_LABELS[l]} ({EXAMPLES[l]}){missing !== null && needsLocal(l) ? ': needs a local model' : ''}
          </option>
        ))}
      </select>
      <p id={`${id}-help`} className="text-on-surface-variant">
        {level === '' ? 'Applies to all attached files. Choose by the most sensitive one.' : consequence(level, status)}
      </p>
      {missing !== null && (
        <p className="text-on-surface-variant">{missing} <Link href="/models" className="text-primary underline">Open Models</Link></p>
      )}
    </div>
  );
}
