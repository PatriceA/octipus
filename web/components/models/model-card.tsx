'use client';

import { AlertCircle, CheckCircle, Cpu, Pencil, Terminal, Trash2, XCircle } from 'lucide-react';
import { subscriptionLogin } from '@/lib/subscription-login';
import type { Model } from '@/lib/types/models';
import { SubscriptionLoginInfo } from './subscription-login';

export interface ModelCardProps {
  model: Model;
  onEdit: (model: Model) => void;
  onToggleEnabled: (model: Model) => void;
  onDelete: (name: string) => void;
  /** A non-admin's view: no install management, and the redacted install row
   *  (GET /models) carries no costs, priority or metadata. */
  readOnly?: boolean;
}

function HealthBadge({ health }: { health?: Model['health'] }) {
  const config = {
    healthy: { color: 'text-tertiary', icon: CheckCircle, label: 'Healthy' },
    unhealthy: { color: 'text-error', icon: XCircle, label: 'Unhealthy' },
    unknown: { color: 'text-on-surface-variant', icon: AlertCircle, label: 'Unknown' },
  };
  const { color, icon: Icon, label } = config[health || 'unknown'];

  return (
    <span className={`inline-flex items-center gap-1 ${color}`}>
      <Icon className="w-4 h-4" />
      <span className="text-sm">{label}</span>
    </span>
  );
}

function ProviderBadge({ provider }: { provider: string }) {
  const colors: Record<string, string> = {
    ollama: 'bg-tertiary-container/40 text-tertiary border border-tertiary/60',
    openai: 'bg-tertiary/10 text-tertiary',
    anthropic: 'bg-warning/10 text-warning',
    gemini: 'bg-primary/10 text-primary',
    deepseek: 'bg-tertiary/10 text-tertiary',
    zai: 'bg-secondary/10 text-secondary',
    moonshot: 'bg-secondary/10 text-secondary',
    meta: 'bg-secondary/10 text-secondary',
    cli: 'bg-accent/10 text-accent',
    openrouter: 'bg-primary/10 text-primary',
    custom: 'bg-surface-container-high text-on-surface-variant',
  };

  return (
    <span className={`px-2 py-0.5 text-xs rounded-full font-medium ${colors[provider] || colors.custom}`}>
      {provider}
    </span>
  );
}

export { HealthBadge, ProviderBadge };

export function ModelCard({ model, onEdit, onToggleEnabled, onDelete, readOnly = false }: ModelCardProps) {
  // The redacted row carries no metadata, so it cannot say what the CLI runs on.
  const login = readOnly ? null : subscriptionLogin(model);
  // Its package says what it is: it can be enabled and bound, not edited.
  const fromPlugin = model.provider === 'plugin';
  return (
    <div
      className={`bg-surface-container min-w-0 rounded-2xl border border-outline-variant/60${model.isEnabled ? '' : ' opacity-60'} p-4 relative group`}
    >
      {!readOnly && <div className="absolute top-2 right-2 flex gap-1 pointer-fine:opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 transition-opacity">
        {!fromPlugin && <button
          onClick={() => onEdit(model)}
          className="p-1.5 text-on-surface-variant hover:text-primary hover:bg-primary/10 rounded cursor-pointer"
          title="Edit model"
        >
          <Pencil className="w-4 h-4" />
        </button>}
        <button
          onClick={() => onToggleEnabled(model)}
          className="p-1.5 text-on-surface-variant hover:text-warning hover:bg-warning/10 rounded cursor-pointer"
          title={model.isEnabled ? 'Disable' : 'Enable'}
        >
          {model.isEnabled ? (
            <CheckCircle className="w-4 h-4" />
          ) : (
            <XCircle className="w-4 h-4" />
          )}
        </button>
        {!fromPlugin && <button
          onClick={() => onDelete(model.name)}
          className="p-1.5 text-on-surface-variant hover:text-error hover:bg-error/10 rounded cursor-pointer"
          title="Delete model"
        >
          <Trash2 className="w-4 h-4" />
        </button>}
      </div>}

      <div className={readOnly ? "mb-3" : "mb-3 pr-24"}>
        <div className="flex items-center gap-2">
          {model.provider === 'cli' ? (
            <Terminal className="w-5 h-5 text-primary" />
          ) : (
            <Cpu className="w-5 h-5 text-primary" />
          )}
          <h3 className="font-semibold text-on-surface wrap-anywhere">{model.name}</h3>

        </div>
      </div>

      <div className="space-y-2 text-sm">
        <div className="flex justify-between items-center">
          <span className="text-on-surface-variant">Provider</span>
          <ProviderBadge provider={model.provider} />
        </div>
        <div className="flex justify-between">
          <span className="text-on-surface-variant">Model ID</span>
          <span className="text-on-surface font-mono text-xs text-right wrap-anywhere ml-2">{model.modelId}</span>
        </div>
        <div className="flex justify-between">
          <span className="text-on-surface-variant">Context</span>
          <span className="text-on-surface">{(model.contextWindow / 1000).toFixed(0)}k</span>
        </div>
        {model.costPerInputToken > 0 && (
          <div className="flex justify-between">
            <span className="text-on-surface-variant">Cost (in/out)</span>
            <span className="text-on-surface text-xs">
              ${model.costPerInputToken}/${model.costPerOutputToken} /1M
            </span>
          </div>
        )}
        {model.provider === 'cli' && (
          <div className="flex justify-between">
            <span className="text-on-surface-variant">Cost</span>
            <span className="text-tertiary text-xs font-medium">Subscription/Provider pricing</span>
          </div>
        )}
        {login && <SubscriptionLoginInfo login={login} />}
        {model.priority != null && (
          <div className="flex justify-between">
            <span className="text-on-surface-variant">Priority</span>
            <span className="text-on-surface">{model.priority}</span>
          </div>
        )}
        {model.metadata?.paramCount ? (
          <div className="flex justify-between">
            <span className="text-on-surface-variant">Params</span>
            <span className="text-on-surface">{(model.metadata.paramCount / 1_000_000_000).toFixed(0)}B</span>
          </div>
        ) : null}
      </div>

      <div className="mt-3 pt-3 border-t border-outline-variant/10 flex flex-wrap gap-1.5">
        {model.supportsVision && (
          <span className="px-2 py-0.5 bg-primary/10 text-primary text-xs rounded">Vision</span>
        )}
        {model.supportsAudioInput && (
          <span className="px-2 py-0.5 bg-primary/10 text-primary text-xs rounded">Audio</span>
        )}
        {model.supportsTools && (
          <span className="px-2 py-0.5 bg-primary/10 text-primary text-xs rounded">Tools</span>
        )}
        {model.supportsStreaming && (
          <span className="px-2 py-0.5 bg-primary/10 text-primary text-xs rounded">Stream</span>
        )}
        {model.provider === 'cli' && (
          <span className="px-2 py-0.5 bg-accent/10 text-accent text-xs rounded">Sub-Agent</span>
        )}
      </div>

      {model.metadata?.description && (
        <p className="mt-2 text-xs text-on-surface-variant">{model.metadata.description}</p>
      )}
    </div>
  );
}
