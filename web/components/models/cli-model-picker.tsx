import { useState } from 'react';
import type { CliModelOption } from '../../../src/shared/cli-capabilities';

/** The same catalog picker for global CLI settings and session overrides. */
export function CliModelPicker({
  value, onChange, models, label,
  defaultLabel = 'Use vendor default', disabled = false, commitCustomOnBlur = false, className, searchable = false, onOpen, provider,
}: {
  value: string;
  onChange: (value: string) => void;
  models: readonly CliModelOption[];
  label: string;
  defaultLabel?: string;
  disabled?: boolean;
  commitCustomOnBlur?: boolean;
  className?: string;
  searchable?: boolean;
  onOpen?: () => void;
  provider?: string;
}) {
  const [search, setSearch] = useState('');
  const [custom, setCustom] = useState<string | null>(null);
  const options = Array.from(new Map(models.map(model => [model.id, model])).values());
  const missing = value && !options.some(model => model.id === value);
  const query = search.trim().toLowerCase();
  const shown = query ? options.filter(model =>
    model.id === value || `${model.label} ${model.id} ${model.tier ?? ''} ${provider ?? ''}`.toLowerCase().includes(query)
  ) : options;
  return (
    <div className="space-y-1">
      {searchable && <input type="search" aria-label={`Filter available models${provider ? ` · ${provider}` : ''}`} placeholder="Search models by name or provider"
        className={className} value={search} disabled={disabled}
        onFocus={onOpen} onChange={event => setSearch(event.target.value)}
        onKeyDown={event => { if (event.key === 'Enter') event.preventDefault(); }} />}
      <select
        aria-label={label}
        value={custom !== null ? '__custom__' : value}
        disabled={disabled}
        className={className}
        onFocus={onOpen}
        onChange={event => {
          if (event.target.value === '__custom__') setCustom(value);
          else {
            setCustom(null);
            onChange(event.target.value);
          }
        }}
      >
        <option value="">{defaultLabel}</option>
        {missing && <option value={value}>{value} · current selection (not in catalog)</option>}
        {shown.map(model => (
          <option key={model.id} value={model.id}>
            {model.label}{model.tier ? ` · ${model.tier}` : ''}
          </option>
        ))}
        <option value="__custom__">Enter a custom model ID…</option>
      </select>
      {custom !== null && (
        <input
          aria-label={`Custom ${label}`}
          value={custom}
          disabled={disabled}
          maxLength={200}
          onChange={event => {
            setCustom(event.target.value);
            if (!commitCustomOnBlur) onChange(event.target.value);
          }}
          onBlur={event => {
            if (commitCustomOnBlur && event.target.value !== value) onChange(event.target.value);
          }}
          placeholder="Exact model ID"
          className={className}
        />
      )}
    </div>
  );
}
