'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ShieldCheck, UserPlus } from 'lucide-react';
import { useState } from 'react';
import { SharedLoginNotice } from '@/components/models/subscription-login';
import { StatusBadge } from '@/components/ui/status-badge';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { installIsShared, subscriptionLogins } from '@/lib/subscription-login';
import type { Model } from '@/lib/types/models';

interface AdminUser {
  id: string;
  username: string;
  email: string | null;
  isAdmin: boolean;
  isActive: boolean;
  /** May run on the install's models (an admin always may). */
  installModels: boolean;
  totpEnabled: boolean;
  createdAt: string;
  lastLoginAt: string | null;
}

function formatRelative(iso: string | null): string {
  if (!iso) return '—';
  const ms = Date.now() - new Date(iso).getTime();
  if (ms < 60_000) return 'just now';
  if (ms < 3_600_000) return `${Math.floor(ms / 60_000)}m ago`;
  if (ms < 86_400_000) return `${Math.floor(ms / 3_600_000)}h ago`;
  return new Date(iso).toLocaleDateString();
}

export default function AdminUsersPage() {
  const queryClient = useQueryClient();
  const { user: currentUser } = useAuth();
  const [showCreate, setShowCreate] = useState(false);
  const [createName, setCreateName] = useState('');
  const [createEmail, setCreateEmail] = useState('');
  const [createPassword, setCreatePassword] = useState('');
  const [createIsAdmin, setCreateIsAdmin] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const { data, isLoading, isError } = useQuery({
    queryKey: ['admin', 'users'],
    queryFn: () => api.get<{ users: AdminUser[] }>('/admin/users'),
  });

  const { data: modelsData } = useQuery({
    queryKey: ['models'],
    queryFn: () => api.get<{ models: Model[] }>('/models'),
  });
  const logins = subscriptionLogins(modelsData?.models ?? []);

  const createMutation = useMutation({
    mutationFn: (body: Record<string, unknown>) => api.post<AdminUser>('/admin/users', body),
    onSuccess: () => {
      setShowCreate(false);
      setCreateName(''); setCreateEmail(''); setCreatePassword(''); setCreateIsAdmin(false);
      queryClient.invalidateQueries({ queryKey: ['admin', 'users'] });
    },
    onError: (err: Error) => setError(err.message),
  });

  const patchMutation = useMutation({
    mutationFn: ({ id, body }: { id: string; body: Record<string, unknown> }) =>
      api.patch<AdminUser & { warnings?: string[] }>(`/admin/users/${id}`, body),
    onSuccess: (res) => {
      // The change was saved; some consequences of a deactivation failed.
      if (res.warnings?.length) setError(res.warnings.join('; '));
      queryClient.invalidateQueries({ queryKey: ['admin', 'users'] });
    },
    onError: (err: Error) => setError(err.message),
  });

  const handleCreate = () => {
    if (!createName.trim() || createMutation.isPending) return;
    createMutation.mutate({
      username: createName.trim(),
      email: createEmail.trim() || undefined,
      password: createPassword || undefined,
      isAdmin: createIsAdmin,
    });
  };

  const users = data?.users ?? [];

  return (
    <div className="admin-section space-y-4">
      <div className="admin-heading">
        <h2 className="section-label">Users</h2>
        <button
          type="button"
          onClick={() => { setShowCreate(true); setError(null); }}
          className="px-3 py-2 bg-primary text-on-primary rounded-xs text-sm font-medium hover:bg-primary-dim flex items-center gap-2 cursor-pointer"
        >
          <UserPlus className="w-4 h-4" /> New user
        </button>
      </div>

      {showCreate && (
        <form className="admin-editor term-frame space-y-3" onSubmit={event => { event.preventDefault(); handleCreate(); }}>
          <h3 className="section-label">Create user</h3>
          <div className="admin-fields">
            <label className="admin-field">Username<input
              type="text"
              value={createName}
              onChange={(e) => setCreateName(e.target.value.slice(0, 64))}
              placeholder="Username"
              className="bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
            /></label>
            <label className="admin-field">Email (optional)<input
              type="email"
              value={createEmail}
              onChange={(e) => setCreateEmail(e.target.value)}
              placeholder="Email (optional)"
              className="bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
            /></label>
            <label className="admin-field">Initial password (optional)<input
              type="password"
              value={createPassword}
              onChange={(e) => setCreatePassword(e.target.value)}
              placeholder="Initial password (≥8 chars, optional)"
              className="@2xl:col-span-2 bg-surface-container-high border border-outline-variant rounded-md py-2 px-3 text-on-surface text-sm focus:ring-1 focus:ring-primary"
            /></label>
            <label className="flex items-center gap-2 text-sm text-on-surface">
              <input
                type="checkbox"
                checked={createIsAdmin}
                onChange={(e) => setCreateIsAdmin(e.target.checked)}
              />
              Grant admin
            </label>
          </div>
          <div className="flex items-center gap-2">
            <button
              type="submit"
              disabled={!createName.trim() || createMutation.isPending}
              className="px-3 py-2 bg-primary text-on-primary rounded-xs text-sm font-medium hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
            >
              {createMutation.isPending ? 'Creating…' : 'Create'}
            </button>
            <button
              type="button"
              onClick={() => setShowCreate(false)}
              className="px-3 py-2 bg-surface-container-high text-on-surface-variant rounded-lg text-sm hover:text-on-surface cursor-pointer"
            >
              Cancel
            </button>
          </div>
        </form>
      )}

      {error && (
        <div className="p-2 bg-error-container/40 border border-error/60 rounded-xs text-sm text-error">! {error}</div>
      )}

      {/* A new account gets the install's models, so this also shows while one is being created. */}
      {(showCreate || installIsShared(users)) && (
        <SharedLoginNotice logins={logins} lead="Accounts marked “install” under Models, new ones included, can run on this machine’s login for" />
      )}

      <div className="admin-table-frame term-frame">
        <table role="table" aria-label="Users" className="admin-table text-sm">
          <thead role="rowgroup" className="text-xs uppercase text-on-surface-variant">
            <tr role="row" className="border-b border-outline-variant/10">
              <th className="text-left px-4 py-2 font-medium">Username</th>
              <th className="text-left px-4 py-2 font-medium">Email</th>
              <th className="text-left px-4 py-2 font-medium">Role</th>
              <th className="text-left px-4 py-2 font-medium">Status</th>
              <th className="text-left px-4 py-2 font-medium" title="Whether the account may run on this install's models and keys, or only on its own (Settings → My models) and what a space sponsors">Models</th>
              <th className="text-left px-4 py-2 font-medium">Last login</th>
              <th className="text-right px-4 py-2 font-medium">Actions</th>
            </tr>
          </thead>
          <tbody role="rowgroup">
            {isLoading && (
              <tr role="row"><td role="cell" colSpan={7} className="px-4 py-3 text-on-surface-variant">Loading…</td></tr>
            )}
            {isError && <tr role="row"><td role="cell" colSpan={7} className="px-4 py-3"><p role="alert">Could not load users.</p></td></tr>}
            {!isLoading && !isError && users.length === 0 &&
              <tr role="row"><td role="cell" colSpan={7} className="px-4 py-3 text-on-surface-variant">No users found.</td></tr>}
            {!isLoading && users.map((u) => {
              const isSelf = u.id === currentUser?.id;
              return (
                <tr role="row" key={u.id} className="border-b border-outline-variant/5 last:border-0">
                  <td role="cell" className="admin-record-title px-4 py-3 text-on-surface font-medium">
                    <span className="inline-flex items-center gap-2">{u.username}
                    {u.isAdmin && <ShieldCheck className="w-4 h-4 text-primary" aria-label="admin" />}</span>
                  </td>
                  <td role="cell" data-label="Email" className="px-4 py-3 text-on-surface-variant">{u.email ?? '—'}</td>
                  <td role="cell" data-label="Role" className="px-4 py-3 text-on-surface-variant">{u.isAdmin ? 'Admin' : 'User'}</td>
                  <td role="cell" data-label="Status" className="px-4 py-3">
                    <StatusBadge variant={u.isActive ? 'success' : 'neutral'} dot>
                      {u.isActive ? 'active' : 'disabled'}
                    </StatusBadge>
                  </td>
                  <td role="cell" data-label="Models" className="px-4 py-3">
                    {u.isAdmin ? (
                      <span className="text-on-surface-variant">install</span>
                    ) : (
                      <button
                        type="button"
                        disabled={patchMutation.isPending}
                        onClick={() => patchMutation.mutate({ id: u.id, body: { installModels: !u.installModels } })}
                        className="px-2 py-1 text-xs bg-surface-container-high border border-outline-variant/60 rounded-xs hover:bg-surface-container-highest text-on-surface-variant hover:text-on-surface disabled:opacity-30 disabled:cursor-not-allowed cursor-pointer"
                        title={u.installModels ? 'Runs on the install\'s models — click to limit to their own models' : 'Runs only on their own models and what a space sponsors — click to allow the install\'s models'}
                      >
                        {u.installModels ? 'install' : 'own only'}
                      </button>
                    )}
                  </td>
                  <td role="cell" data-label="Last login" className="px-4 py-3 text-on-surface-variant">{formatRelative(u.lastLoginAt)}</td>
                  <td role="cell" className="admin-record-actions px-4 py-3 text-right"><div className="admin-actions">
                    <button
                      type="button"
                      disabled={isSelf || patchMutation.isPending}
                      onClick={() => patchMutation.mutate({ id: u.id, body: { isActive: !u.isActive } })}
                      className="px-2 py-1 text-xs bg-surface-container-high border border-outline-variant/60 rounded-xs hover:bg-surface-container-highest text-on-surface-variant hover:text-on-surface disabled:opacity-30 disabled:cursor-not-allowed cursor-pointer"
                      title={isSelf ? 'You cannot disable yourself' : (u.isActive ? 'Disable user' : 'Re-enable user')}
                    >
                      {u.isActive ? 'Disable' : 'Enable'}
                    </button>
                    <button
                      type="button"
                      disabled={isSelf || patchMutation.isPending}
                      onClick={() => patchMutation.mutate({ id: u.id, body: { isAdmin: !u.isAdmin } })}
                      className="px-2 py-1 text-xs bg-surface-container-high border border-outline-variant/60 rounded-xs hover:bg-surface-container-highest text-on-surface-variant hover:text-on-surface disabled:opacity-30 disabled:cursor-not-allowed cursor-pointer"
                      title={isSelf ? 'You cannot demote yourself' : (u.isAdmin ? 'Revoke admin' : 'Grant admin')}
                    >
                      {u.isAdmin ? 'Revoke admin' : 'Grant admin'}
                    </button>
                    <button
                      type="button"
                      disabled={isSelf || !u.isActive}
                      onClick={() => {
                        const reason = window.prompt(
                          `Act as "${u.username}"? This is fully audited under both your account and theirs. Optional reason:`,
                          '',
                        );
                        if (reason === null) return; // cancelled
                        api.post(`/admin/impersonate/${u.id}`, { reason })
                          .then(() => { window.location.href = '/'; })
                          .catch((err: Error) => alert(err.message));
                      }}
                      className="px-2 py-1 text-xs bg-warning-container/60 border border-warning/40 rounded-xs hover:bg-warning-container text-warning disabled:opacity-30 disabled:cursor-not-allowed cursor-pointer"
                      title={isSelf ? 'You cannot impersonate yourself' : !u.isActive ? 'Cannot impersonate a disabled user' : 'Start impersonation (audited)'}
                    >
                      Act as
                    </button>
                  </div></td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
    </div>
  );
}
