'use client';

import { useQuery } from '@tanstack/react-query';
import { Plus, RefreshCw, Search } from 'lucide-react';
import Link from 'next/link';
import { useCallback, useState } from 'react';
import { AddModelModal } from '@/components/models/add-model-modal';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { CLIStatusPanel } from '@/components/models/cli-status-panel';
import { EditModelModal } from '@/components/models/edit-model-modal';
import { ModelCard } from '@/components/models/model-card';
import { SharedLoginNotice } from '@/components/models/subscription-login';
import { SupervisionSettings } from '@/components/companion/supervision-settings';
import { useWorkspace } from '@/lib/workspace-context';
import { RootModelNote } from '@/components/models/root-model-note';
import { RecommendedModelsPanel } from '@/components/models/recommended-models-panel';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { usePageOn } from '@/lib/modules';
import { installIsShared, subscriptionLogins } from '@/lib/subscription-login';
import type { CLITool, Model } from '@/lib/types/models';

export default function ModelsPage() {
  // Install models are an admin's to manage. Anyone else reads what GET
  // /models gives them (install rows redacted) and manages their own models
  // under Settings → My models.
  const { user, isLoading: authLoading } = useAuth();
  const isAdmin = !!user?.isAdmin;
  const pageOn = usePageOn();
  const modelLinks = [
    { label: 'My models', href: '/settings?tab=my-models' },
    { label: 'Connected accounts', href: '/settings?tab=integrations' },
    ...(isAdmin && pageOn('/topics') ? [{ label: 'Topic assignments', href: '/topics' }] : []),
  ];
  const { activeWorkspace } = useWorkspace();
  const [isModalOpen, setIsModalOpen] = useState(false);
  const [editingModel, setEditingModel] = useState<Model | null>(null);
  const [actionLoading, setActionLoading] = useState(false);
  const [error, setError] = useState('');

  const {
    data: modelsData,
    isLoading: loading,
    error: modelsError,
    refetch: refetchModels,
  } = useQuery({
    queryKey: ['models'],
    queryFn: () => api.get<{ models: Model[] }>('/models'),
  });
  const models = modelsData?.models ?? [];

  const { data: cliData, refetch: refetchCLIStatus } = useQuery({
    queryKey: ['models', 'cli-status'],
    queryFn: () => api.get<{ tools: CLITool[] }>('/models/cli/status'),
    enabled: isAdmin,
  });
  const cliTools = cliData?.tools ?? [];

  // Who else runs on this machine's CLI logins: accounts with the install's
  // models, and shared spaces for a model marked `sharedUse`.
  const logins = subscriptionLogins(models);
  const { data: accounts } = useQuery({
    queryKey: ['admin', 'users'],
    queryFn: () => api.get<{ users: Parameters<typeof installIsShared>[0] }>('/admin/users'),
    enabled: isAdmin && logins.length > 0,
  });
  const active = accounts?.users?.filter(account => account.isActive) ?? [];
  const sharedLogins = installIsShared(active) ? logins
    : active.length > 1 ? subscriptionLogins(models.filter(model => model.metadata?.cliAgent?.sharedUse === true)) : [];

  // Re-fetch the models list; returns a promise so mutation handlers can await it.
  const fetchModels = useCallback(async () => { await refetchModels(); }, [refetchModels]);
  const fetchCLIStatus = useCallback(() => { refetchCLIStatus(); }, [refetchCLIStatus]);

  // Surface either a load failure or an action error; the local `error` (when
  // set by a mutation) is independently dismissable.
  const displayError = error || (modelsError ? (modelsError as Error).message : '');

  const handleAddModel = async (modelData: Record<string, unknown>) => {
    setActionLoading(true);
    try {
      await api.post('/models', modelData);
      await fetchModels();
    } finally {
      setActionLoading(false);
    }
  };

  const handleDeleteModel = async (name: string) => {
    if (!confirm(`Delete model "${name}"?`)) return;

    setActionLoading(true);
    try {
      await api.delete(`/models/${encodeURIComponent(name)}`);
      await fetchModels();
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setActionLoading(false);
    }
  };

  const handleSaveModel = async (name: string, data: Record<string, unknown>) => {
    setActionLoading(true);
    try {
      await api.patch(`/models/${encodeURIComponent(name)}`, data);
      await fetchModels();
    } finally {
      setActionLoading(false);
    }
  };

  const handleSetDefault = async (name: string) => {
    setActionLoading(true);
    try {
      await api.post(`/models/${encodeURIComponent(name)}/default`);
      await fetchModels();
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setActionLoading(false);
    }
  };

  const handleToggleEnabled = async (model: Model) => {
    try {
      await api.patch(`/models/${encodeURIComponent(model.name)}`, {
        isEnabled: !model.isEnabled,
      });
      await fetchModels();
    } catch (err) {
      setError((err as Error).message);
    }
  };

  const [query, setQuery] = useState('');
  const term = query.trim().toLowerCase();
  const matches = models.filter(model =>
    [model.name, model.provider, model.modelId].some(value => value?.toLowerCase().includes(term))
  );
  const filter = models.length > 0 && (
    <div className="space-y-3">
      <label className="flex items-center gap-2 rounded-xl border border-outline-variant bg-surface-container px-3 py-2 text-sm focus-within:ring-2 focus-within:ring-primary">
        <Search className="size-4 shrink-0 text-on-surface-variant" aria-hidden />
        <input type="search" aria-label="Filter models" placeholder="Find a model or provider"
          value={query} onChange={event => setQuery(event.target.value)}
          className="min-w-0 flex-1 bg-transparent outline-none" />
        <span className="text-xs text-on-surface-variant" role="status">{matches.length} of {models.length}</span>
      </label>
      {matches.length === 0 && <p className="text-sm text-on-surface-variant">No matching models. <button className="text-primary underline" onClick={() => setQuery('')}>Clear filter</button></p>}
    </div>
  );

  if (loading || authLoading) {
    return (
      <div className="flex items-center justify-center py-20">
        <RefreshCw className="w-6 h-6 animate-spin text-on-surface-variant" />
      </div>
    );
  }

  if (!isAdmin) {
    return (
      <div className="space-y-6">
        <PageHeader title="models" description="The models available to you." />
        <DesktopPageNav label="Model settings" links={modelLinks} />
        {displayError && (
          <div className="bg-error/10 border border-error/20 rounded-xs px-4 py-3 text-error text-sm">{displayError}</div>
        )}
        <p className="text-sm text-on-surface-variant">
          The install&apos;s models are managed by an admin. Add and manage your own under{' '}
          <Link href="/settings?tab=my-models" className="text-primary underline">Settings → My models</Link>.
        </p>
        {activeWorkspace?.kind === 'personal' && <SupervisionSettings key={activeWorkspace.id} workspaceId={activeWorkspace.id} models={models} compact />}
        {filter}
        <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,19rem),1fr))] gap-3">
          {models.length === 0 ? (
            <p className="col-span-full text-center py-8 text-on-surface-variant">No models available to you yet.</p>
          ) : (
            matches.map((model) => (
              <ModelCard
                key={model.id}
                model={model}
                readOnly
                onEdit={() => {}}
                onToggleEnabled={() => {}}
                onDelete={() => {}}
              />
            ))
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="space-y-6">
      <PageHeader
        title="models"
        description="Manage this installation’s providers, models and default fallback."
        actions={
          <>
            <button
              onClick={() => { fetchModels(); fetchCLIStatus(); }}
              className="px-3 py-2 border border-outline-variant/10 text-on-surface-variant rounded-full hover:bg-surface-container-high cursor-pointer"
              title="Refresh"
            >
              <RefreshCw className="w-4 h-4" />
            </button>
            <button
              onClick={() => setIsModalOpen(true)}
              className="px-4 py-2 bg-primary text-on-primary cursor-pointer rounded-full hover:opacity-90 flex items-center gap-2 font-medium"
            >
              <Plus className="w-4 h-4" />
              Add Model
            </button>
          </>
        }
      />

      <DesktopPageNav label="Model settings" links={modelLinks} />

      {displayError && (
        <div className="bg-error/10 border border-error/20 rounded-xs px-4 py-3 text-error text-sm">
          {displayError}
          <button onClick={() => setError('')} className="ml-2 underline">dismiss</button>
        </div>
      )}

      <SharedLoginNotice logins={sharedLogins} lead="Other accounts on this install can run on your login for" />

      <RootModelNote />
      {activeWorkspace?.kind === 'personal' && <SupervisionSettings key={activeWorkspace.id} workspaceId={activeWorkspace.id} models={models} compact />}

      <details className="rounded-xs border border-outline-variant/20 p-4">
        <summary className="cursor-pointer text-sm font-medium">Advanced · legacy fallback model</summary>
        <p className="my-2 text-sm text-on-surface-variant">Topic assignments choose the model for each request. This fallback only applies when a topic is unbound; Companion has its own assignment above.</p>
        <label className="text-sm">Fallback model <select aria-label="Fallback model" className="ml-2 rounded-xs border border-outline-variant bg-surface-container p-2" disabled={actionLoading} value={models.find(model => model.isDefault)?.name ?? ''} onChange={event => void handleSetDefault(event.target.value)}>
          <option value="" disabled>No fallback configured</option>
          {models.filter(model => (model.isEnabled || model.isDefault) && model.provider !== 'plugin').map(model => <option key={model.name} value={model.name} disabled={!model.isEnabled}>{model.name}{!model.isEnabled ? ' (disabled)' : ''}</option>)}
        </select></label>
        {models.some(model => model.isDefault && !model.isEnabled) && <p className="mt-2 text-sm text-warning">The fallback is disabled. Enable it in its model card or choose an enabled fallback.</p>}
      </details>

      <RecommendedModelsPanel onInstalled={fetchModels} onAdd={handleAddModel} />

      <details className="rounded-lg border border-outline-variant/20 p-4">
        <summary className="cursor-pointer text-sm font-medium">CLI tools · configuration and status</summary>
        <div className="mt-4">
          <CLIStatusPanel
            tools={cliTools}
            registeredModels={models}
            onAdd={handleAddModel}
            onUpdate={async (id, patch) => {
              const m = models.find(mm => mm.id === id);
              if (!m) return;
              await handleSaveModel(m.name, patch);
            }}
          />
        </div>
      </details>

      {filter}
      <div className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,19rem),1fr))] gap-3">
        {models.length === 0 ? (
          <div className="col-span-full text-center py-8 text-on-surface-variant">
            <p>No models configured</p>
            <p className="text-sm mt-1">Click &quot;Add Model&quot; to register an LLM provider, then assign it to topics on the Topics page for automatic routing.</p>
          </div>
        ) : (
          matches.map((model) => (
            <ModelCard
              key={model.id}
              model={model}
              onEdit={setEditingModel}
              onToggleEnabled={handleToggleEnabled}
              onDelete={handleDeleteModel}
            />
          ))
        )}
      </div>

      <AddModelModal
        isOpen={isModalOpen}
        onClose={() => setIsModalOpen(false)}
        onAdd={handleAddModel}
        loading={actionLoading}
      />

      {editingModel && (
        <EditModelModal
          model={editingModel}
          onClose={() => setEditingModel(null)}
          onSave={handleSaveModel}
          loading={actionLoading}
        />
      )}
    </div>
  );
}
