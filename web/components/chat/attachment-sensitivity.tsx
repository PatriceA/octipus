'use client';

import Link from 'next/link';
import { useId } from 'react';
import type { ProtectionStatus } from '@/lib/modules';
import { lacksLocalModel, SENSITIVITY_EXAMPLES, sensitivityConsequence } from '../../../src/shared/attachment-sensitivity';
import { PROTECTION_LEVELS, PROTECTION_LEVEL_LABELS, type ProtectionLevel } from '../../../src/shared/protection';

/**
 * How sensitive the attached files are, asked while protection levels are on
 * (docs/PROTECTION-LEVELS.md). A level this install has no local model for
 * cannot be picked: the turn would be refused.
 */
export function AttachmentSensitivity({ level, onChange, status, disabled, linkModels = true }: {
  level: ProtectionLevel | '';
  onChange: (level: ProtectionLevel | '') => void;
  status: ProtectionStatus | undefined;
  disabled?: boolean;
  /** Off in the quick-ask panel, a window with no room for the Models page. */
  linkModels?: boolean;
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
          <option key={l} value={l} disabled={lacksLocalModel(l, status)}>
            {PROTECTION_LEVEL_LABELS[l]} ({SENSITIVITY_EXAMPLES[l]}){lacksLocalModel(l, status) ? ': needs a local model' : ''}
          </option>
        ))}
      </select>
      <p id={`${id}-help`} className="text-on-surface-variant">
        {level === '' ? 'Applies to all attached files. Choose by the most sensitive one.' : sensitivityConsequence(level, status)}
      </p>
      {missing !== null && (
        <p className="text-on-surface-variant">{missing}{linkModels && <> <Link href="/models" className="text-primary underline">Open Models</Link></>}</p>
      )}
    </div>
  );
}
