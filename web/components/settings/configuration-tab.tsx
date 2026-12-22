'use client';

import { useQuery } from '@tanstack/react-query';
import { Bot, Cpu, GitBranch, Globe, Loader2, Server } from 'lucide-react';
import Link from 'next/link';
import { api } from '@/lib/api';
import {
  SecretsRedirectBanner,
  type SettingItem,
  SettingsGroup,
  useSettingActions,
} from './setting-field';

/** Categories that belong on the Configuration tab (server/runtime settings only) */
const SERVER_CATEGORIES = new Set([
  'litellm',
  'ollama',
  'agent',
  'rootAgent',
  'learning',
  'swarm',
  'api',
  'logging',
  'security',
  'artifacts',
  'sessions',
  'gateway',
]);

/** Visual grouping of categories into sections */
const SECTIONS = [
  {
    id: 'llm',
    title: 'LLM & Models',
    description: 'Model proxy and inference settings',
    icon: Cpu,
    subsections: [
      { category: 'litellm', label: 'LiteLLM Proxy' },
      { category: 'ollama', label: 'Ollama' },
    ],
  },
  {
    id: 'agent',
    title: 'Agent & Root agent',
    description: 'Agent execution limits and pipeline configuration',
    icon: Bot,
    subsections: [
      { category: 'agent', label: 'Agent' },
      { category: 'rootAgent', label: 'Root agent' },
      { category: 'learning', label: 'Learning' },
    ],
  },
  {
    id: 'swarm',
    title: 'Swarm',
    description: 'Per-level budgets and rate limits for the 3-level agent tree (Root agent → Agent → Subagent)',
    icon: GitBranch,
    subsections: [
      { category: 'swarm', label: 'Swarm' },
    ],
  },
  {
    id: 'server',
    title: 'Server',
    description: 'API, logging, and session settings',
    icon: Server,
    subsections: [
      { category: 'api', label: 'API' },
      { category: 'logging', label: 'Logging' },
      { category: 'security', label: 'Security' },
      { category: 'sessions', label: 'Sessions' },
      { category: 'gateway', label: 'Gateway' },
    ],
  },
  {
    id: 'artifacts',
    title: 'Live Artifacts',
    description: 'Hosted dashboards / news feeds. Set "host" to your artifacts subdomain (e.g. artifacts.octipus.cc) after pointing DNS at this server. Token secret is auto-generated.',
    icon: Globe,
    subsections: [
      { category: 'artifacts', label: 'Artifacts' },
    ],
  },
];

export function ConfigurationTab({ budgetOnly = false }: { budgetOnly?: boolean }) {
  const { saving, saved, error, handleSave, handleReset } = useSettingActions();

  const { data, isLoading } = useQuery({
    queryKey: ['settings'],
    queryFn: () => api.get<{ settings: Record<string, SettingItem[]>; categories: string[] }>('/settings'),
  });

  if (isLoading) {
    return (
      <div className="flex items-center justify-center py-12">
        <Loader2 className="w-6 h-6 animate-spin text-on-surface-variant" />
      </div>
    );
  }

  const allSettings = data?.settings || {};

  if (budgetOnly) {
    const budget = allSettings.agent?.find(item => item.key === 'agent.maxTokenBudget' && !item.isSecret);
    return <section className="space-y-4">
      <h2>Session token budget</h2>
      <p className="text-sm text-on-surface-variant">Set the cumulative limit for a session. Zero means unlimited. Daily limits and explicit session overrides still apply.</p>
      {budget ? <SettingsGroup settings={[budget]} onSave={handleSave} onReset={handleReset} saving={saving} saved={saved} />
        : <p role="alert">Session token budget is unavailable.</p>}
      {error && <p role="alert">{error}</p>}
      <Link href="/settings?tab=configuration" className="text-primary hover:underline">Advanced configuration</Link>
    </section>;
  }

  // Filter: only server categories, exclude secret fields
  const getFilteredSettings = (category: string): SettingItem[] => {
    if (!SERVER_CATEGORIES.has(category)) return [];
    return (allSettings[category] || []).filter(s => !s.isSecret);
  };

  // Check if any secret exists across server categories
  const hasSecrets = Object.entries(allSettings)
    .filter(([cat]) => SERVER_CATEGORIES.has(cat))
    .some(([, items]) => items.some(s => s.isSecret));

  return (
    <div className="space-y-6">
      <div>
        <h2 className="text-lg font-extrabold tracking-tighter text-on-surface">System Configuration</h2>
        <p className="text-sm text-on-surface-variant mt-1">
          Runtime settings update without restart. New agents and turns use saved budgets; existing swarm tree rows show their recorded caps.
        </p>
      </div>

      {error && (
        <div className="p-3 bg-error-dim/10 border border-error-dim/20 rounded-lg">
          <p className="text-sm text-error">{error}</p>
        </div>
      )}

      {hasSecrets && <SecretsRedirectBanner />}

      {SECTIONS.map((section) => {
        // Only render section if it has at least one setting
        const hasSettings = section.subsections.some(
          sub => getFilteredSettings(sub.category).length > 0
        );
        if (!hasSettings) return null;

        return (
          <div
            key={section.id}
            className="bg-surface-container-low rounded-xs overflow-hidden"
          >
            {/* Section header */}
            <div className="flex items-center gap-3 px-5 py-4 border-b border-outline-variant/10">
              <section.icon className="w-5 h-5 text-on-surface-variant" />
              <div>
                <h3 className="text-base font-semibold text-on-surface">{section.title}</h3>
                <p className="text-xs text-on-surface-variant">{section.description}</p>
              </div>
            </div>

            {/* Subsections */}
            <div className="divide-y divide-outline-variant/10">
              {section.subsections.map((sub) => {
                const items = getFilteredSettings(sub.category);
                if (items.length === 0) return null;

                return (
                  <div key={sub.category} className="px-5 py-4">
                    <h4 className="text-xs font-bold text-on-surface-variant uppercase tracking-wider mb-1">
                      {sub.label}
                    </h4>
                    <SettingsGroup
                      settings={items}
                      onSave={handleSave}
                      onReset={handleReset}
                      saving={saving}
                      saved={saved}
                    />
                  </div>
                );
              })}
            </div>
          </div>
        );
      })}
    </div>
  );
}
