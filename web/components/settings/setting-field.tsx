'use client';

import { useQueryClient } from '@tanstack/react-query';
import {
  CheckCircle,
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  RotateCcw,
  Save,
} from 'lucide-react';
import Link from 'next/link';
import { useCallback, useState } from 'react';
import { api } from '@/lib/api';

export interface EnumOption {
  value: string;
  label: string;
  description?: string;
}

export interface SettingConstraints {
  min?: number;
  max?: number;
  integer?: boolean;
  enumValues?: string[];
  /** Friendly label + help per enum value, for opaque enums (e.g. voice providers). */
  enumOptions?: EnumOption[];
}

export interface SettingItem {
  key: string;
  value: unknown;
  valueType: string;
  description: string;
  defaultValue: unknown;
  isSecret: boolean;
  category: string;
  /** Real boot-schema limits (from the API), so the UI can't claim invalid values are valid. */
  constraints?: SettingConstraints;
}

/** Human hint for a field's constraints, e.g. "Allowed: 1–25" or "Options: a, b". */
function constraintHint(c?: SettingConstraints): string | null {
  if (!c) return null;
  // enumOptions render their own labelled dropdown + per-option help, so the
  // flat "Options: a, b" hint would just be noise.
  if (c.enumOptions?.length) return null;
  if (c.enumValues?.length) return `Options: ${c.enumValues.join(', ')}`;
  if (c.min !== undefined && c.max !== undefined) return `Allowed: ${c.min}–${c.max}${c.integer ? ' (whole number)' : ''}`;
  if (c.min !== undefined) return `Minimum: ${c.min}`;
  if (c.max !== undefined) return `Maximum: ${c.max}`;
  return null;
}

/** Client-side range check mirroring the server's boot-schema validation. */
function validateConstraints(value: unknown, valueType: string, c?: SettingConstraints): string {
  if (!c) return '';
  if (c.enumValues?.length && typeof value === 'string' && value && !c.enumValues.includes(value)) {
    return `Must be one of: ${c.enumValues.join(', ')}`;
  }
  if (valueType === 'number' && typeof value === 'number' && Number.isFinite(value)) {
    if (c.min !== undefined && value < c.min) return `Must be ≥ ${c.min}`;
    if (c.max !== undefined && value > c.max) return `Must be ≤ ${c.max}`;
    if (c.integer && !Number.isInteger(value)) return 'Must be a whole number';
  }
  return '';
}

/** A JSON setting as text to edit; nothing set is an empty field. */
function jsonText(value: unknown): string {
  return value === null || value === undefined || value === '' ? '' : JSON.stringify(value, null, 2);
}

/** Hook for saving/resetting settings via API */
export function useSettingActions() {
  const queryClient = useQueryClient();
  const [saving, setSaving] = useState<string | null>(null);
  const [saved, setSaved] = useState<string | null>(null);
  const [error, setError] = useState('');

  const handleSave = useCallback(async (key: string, value: unknown) => {
    setSaving(key);
    setError('');
    try {
      // A refused value is answered with 200 and the reason.
      const { error: refused } = await api.put<{ error?: string }>(`/settings/${encodeURIComponent(key)}`, { value });
      if (refused) throw new Error(refused);
      setSaved(key);
      setTimeout(() => setSaved(null), 2000);
      queryClient.invalidateQueries({ queryKey: ['settings'] });
    } catch (err) {
      setError(`Failed to save ${key}: ${(err as Error).message}`);
    }
    setSaving(null);
  }, [queryClient]);

  const handleReset = useCallback(async (key: string) => {
    setSaving(key);
    setError('');
    try {
      const { error: refused } = await api.post<{ error?: string }>(`/settings/${encodeURIComponent(key)}/reset`);
      if (refused) throw new Error(refused);
      queryClient.invalidateQueries({ queryKey: ['settings'] });
    } catch (err) {
      setError(`Failed to reset ${key}: ${(err as Error).message}`);
    }
    setSaving(null);
  }, [queryClient]);

  return { saving, saved, error, handleSave, handleReset };
}

/** Renders a single setting field with appropriate input type */
export function SettingField({
  setting,
  value,
  onChange,
  onSave,
  onReset,
  isSaving,
  isSaved,
}: {
  setting: SettingItem;
  value: unknown;
  onChange: (value: unknown) => void;
  /** Saves `value` when given, else the field's current local value. */
  onSave: (value?: unknown) => void;
  onReset: () => void;
  isSaving: boolean;
  isSaved: boolean;
}) {
  const [showSecret, setShowSecret] = useState(false);
  // What is typed into a JSON field, as long as `value` is the one it was typed for.
  const [draft, setDraft] = useState<{ text: string; value: unknown; invalid: boolean } | null>(null);
  const typed = draft && Object.is(draft.value, value) ? draft : null;
  const shortKey = setting.key.startsWith('swarm.levelDefaults.')
    ? setting.key.slice('swarm.levelDefaults.'.length)
    : setting.key.split('.').pop() || setting.key;
  const hint = constraintHint(setting.constraints);
  const validationError = typed?.invalid
    ? 'Not valid JSON'
    : validateConstraints(value, setting.valueType, setting.constraints);

  const typeJson = (text: string) => {
    let next: unknown = null;
    try {
      if (text.trim()) next = JSON.parse(text);
    } catch {
      setDraft({ text, value, invalid: true });
      return;
    }
    setDraft({ text, value: next, invalid: false });
    onChange(next);
  };

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter' && !validationError) onSave();
  };

  const inputClasses = 'w-full bg-surface-container-high border border-outline-variant rounded-md py-3 px-4 text-on-surface text-sm focus:ring-1 focus:ring-primary';

  return (
    <div className="flex items-start gap-3 p-3 rounded-lg hover:bg-surface-container-high transition-colors">
      <div className="flex-1 min-w-0">
        <div className="flex items-center gap-2 mb-1">
          <label htmlFor={`setting-${setting.key}`} className="text-xs font-bold text-on-surface-variant uppercase">{shortKey}</label>
          {setting.isSecret && (
            <span className="px-1.5 py-0.5 text-[10px] rounded bg-amber-900/30 text-warning">
              secret
            </span>
          )}
        </div>
        <p className="text-xs text-on-surface-variant mb-2">
          {setting.description}
          {hint && <span className="ml-1.5 text-on-surface-variant/70">· {hint}</span>}
        </p>

        {setting.constraints?.enumOptions?.length ? (
          <>
            <select
              id={`setting-${setting.key}`}
              value={String(value ?? '')}
              onChange={(e) => onChange(e.target.value)}
              onKeyDown={handleKeyDown}
              className={inputClasses}
            >
              {setting.constraints.enumOptions.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
            {(() => {
              const desc = setting.constraints?.enumOptions?.find((o) => o.value === String(value ?? ''))?.description;
              return desc ? <p className="mt-1.5 text-xs text-on-surface-variant/70">{desc}</p> : null;
            })()}
          </>
        ) : setting.constraints?.enumValues?.length ? (
          <select
            id={`setting-${setting.key}`}
            value={String(value ?? '')}
            onChange={(e) => onChange(e.target.value)}
            onKeyDown={handleKeyDown}
            className={inputClasses}
          >
            {setting.constraints.enumValues.map((opt) => (
              <option key={opt} value={opt}>
                {opt}
              </option>
            ))}
          </select>
        ) : setting.valueType === 'boolean' ? (
          <button
            type="button"
            role="switch"
            aria-checked={!!value}
            aria-label={shortKey}
            // It flips once the server has taken the value.
            onClick={() => onSave(!value)}
            className={`relative inline-flex h-6 w-11 items-center rounded-full transition-colors ${
              value ? 'bg-primary' : 'bg-[#484847]'
            }`}
          >
            <span className={`inline-block h-4 w-4 transform rounded-full bg-on-surface transition-transform ${
              value ? 'translate-x-6' : 'translate-x-1'
            }`} />
          </button>
        ) : setting.isSecret ? (
          <div className="flex gap-2">
            <div className="relative flex-1">
              <input
                id={`setting-${setting.key}`}
                type={showSecret ? 'text' : 'password'}
                value={String(value || '')}
                onChange={(e) => onChange(e.target.value)}
                onKeyDown={handleKeyDown}
                placeholder={`Enter ${shortKey}...`}
                className={inputClasses}
              />
              <button
                onClick={() => setShowSecret(!showSecret)}
                className="absolute right-2 top-1/2 -translate-y-1/2 text-on-surface-variant hover:text-on-surface"
              >
                {showSecret ? <EyeOff className="w-3.5 h-3.5" /> : <Eye className="w-3.5 h-3.5" />}
              </button>
            </div>
          </div>
        ) : setting.valueType === 'number' ? (
          <input
            type="number"
            id={`setting-${setting.key}`}
            value={String(value ?? '')}
            min={setting.constraints?.min}
            max={setting.constraints?.max}
            step={setting.constraints?.integer ? 1 : undefined}
            onChange={(e) => onChange(Number(e.target.value))}
            onKeyDown={handleKeyDown}
            className={inputClasses}
          />
        ) : setting.valueType === 'string_array' ? (
          <input
            id={`setting-${setting.key}`}
            type="text"
            value={Array.isArray(value) ? (value as string[]).join(', ') : String(value || '')}
            onChange={(e) => onChange(e.target.value.split(',').map(s => s.trim()).filter(Boolean))}
            onKeyDown={handleKeyDown}
            placeholder="value1, value2, ..."
            className={inputClasses}
          />
        ) : setting.valueType === 'json' ? (
          <textarea
            id={`setting-${setting.key}`}
            value={typed?.text ?? jsonText(value)}
            onChange={(e) => typeJson(e.target.value)}
            rows={Math.min(12, (typed?.text ?? jsonText(value)).split('\n').length + 1)}
            spellCheck={false}
            className={`${inputClasses} font-mono`}
          />
        ) : (
          <input
            id={`setting-${setting.key}`}
            type="text"
            value={String(value || '')}
            onChange={(e) => onChange(e.target.value)}
            onKeyDown={handleKeyDown}
            className={inputClasses}
          />
        )}
        {validationError && (
          <p className="mt-1 text-xs text-error">{validationError}</p>
        )}
      </div>

      <div className="flex items-center gap-1 pt-7 shrink-0">
        {setting.valueType !== 'boolean' && (
          <button
            onClick={() => onSave()}
            disabled={isSaving || !!validationError}
            className="p-1.5 text-on-surface-variant hover:text-primary disabled:opacity-50"
            title="Save"
          >
            {isSaving ? (
              <Loader2 className="w-3.5 h-3.5 animate-spin" />
            ) : isSaved ? (
              <CheckCircle className="w-3.5 h-3.5 text-tertiary" />
            ) : (
              <Save className="w-3.5 h-3.5" />
            )}
          </button>
        )}
        <button
          onClick={() => { setDraft(null); onReset(); }}
          disabled={isSaving}
          className="p-1.5 text-on-surface-variant hover:text-warning disabled:opacity-50"
          title="Reset to default"
        >
          <RotateCcw className="w-3.5 h-3.5" />
        </button>
      </div>
    </div>
  );
}

/** Renders a group of settings with local value state */
export function SettingsGroup({
  settings,
  onSave,
  onReset,
  saving,
  saved,
}: {
  settings: SettingItem[];
  onSave: (key: string, value: unknown) => void;
  onReset: (key: string) => void;
  saving: string | null;
  saved: string | null;
}) {
  const seedValues = (items: SettingItem[]) => {
    const initial: Record<string, unknown> = {};
    for (const s of items) {
      initial[s.key] = s.value;
    }
    return initial;
  };
  const [localValues, setLocalValues] = useState<Record<string, unknown>>(() => seedValues(settings));
  // Take over what changed on the server; everything else typed here stays,
  // also when a save was refused. A secret is never kept.
  const [seededFrom, setSeededFrom] = useState(settings);
  if (settings !== seededFrom) {
    const before = seedValues(seededFrom);
    const changed = settings.filter(s => s.isSecret || !(s.key in before) || !Object.is(before[s.key], s.value));
    setSeededFrom(settings);
    if (changed.length > 0) setLocalValues(prev => ({ ...prev, ...seedValues(changed) }));
  }

  const getLocalValue = (key: string) => localValues[key] ?? '';
  const setLocalValue = (key: string, value: unknown) => {
    setLocalValues(prev => ({ ...prev, [key]: value }));
  };

  return (
    <div className="space-y-1">
      {settings.map((setting) => (
        <SettingField
          key={setting.key}
          setting={setting}
          value={getLocalValue(setting.key)}
          onChange={(val) => setLocalValue(setting.key, val)}
          onSave={(val) => onSave(setting.key, val === undefined ? localValues[setting.key] : val)}
          onReset={() => { setLocalValue(setting.key, setting.value); onReset(setting.key); }}
          isSaving={saving === setting.key}
          isSaved={saved === setting.key}
        />
      ))}
    </div>
  );
}

/** Banner that redirects secret management to the Secrets page */
export function SecretsRedirectBanner() {
  return (
    <Link
      href="/secrets"
      className="flex items-center gap-2 p-3 text-sm bg-warning-container border border-warning/30 rounded-lg hover:bg-warning-container/80 transition-colors"
    >
      <KeyRound className="w-4 h-4 text-warning shrink-0" />
      <span className="text-warning">
        API keys and secrets are managed in <span className="font-medium underline">Secrets & Credentials</span>
      </span>
    </Link>
  );
}
