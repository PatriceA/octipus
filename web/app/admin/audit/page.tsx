'use client';

import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { api } from '@/lib/api';

interface AuditEntry {
  id: string;
  userId: string | null;
  action: string;
  resourceType: string | null;
  resourceId: string | null;
  details: Record<string, unknown> | null;
  ipAddress: string | null;
  createdAt: string;
}

export default function AdminAuditPage() {
  const [actionFilter, setActionFilter] = useState('');
  const [userIdFilter, setUserIdFilter] = useState('');
  const [limit, setLimit] = useState(100);

  const params = new URLSearchParams();
  if (actionFilter) params.set('action', actionFilter);
  if (userIdFilter) params.set('userId', userIdFilter);
  params.set('limit', String(limit));

  const { data, isLoading, isError } = useQuery({
    queryKey: ['admin', 'audit', actionFilter, userIdFilter, limit],
    queryFn: () => api.get<{ entries: AuditEntry[] }>(`/admin/audit?${params.toString()}`),
  });

  const entries = data?.entries ?? [];

  return (
    <div className="admin-section space-y-4">
      <div className="admin-heading">
        <h2 className="section-label">Audit log</h2>
      </div>

      <div className="admin-fields admin-audit-filters">
        <label className="admin-field">Action<input
          type="text"
          value={actionFilter}
          onChange={(e) => setActionFilter(e.target.value)}
          placeholder="Filter by action (e.g. user_created)"
          className="bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
        /></label>
        <label className="admin-field">User ID<input
          type="text"
          value={userIdFilter}
          onChange={(e) => setUserIdFilter(e.target.value)}
          placeholder="Filter by userId (UUID)"
          className="bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
        /></label>
        <label className="admin-field">Rows<select
          value={limit}
          onChange={(e) => setLimit(parseInt(e.target.value, 10))}
          className="bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
        >
          <option value={50}>50 rows</option>
          <option value={100}>100 rows</option>
          <option value={250}>250 rows</option>
          <option value={1000}>1000 rows</option>
        </select></label>
      </div>

      <div className="admin-table-frame term-frame">
        <table role="table" aria-label="Audit log" className="admin-table text-sm">
          <thead role="rowgroup" className="text-xs uppercase text-on-surface-variant">
            <tr role="row" className="border-b border-outline-variant/10">
              <th className="text-left px-4 py-2 font-medium">Time</th>
              <th className="text-left px-4 py-2 font-medium">Action</th>
              <th className="text-left px-4 py-2 font-medium">User</th>
              <th className="text-left px-4 py-2 font-medium">Resource</th>
              <th className="text-left px-4 py-2 font-medium">Details</th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {isLoading && (
              <tr role="row"><td role="cell" colSpan={5} className="px-4 py-3 text-on-surface-variant">Loading…</td></tr>
            )}
            {isError && <tr role="row"><td colSpan={5} className="px-4 py-3" role="cell"><p role="alert">Could not load the audit log.</p></td></tr>}
            {!isLoading && !isError && entries.length === 0 && (
              <tr role="row">
                <td role="cell" colSpan={5} className="px-4 py-8 text-center text-on-surface-variant">
                  No matching entries
                </td>
              </tr>
            )}
            {entries.map((e) => (
              <tr role="row" key={e.id} className="border-b border-outline-variant/5 last:border-0 align-top">
                <td role="cell" data-label="Time" className="px-4 py-2 text-on-surface-variant">
                  {new Date(e.createdAt).toLocaleString()}
                </td>
                <td role="cell" className="admin-record-title px-4 py-2 text-on-surface font-medium">{e.action}</td>
                <td role="cell" data-label="User" className="px-4 py-2 text-on-surface-variant font-mono text-xs">
                  {e.userId ? e.userId.slice(0, 8) + '…' : '—'}
                </td>
                <td role="cell" data-label="Resource" className="px-4 py-2 text-on-surface-variant text-xs">
                  {e.resourceType ? `${e.resourceType}` : '—'}
                  {e.resourceId && (
                    <span className="text-on-surface-variant/60 font-mono"> {e.resourceId.slice(0, 8)}…</span>
                  )}
                </td>
                <td role="cell" className="admin-record-actions px-4 py-2 text-on-surface-variant text-xs">
                  {e.details ? <details className="admin-audit-details">
                    <summary>View details</summary>
                    <pre>{JSON.stringify(e.details, null, 2)}</pre>
                  </details> : '—'}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </div>
  );
}
