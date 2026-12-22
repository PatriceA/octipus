'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Pencil, RotateCcw, Wallet, X } from 'lucide-react';
import { useState } from 'react';
import { api } from '@/lib/api';
import { Portal } from '@/components/ui/portal';
import { SpendBudgetsSection } from './spend-budgets-section';

/**
 * Admin: per-user quotas — Phase 3c-1.
 *
 * Reads /api/admin/quotas (one row per user with effective limits +
 * current usage), shows a table, opens a per-user editor on click.
 *
 * The editor accepts:
 *   - blank → no change
 *   - a positive integer → set as override
 *   - clicking "Reset" → clear that override (revert to global default)
 *
 * No enforcement is in place yet — Phase 3c-2 wires the gates at the
 * agent worker / rate-limiter / API request layers. This screen ships
 * the visibility + management UI so operators can act before the
 * enforcement code lands.
 */

type Effective = {
  maxConcurrentAgents: number;
  maxTokensPerDay: number;
  maxApiCallsPerMinute: number;
  overrides: {
    maxConcurrentAgents: boolean;
    maxTokensPerDay: boolean;
    maxApiCallsPerMinute: boolean;
  };
};

type Usage = {
  concurrentAgents: number;
  tokensToday: number;
  apiCallsLastMinute: number;
};

interface QuotaRow {
  userId: string;
  username: string;
  isAdmin: boolean;
  isActive: boolean;
  quota: Effective;
  usage: Usage;
}

function fmt(n: number): string {
  if (n >= Number.MAX_SAFE_INTEGER) return '∞';
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(1)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}k`;
  return String(n);
}

function pct(current: number, max: number): number {
  if (max <= 0 || max === Number.MAX_SAFE_INTEGER) return 0;
  return Math.min(100, Math.round((current / max) * 100));
}

function MeterCell({ current, max, ovrd }: { current: number; max: number; ovrd: boolean }) {
  const p = pct(current, max);
  const tone = p >= 90 ? 'bg-error' : p >= 70 ? 'bg-warning' : 'bg-primary';
  return (
    <div className="space-y-1">
      <div className="text-xs text-on-surface-variant tabular-nums">
        <span className="text-on-surface">{fmt(current)}</span>
        <span className="mx-1">/</span>
        <span>{fmt(max)}</span>
        {ovrd && <span className="ml-1 text-primary" title="Per-user override">*</span>}
      </div>
      <div className="h-1 w-full bg-surface-container-high rounded">
        <div className={`h-1 rounded ${tone}`} style={{ width: `${p}%` }} />
      </div>
    </div>
  );
}

export default function AdminQuotasPage() {
  const queryClient = useQueryClient();
  const [editing, setEditing] = useState<QuotaRow | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [budgetUserId, setBudgetUserId] = useState<string | null>(null);

  const { data, isLoading } = useQuery({
    queryKey: ['admin', 'quotas'],
    queryFn: () => api.get<{ quotas: QuotaRow[] }>('/admin/quotas'),
    refetchInterval: 10_000, // usage figures move; refresh periodically
  });

  const patchMutation = useMutation({
    mutationFn: ({ userId, body }: { userId: string; body: Record<string, unknown> }) =>
      api.patch(`/admin/quotas/${userId}`, body),
    onSuccess: () => {
      setEditing(null);
      queryClient.invalidateQueries({ queryKey: ['admin', 'quotas'] });
    },
    onError: (err: Error) => setError(err.message),
  });

  const resetAllMutation = useMutation({
    mutationFn: (userId: string) => api.delete(`/admin/quotas/${userId}`),
    onSuccess: () => queryClient.invalidateQueries({ queryKey: ['admin', 'quotas'] }),
  });

  const rows = data?.quotas ?? [];

  return (
    <div className="admin-section space-y-4">
      <div className="admin-heading">
        <h2 className="section-label">Quotas & budgets</h2>
        <span className="text-xs text-on-surface-variant">
          * indicates an override
        </span>
      </div>

      {error && (
        <div className="p-2 bg-error-container/40 border border-error/60 rounded-xs text-sm text-error">! {error}</div>
      )}

      <div className="admin-table-frame term-frame">
        <table role="table" aria-label="Quotas" className="admin-table text-sm">
          <thead role="rowgroup" className="text-xs uppercase text-on-surface-variant">
            <tr role="row" className="border-b border-outline-variant/10">
              <th className="text-left px-4 py-2 font-medium">User</th>
              <th className="text-left px-4 py-2 font-medium">Concurrent agents</th>
              <th className="text-left px-4 py-2 font-medium">Tokens today</th>
              <th className="text-left px-4 py-2 font-medium">API calls/min</th>
              <th className="text-right px-4 py-2 font-medium">Actions</th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {isLoading && (
              <tr role="row"><td role="cell" colSpan={5} className="px-4 py-3 text-on-surface-variant">Loading…</td></tr>
            )}
            {!isLoading && rows.map((r) => (
              <tr role="row" key={r.userId} className="border-b border-outline-variant/5 last:border-0">
                <td role="cell" className="admin-record-title px-4 py-3">
                  <div className="text-on-surface font-medium">{r.username}</div>
                  <div className="text-xs text-on-surface-variant">{r.userId.slice(0, 8)}…</div>
                </td>
                <td role="cell" data-label="Concurrent agents" className="px-4 py-3">
                  <MeterCell
                    current={r.usage.concurrentAgents}
                    max={r.quota.maxConcurrentAgents}
                    ovrd={r.quota.overrides.maxConcurrentAgents}
                  />
                </td>
                <td role="cell" data-label="Tokens today" className="px-4 py-3">
                  <MeterCell
                    current={r.usage.tokensToday}
                    max={r.quota.maxTokensPerDay}
                    ovrd={r.quota.overrides.maxTokensPerDay}
                  />
                </td>
                <td role="cell" data-label="API calls/min" className="px-4 py-3">
                  <MeterCell
                    current={r.usage.apiCallsLastMinute}
                    max={r.quota.maxApiCallsPerMinute}
                    ovrd={r.quota.overrides.maxApiCallsPerMinute}
                  />
                </td>
                <td role="cell" className="admin-record-actions px-4 py-3 text-right"><div className="admin-actions">
                  <button
                    type="button"
                    onClick={() => {
                      setBudgetUserId(r.userId);
                      document.getElementById('spend-budgets')?.scrollIntoView({ behavior: 'smooth', block: 'start' });
                    }}
                    className="p-2 rounded text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer"
                    title="Spend budgets"
                    aria-label={`Spend budgets for ${r.username}`}
                  >
                    <Wallet className="w-4 h-4" />
                  </button>
                  <button
                    type="button"
                    onClick={() => { setEditing(r); setError(null); }}
                    className="p-2 rounded text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer"
                    title="Edit overrides"
                    aria-label={`Edit overrides for ${r.username}`}
                  >
                    <Pencil className="w-4 h-4" />
                  </button>
                  {(r.quota.overrides.maxConcurrentAgents ||
                    r.quota.overrides.maxTokensPerDay ||
                    r.quota.overrides.maxApiCallsPerMinute) && (
                    <button
                      type="button"
                      onClick={() => resetAllMutation.mutate(r.userId)}
                      className="p-2 rounded text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface cursor-pointer"
                      title="Clear all overrides for this user"
                      aria-label={`Clear overrides for ${r.username}`}
                    >
                      <RotateCcw className="w-4 h-4" />
                    </button>
                  )}
                </div></td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      <SpendBudgetsSection
        users={rows.map((r) => ({ userId: r.userId, username: r.username }))}
        userId={budgetUserId}
        onUserChange={setBudgetUserId}
      />

      {editing && (
        <EditModal
          row={editing}
          onClose={() => setEditing(null)}
          onSave={(patch) => patchMutation.mutate({ userId: editing.userId, body: patch })}
          isSaving={patchMutation.isPending}
        />
      )}
    </div>
  );
}

function EditModal({
  row, onClose, onSave, isSaving,
}: {
  row: QuotaRow;
  onClose: () => void;
  onSave: (patch: Record<string, number | null>) => void;
  isSaving: boolean;
}) {
  const initial = (n: number, ovrd: boolean): string =>
    ovrd ? String(n) : '';
  const [concurrent, setConcurrent] = useState(initial(row.quota.maxConcurrentAgents, row.quota.overrides.maxConcurrentAgents));
  const [tokens, setTokens] = useState(initial(row.quota.maxTokensPerDay, row.quota.overrides.maxTokensPerDay));
  const [apiPm, setApiPm] = useState(initial(row.quota.maxApiCallsPerMinute, row.quota.overrides.maxApiCallsPerMinute));

  // Each row toggles between three states: "no change" (leave override
  // alone), "set to N" (positive integer), and "clear" (revert to
  // global). The UI represents "no change" as the field being equal
  // to the value at modal-open time; "clear" is an explicit button.
  const handleSave = () => {
    const patch: Record<string, number | null> = {};
    const parseField = (raw: string, ovrd: boolean, current: number, key: string) => {
      const trimmed = raw.trim();
      if (trimmed === '' && !ovrd) return; // never had override + still empty → unchanged
      if (trimmed === '' && ovrd) { patch[key] = null; return; } // had override, now empty → clear
      const n = parseInt(trimmed, 10);
      if (!Number.isFinite(n) || n < 1) return; // ignore invalid
      if (ovrd && n === current) return; // unchanged
      patch[key] = n;
    };
    parseField(concurrent, row.quota.overrides.maxConcurrentAgents, row.quota.maxConcurrentAgents, 'maxConcurrentAgents');
    parseField(tokens, row.quota.overrides.maxTokensPerDay, row.quota.maxTokensPerDay, 'maxTokensPerDay');
    parseField(apiPm, row.quota.overrides.maxApiCallsPerMinute, row.quota.maxApiCallsPerMinute, 'maxApiCallsPerMinute');
    if (Object.keys(patch).length === 0) { onClose(); return; }
    onSave(patch);
  };

  return (
    <Portal>
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/70 p-4">
      <div role="dialog" aria-label="Quota overrides" className="term-frame max-h-[calc(100dvh-2rem)] w-full max-w-md space-y-4 overflow-y-auto rounded-xl p-4 sm:p-5">
        <div className="flex items-start justify-between gap-2">
          <div className="min-w-0">
            <h3 className="break-words text-base font-semibold text-on-surface">
              Quota overrides for {row.username}
            </h3>
            <p className="text-sm text-on-surface-variant mt-1">
              Leave a field blank to inherit the global default. Set a positive integer to override.
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            className="p-1 rounded text-on-surface-variant hover:text-on-surface cursor-pointer"
            aria-label="Close"
          >
            <X className="w-5 h-5" />
          </button>
        </div>

        <div className="space-y-3">
          <Field label="Max concurrent agents" value={concurrent} onChange={setConcurrent} />
          <Field label="Max tokens per day" value={tokens} onChange={setTokens} />
          <Field label="Max API calls per minute" value={apiPm} onChange={setApiPm} />
        </div>

        <div className="flex justify-end gap-2">
          <button
            type="button"
            onClick={onClose}
            className="px-3 py-2 bg-surface-container-high text-on-surface-variant rounded-lg text-sm hover:text-on-surface cursor-pointer"
          >
            Cancel
          </button>
          <button
            type="button"
            onClick={handleSave}
            disabled={isSaving}
            className="px-3 py-2 bg-primary text-on-primary rounded-xs text-sm font-medium hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
          >
            {isSaving ? 'Saving…' : 'Save'}
          </button>
        </div>
      </div>
    </div>
    </Portal>
  );
}

function Field({ label, value, onChange }: { label: string; value: string; onChange: (v: string) => void }) {
  return (
    <label className="block">
      <span className="mb-1 block text-xs font-medium text-on-surface-variant">{label}</span>
      <input
        type="text"
        inputMode="numeric"
        pattern="[0-9]*"
        value={value}
        onChange={(e) => onChange(e.target.value.replace(/[^0-9]/g, ''))}
        placeholder="(inherit default)"
        className="w-full bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
      />
    </label>
  );
}
