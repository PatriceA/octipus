'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  ChevronDown,
  ChevronRight,
  Eye,
  EyeOff,
  Loader2,
  Plus,
  Pencil,
  Power,
  PowerOff,
  Trash2,
  Wrench,
  X,
  Zap,
} from 'lucide-react';
import { useState } from 'react';
import Link from 'next/link';
import { api } from '@/lib/api';
import { cn } from '@/lib/utils';
import { useAuth } from '@/lib/auth-context';
import { usePageOn } from '@/lib/modules';
import { displayText, PLUGIN_PACKAGES_KEY, type PluginPackageView } from '@/lib/plugin-packages';
import { PageHeader } from '@/components/ui/page-header';
import { Portal } from '@/components/ui/portal';
import { McpBulkPermissionControl, McpToolPermissionControl } from '@/components/mcp/tool-permission-control';
import { EXPOSURE_HELP, EXPOSURE_LABELS, ServerExposureControl, ToolExposureControl } from '@/components/mcp/exposure-control';
import { DESCRIPTION_HELP, ServerDescriptionControl } from '@/components/mcp/server-description';
import { DEFAULT_MCP_EXPOSURE, MCP_EXPOSURES, type McpExposure } from '../../../src/shared/mcp-exposure';

import type { MCPServerSummary as MCPServer } from '../../../src/shared/mcp-config';
import { CatalogPrompts, McpCatalog } from '@/components/mcp/catalog';
import { McpSignIn } from '@/components/mcp/sign-in';
import { ServerEditor } from '@/components/mcp/server-editor';
import { ImportSetup } from '@/components/mcp/import-setup';

interface MCPTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
}

interface AddServerModalProps {
  open: boolean;
  onClose: () => void;
  onAdded: () => void;
}

type TransportType = 'streamable-http' | 'sse' | 'stdio';

function AddServerModal({ open, onClose, onAdded }: AddServerModalProps) {
  const [name, setName] = useState('');
  const [transport, setTransport] = useState<TransportType>('streamable-http');
  const [command, setCommand] = useState('');
  const [args, setArgs] = useState('');
  const [cwd, setCwd] = useState('');
  const [requestTimeoutSeconds, setRequestTimeoutSeconds] = useState('30');
  const [stderrAsError, setStderrAsError] = useState(true);
  const [serverUrl, setServerUrl] = useState('');
  const [authHeader, setAuthHeader] = useState('');
  const [showAuth, setShowAuth] = useState(false);
  const [envVars, setEnvVars] = useState('');
  const [exposure, setExposure] = useState<McpExposure>(DEFAULT_MCP_EXPOSURE);
  const [description, setDescription] = useState('');
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [error, setError] = useState('');

  if (!open) return null;

  const handleSubmit = async () => {
    if (!name.trim()) return;
    setIsSubmitting(true);
    setError('');

    try {
      const body: Record<string, unknown> = {
        name,
        transport,
        isEnabled: true,
        exposure,
      };
      if (description.trim()) body.description = description.trim();

      const timeout = Number(requestTimeoutSeconds);
      if (!Number.isFinite(timeout) || timeout < 1 || timeout > 3600) {
        setError('Request timeout must be between 1 and 3600 seconds');
        setIsSubmitting(false);
        return;
      }
      body.requestTimeoutMs = Math.round(timeout * 1000);

      if (transport === 'stdio') {
        if (!command.trim()) {
          setError('Command is required');
          setIsSubmitting(false);
          return;
        }
        body.command = command.trim();
        body.args = args.trim() ? args.trim().split(/\s+/) : [];
        if (cwd.trim()) body.cwd = cwd.trim();
        body.stderrAsError = stderrAsError;

        // Parse env vars (KEY=VALUE per line)
        if (envVars.trim()) {
          const env: Record<string, string> = {};
          for (const line of envVars.split('\n')) {
            const eq = line.indexOf('=');
            if (eq > 0) {
              env[line.slice(0, eq).trim()] = line.slice(eq + 1).trim();
            }
          }
          if (Object.keys(env).length > 0) body.env = env;
        }
      } else {
        if (!serverUrl.trim()) {
          setError('Server URL is required');
          setIsSubmitting(false);
          return;
        }

        if (transport === 'streamable-http') {
          // Streamable HTTP — single endpoint URL
          body.sseUrl = serverUrl.trim().replace(/\/$/, '');
        } else {
          // SSE — derive SSE and POST URLs from the base URL
          const baseUrl = serverUrl.trim().replace(/\/sse\/?$/, '').replace(/\/$/, '');
          body.sseUrl = `${baseUrl}/sse`;
          body.postUrl = baseUrl;
        }

        if (authHeader.trim()) {
          body.headers = { Authorization: authHeader.trim() };
        }
      }

      await api.post('/mcp/servers', body);
      onAdded();
      onClose();
      // Reset form
      setName('');
      setCommand('');
      setArgs('');
      setCwd('');
      setRequestTimeoutSeconds('30');
      setStderrAsError(true);
      setServerUrl('');
      setAuthHeader('');
      setEnvVars('');
      setExposure(DEFAULT_MCP_EXPOSURE);
      setDescription('');
      setError('');
    } catch (err) {
      setError((err as Error).message);
    }

    setIsSubmitting(false);
  };

  return (
    <Portal>
    <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50">
      <div role="dialog" aria-modal="true" aria-labelledby="add-mcp-server-title" className="bg-surface-container rounded-xl shadow-xl w-full max-w-lg max-h-[90vh] overflow-y-auto mx-4 p-6">
        <div className="flex items-center justify-between mb-4">
          <h2 id="add-mcp-server-title" className="text-lg font-semibold text-on-surface">Add MCP Server</h2>
          <button aria-label="Close add server" onClick={onClose} className="p-1 text-on-surface-variant hover:text-on-surface cursor-pointer">
            <X className="w-5 h-5" />
          </button>
        </div>

        <div className="space-y-4">
          {/* Transport toggle */}
          <div>
            <label className="block text-sm font-medium text-on-surface/80 mb-1.5">Transport</label>
            <div className="flex gap-2">
              {([
                { value: 'streamable-http' as const, label: 'HTTP', desc: 'n8n, modern MCP' },
                { value: 'sse' as const, label: 'SSE', desc: 'legacy remote' },
                { value: 'stdio' as const, label: 'stdio', desc: 'local programs' },
              ] as const).map((t) => (
                <button
                  key={t.value}
                  type="button"
                  onClick={() => setTransport(t.value)}
                  className={cn(
                    'flex-1 px-3 py-2 text-sm rounded-lg border transition-colors cursor-pointer',
                    transport === t.value
                      ? 'bg-primary text-on-primary border-primary-800'
                      : 'bg-surface-container-low text-on-surface-variant border-outline-variant/10 hover:border-outline-variant/30'
                  )}
                >
                  {t.label}
                  <span className="block text-[10px] opacity-70 mt-0.5">{t.desc}</span>
                </button>
              ))}
            </div>
          </div>

          {/* Name */}
          <div>
            <label className="block text-sm font-medium text-on-surface/80 mb-1">Name</label>
            <input
              type="text"
              value={name}
              onChange={(e) => setName(e.target.value)}
              className="w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
              placeholder={transport === 'sse' ? 'e.g., n8n Workflows' : 'e.g., Brave Search'}
            />
          </div>

          {transport !== 'stdio' ? (
            <>
              {/* Server URL */}
              <div>
                <label className="block text-sm font-medium text-on-surface/80 mb-1">Server URL</label>
                <input
                  type="text"
                  value={serverUrl}
                  onChange={(e) => setServerUrl(e.target.value)}
                  className="w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm font-mono focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
                  placeholder={transport === 'streamable-http'
                    ? 'https://n8n.example.com/mcp-server/http'
                    : 'http://localhost:5678/mcp/your-path'}
                />
                {transport === 'sse' && (
                  <p className="mt-1 text-xs text-on-surface-variant">/sse is appended automatically for the SSE endpoint</p>
                )}
              </div>

              {/* Authorization header */}
              <div>
                <label className="block text-sm font-medium text-on-surface/80 mb-1">
                  Authorization Header
                  <span className="text-on-surface-variant font-normal ml-1">(optional)</span>
                </label>
                <div className="relative">
                  <input
                    type={showAuth ? 'text' : 'password'}
                    value={authHeader}
                    onChange={(e) => setAuthHeader(e.target.value)}
                    className="w-full px-3 py-2 pr-10 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm font-mono focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
                    placeholder="Bearer eyJhbGci..."
                  />
                  <button
                    type="button"
                    onClick={() => setShowAuth(!showAuth)}
                    className="absolute right-2.5 top-1/2 -translate-y-1/2 text-on-surface-variant hover:text-on-surface cursor-pointer"
                  >
                    {showAuth ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
                  </button>
                </div>
              </div>
            </>
          ) : (
            <>
              {/* Command */}
              <div>
                <label className="block text-sm font-medium text-on-surface/80 mb-1">Command</label>
                <input
                  type="text"
                  value={command}
                  onChange={(e) => setCommand(e.target.value)}
                  className="w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm font-mono focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
                  placeholder="npx"
                />
              </div>

              {/* Arguments */}
              <div>
                <label className="block text-sm font-medium text-on-surface/80 mb-1">Arguments</label>
                <input
                  type="text"
                  value={args}
                  onChange={(e) => setArgs(e.target.value)}
                  className="w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm font-mono focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
                  placeholder="-y @anthropic/brave-search-mcp"
                />
                <p className="mt-1 text-xs text-on-surface-variant">Space-separated arguments</p>
              </div>

              <label className="block text-sm text-on-surface/80">
                Working directory (optional)
                <input value={cwd} onChange={event => setCwd(event.target.value)} placeholder="Absolute folder path on the backend" className="mt-1 w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm text-on-surface" />
              </label>
              <details className="text-sm text-on-surface-variant">
                <summary className="cursor-pointer">Process settings</summary>
                <div className="space-y-3 mt-3">
                  <label className="flex items-center gap-2">
                    <input type="checkbox" checked={stderrAsError} onChange={event => setStderrAsError(event.target.checked)} />
                    Treat stderr output as an error
                  </label>
                  <p className="text-xs">Turn this off for servers such as CocoIndex that write ordinary progress logs to stderr. Process failures still report errors.</p>
                </div>
              </details>

              {/* Environment variables */}
              <div>
                <label className="block text-sm font-medium text-on-surface/80 mb-1">
                  Environment Variables
                  <span className="text-on-surface-variant font-normal ml-1">(optional)</span>
                </label>
                <textarea
                  value={envVars}
                  onChange={(e) => setEnvVars(e.target.value)}
                  rows={2}
                  className="w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm font-mono focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface resize-none"
                  placeholder={"BRAVE_API_KEY=your-key-here\nANOTHER_VAR=value"}
                />
                <p className="mt-1 text-xs text-on-surface-variant">One KEY=VALUE per line</p>
              </div>
            </>
          )}

          <label className="block text-sm text-on-surface/80">
            Description (optional)
            <input value={description} maxLength={500} onChange={event => setDescription(event.target.value)} placeholder="e.g. Search and read the product documentation" className="mt-1 w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm text-on-surface" />
            <span className="mt-1 block text-xs text-on-surface-variant">{DESCRIPTION_HELP}</span>
          </label>

          <label className="block text-sm text-on-surface/80">
            Tool exposure
            <select value={exposure} onChange={event => setExposure(event.target.value as McpExposure)} className="mt-1 w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm text-on-surface">
              {MCP_EXPOSURES.map(mode => <option key={mode} value={mode}>{EXPOSURE_LABELS[mode]}</option>)}
            </select>
            <span className="mt-1 block text-xs text-on-surface-variant">{EXPOSURE_HELP} You can change it per tool later.</span>
          </label>

          <label className="block text-sm text-on-surface/80">
            Request timeout (seconds)
            <input type="number" min="1" max="3600" value={requestTimeoutSeconds} onChange={event => setRequestTimeoutSeconds(event.target.value)} className="mt-1 w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm text-on-surface" />
          </label>

          {error && <p className="text-sm text-error">{error}</p>}

          <div className="flex justify-end gap-2 pt-2">
            <button
              onClick={onClose}
              className="px-4 py-2 text-sm text-on-surface-variant hover:text-on-surface cursor-pointer"
            >
              Cancel
            </button>
            <button
              onClick={handleSubmit}
              disabled={isSubmitting || !name.trim()}
              className="flex items-center gap-2 px-4 py-2 bg-primary text-on-primary cursor-pointer rounded-lg hover:bg-primary-dim disabled:opacity-50 text-sm"
            >
              {isSubmitting ? <Loader2 className="w-4 h-4 animate-spin" /> : <Plus className="w-4 h-4" />}
              Add & Connect
            </button>
          </div>
        </div>
      </div>
    </div>
    </Portal>
  );
}

function ServerToolList({ server }: { server: MCPServer }) {
  const serverId = server.id;
  const exposure = server.exposure ?? DEFAULT_MCP_EXPOSURE;
  const { data, isLoading } = useQuery({
    queryKey: ['mcp-tools', serverId],
    queryFn: () => api.get<{ tools: MCPTool[] }>(`/mcp/servers/${serverId}/tools`),
  });

  if (isLoading) {
    return (
      <div className="py-3 px-4 text-sm text-on-surface-variant">
        <Loader2 className="w-4 h-4 animate-spin inline mr-2" />
        Loading tools...
      </div>
    );
  }

  const tools = data?.tools || [];

  if (tools.length === 0) {
    return <p className="py-3 px-4 text-sm text-on-surface-variant">no tools available</p>;
  }

  return (
    <div className="space-y-1 px-4 py-3">
      <p className="section-label mb-2">
        available tools ({tools.length})
      </p>
      <ServerDescriptionControl serverId={serverId} serverName={server.name} description={server.description ?? ''} />
      <ServerExposureControl serverId={serverId} serverName={server.name} exposure={exposure} />
      <p className="text-xs text-on-surface-variant mb-3">
        Permissions are saved for your account, per server and tool, across sessions.
        Allow skips confirmation; Ask requests it each time. Administrative deny rules still apply.
      </p>
      <McpBulkPermissionControl serverId={serverId} toolNames={tools.map(tool => tool.name)} />
      {tools.map((tool) => (
        <div key={tool.name} className="flex items-start gap-2 px-2.5 py-1.5 bg-surface-container-low rounded-lg">
          <Wrench className="w-3.5 h-3.5 text-on-surface-variant mt-0.5 shrink-0" />
          <div>
            <p className="text-sm font-mono font-medium text-on-surface/80">{tool.name}</p>
            <p className="text-xs text-on-surface-variant leading-tight">{tool.description}</p>
            <ToolExposureControl serverId={serverId} toolName={tool.name} exposure={exposure} toolExposure={server.toolExposure ?? {}} />
            <McpToolPermissionControl serverId={serverId} toolName={tool.name} />
          </div>
        </div>
      ))}
    </div>
  );
}

export default function MCPPage() {
  const { user } = useAuth();
  const pageOn = usePageOn();
  const canManage = !!user?.isAdmin;
  const [showAdd, setShowAdd] = useState(false);
  const [showImport, setShowImport] = useState(false);
  const [showCatalog, setShowCatalog] = useState(false);
  const [editing, setEditing] = useState<string | null>(null);
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [actionLoading, setActionLoading] = useState<string | null>(null);
  const queryClient = useQueryClient();

  const { data, isLoading } = useQuery({
    queryKey: ['mcp-servers'],
    queryFn: async () => {
      try {
        return await api.get<{ servers: MCPServer[] }>('/mcp/servers');
      } catch {
        return { servers: [] };
      }
    },
    enabled: canManage,
    refetchInterval: 10000,
  });

  const { data: circuitStates } = useQuery({
    queryKey: ['mcp-circuits'],
    queryFn: async () => {
      try {
        return await api.get<{ circuits: Array<{ serverId: string; state: string; failureCount: number; cooldownRemainingMs: number }> }>('/mcp/circuit');
      } catch {
        return { circuits: [] };
      }
    },
    enabled: canManage,
    refetchInterval: 10000,
  });

  const canSeePackages = canManage && pageOn('/admin/plugins');
  const packages = useQuery({
    queryKey: PLUGIN_PACKAGES_KEY,
    queryFn: () => api.get<PluginPackageView[]>('/plugin-packages'),
    enabled: canSeePackages,
    refetchInterval: 10000,
  });
  const pluginServers = canSeePackages && Array.isArray(packages.data)
    ? packages.data.filter(pkg => pkg.manifest?.server) : [];
  const servers = (data?.servers ?? []).filter(server =>
    !server.plugin || !pluginServers.some(pkg => pkg.name === server.plugin?.package),
  );

  const toggleExpand = (id: string) => {
    setExpanded((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  };

  const handleToggle = async (id: string, currentlyEnabled: boolean) => {
    setActionLoading(id);
    try {
      await api.post(`/mcp/servers/${id}/toggle`, { enabled: !currentlyEnabled });
      queryClient.invalidateQueries({ queryKey: ['mcp-servers'] });
    } catch {}
    setActionLoading(null);
  };

  const handleConnect = async (id: string) => {
    setActionLoading(id);
    try {
      await api.post(`/mcp/servers/${id}/connect`);
      queryClient.invalidateQueries({ queryKey: ['mcp-servers'] });
    } catch {}
    setActionLoading(null);
  };

  const handleDisconnect = async (id: string) => {
    setActionLoading(id);
    try {
      await api.post(`/mcp/servers/${id}/disconnect`);
      queryClient.invalidateQueries({ queryKey: ['mcp-servers'] });
    } catch {}
    setActionLoading(null);
  };

  const handleDelete = async (id: string) => {
    if (!confirm('Delete this MCP server?')) return;
    setActionLoading(id);
    try {
      await api.delete(`/mcp/servers/${id}`);
      queryClient.invalidateQueries({ queryKey: ['mcp-servers'] });
    } catch {}
    setActionLoading(null);
  };

  const statusColor = (status: string) => {
    switch (status) {
      case 'connected':
        return 'border-tertiary/60 text-tertiary bg-tertiary-container/40';
      case 'connecting':
        return 'border-warning/60 text-warning bg-warning-container/40';
      case 'error':
        return 'border-error/60 text-error bg-error-container/40';
      default:
        return 'border-outline-variant text-on-surface-variant bg-surface-container-high';
    }
  };

  // Live glow only for an actually-active (or pending) connection.
  const statusDot = (status: string) => {
    switch (status) {
      case 'connected':
        return 'dot-ok dot-live';
      case 'connecting':
        return 'dot-warn dot-live';
      case 'error':
        return 'dot-err';
      default:
        return 'dot-idle';
    }
  };

  if (!canManage) return <PageHeader title="MCP servers" description="Only installation administrators can manage external tool servers." />;

  return (
    <div className="space-y-6">
      <PageHeader
        title="MCP servers"
        description="Connect external tools and services for Octipus agents to use through MCP."
        actions={(
          <div className="flex flex-wrap gap-2">
            <button
              onClick={() => setShowCatalog(true)}
              className="px-4 py-2 border border-outline-variant text-on-surface cursor-pointer rounded-lg hover:bg-surface-container-high"
            >
              Browse
            </button>
            <button
              onClick={() => setShowImport(true)}
              className="px-4 py-2 border border-outline-variant text-on-surface cursor-pointer rounded-lg hover:bg-surface-container-high"
            >
              Import
            </button>
            <button
              onClick={() => setShowAdd(true)}
              className="px-4 py-2 bg-primary text-on-primary cursor-pointer rounded-lg hover:bg-primary-dim flex items-center gap-2"
            >
              <Plus className="w-4 h-4" />
              Add Server
            </button>
          </div>
        )}
      />

      <div className="space-y-3 stagger">
        {pluginServers.map(pkg => <article key={pkg.name} className="rounded-lg border border-outline-variant bg-surface-container p-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="min-w-0">
              <h3 className="break-words font-medium text-on-surface">{displayText(pkg.manifest.title) || displayText(pkg.name)}</h3>
              <p className="mt-1 break-words text-xs text-on-surface-variant">
                Plugin package · {displayText(pkg.name)} {displayText(pkg.version)}
              </p>
            </div>
            <span className="text-sm text-on-surface-variant">{pkg.connected ? 'Connected' : pkg.problem ? 'Needs attention' : pkg.enabled ? 'Disconnected' : 'Disabled'}</span>
          </div>
          {pkg.problem && <p className="mt-2 break-words text-sm text-error">{displayText(pkg.problem)}</p>}
          <Link href="/admin/plugins" className="mt-2 inline-flex text-sm text-primary hover:underline">Manage plugin packages</Link>
        </article>)}
        {canSeePackages && packages.isError && <p role="status" className="text-sm text-on-surface-variant">
          Plugin server status could not be loaded. <Link href="/admin/plugins" className="text-primary underline">Open plugin packages</Link>
        </p>}
        {isLoading ? (
          <div className="bg-surface-container rounded-2xl ring-1 ring-outline-variant/10 p-8 text-center text-on-surface-variant">
            <Loader2 className="w-5 h-5 animate-spin inline mr-2" />
            Loading...
          </div>
        ) : servers.length === 0 && !pluginServers.length ? (
          <div className="bg-surface-container rounded-2xl ring-1 ring-outline-variant/10 p-8 text-center">
            <p className="text-on-surface-variant">No MCP servers configured</p>
            <p className="text-sm text-on-surface-variant mt-1">
              Choose &quot;Browse&quot; for services like Notion, Linear or GitHub, or &quot;Add Server&quot; for any other MCP server.
            </p>
          </div>
        ) : (
          servers.map((server) => (
            <div
              key={server.id}
              className={cn(
                'bg-surface-container rounded-2xl ring-1',
                server.status === 'error' ? 'ring-error/40 glow-err' : 'ring-outline-variant/10',
              )}
            >
              <div className="p-4">
                <div className="flex flex-wrap gap-3 items-center justify-between">
                  <div className="flex items-center gap-3 min-w-0">
                    <button
                      onClick={() => toggleExpand(server.id)}
                      aria-label={`Tools and permissions for ${server.name}`}
                      aria-expanded={expanded.has(server.id)}
                      className="text-on-surface-variant hover:text-on-surface shrink-0"
                    >
                      {expanded.has(server.id) ? (
                        <ChevronDown className="w-5 h-5" />
                      ) : (
                        <ChevronRight className="w-5 h-5" />
                      )}
                    </button>
                    <div className="min-w-0">
                      <div className="flex items-center gap-2">
                        <h3 className="font-medium text-on-surface truncate">{server.name}</h3>
                        <span className={cn('inline-flex items-center gap-1.5 px-1.5 py-0.5 text-[10px] font-mono border rounded-xs leading-none shrink-0', statusColor(server.status))}>
                          <span aria-hidden className={cn('dot', statusDot(server.status))} />
                          {server.status}
                        </span>
                        <span className="px-1.5 py-0.5 text-[10px] text-on-surface-variant bg-surface-container-high rounded font-mono shrink-0">
                          {server.transport}
                        </span>
                        {server.exposure && server.exposure !== DEFAULT_MCP_EXPOSURE && (
                          <span className="px-1.5 py-0.5 text-[10px] text-on-surface-variant bg-surface-container-high rounded font-mono shrink-0" title={EXPOSURE_LABELS[server.exposure]}>
                            {server.exposure}
                          </span>
                        )}
                        {server.status === 'connected' && server.toolCount > 0 && (
                          <span className="flex items-center gap-0.5 text-[10px] text-on-surface-variant shrink-0">
                            <Wrench className="w-3 h-3" />
                            {server.toolCount}
                          </span>
                        )}
                        {circuitStates?.circuits?.find?.((c: any) => c.serverId === server.id && c.state !== 'closed') && (
                          <span
                            className="px-1.5 py-0.5 text-[10px] font-medium rounded bg-amber-900/30 text-warning shrink-0"
                            title={`Circuit ${circuitStates.circuits.find((c: any) => c.serverId === server.id)?.state} — ${circuitStates.circuits.find((c: any) => c.serverId === server.id)?.failureCount} failures`}
                          >
                            circuit: {circuitStates.circuits.find((c: any) => c.serverId === server.id)?.state}
                          </span>
                        )}
                      </div>
                      <p className="mt-1 text-xs text-on-surface-variant">Standalone server</p>
                      <p className="text-xs text-on-surface-variant font-mono truncate mt-0.5">
                        {server.transport && server.transport !== 'stdio'
                          ? server.sseUrl
                          : `${server.command} ${(server.args || []).join(' ')}`}
                      </p>
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    {actionLoading === server.id ? (
                      <Loader2 className="w-4 h-4 animate-spin text-on-surface-variant" />
                    ) : (
                      <>
                        <button onClick={() => setEditing(server.id)} title={`Edit ${server.name}`} className="p-1.5 rounded-lg hover:bg-surface-container"><Pencil className="w-4 h-4" /></button>
                        <McpSignIn server={server} onChanged={() => void queryClient.invalidateQueries({ queryKey: ['mcp-servers'] })} />
                        {/* Enable/disable */}
                        <button
                          onClick={() => handleToggle(server.id, server.isEnabled)}
                          className={cn(
                            'p-1.5 rounded-lg transition-colors cursor-pointer',
                            server.isEnabled
                              ? 'text-tertiary hover:bg-tertiary-container/60'
                              : 'text-on-surface-variant hover:bg-surface-container'
                          )}
                          title={server.isEnabled ? 'Disable' : 'Enable'}
                        >
                          {server.isEnabled ? <Zap className="w-4 h-4" /> : <PowerOff className="w-4 h-4" />}
                        </button>

                        {/* Connect */}
                        {server.isEnabled && server.status !== 'connected' && server.status !== 'connecting' && (
                          <button
                            onClick={() => handleConnect(server.id)}
                            className="p-1.5 text-primary hover:bg-primary-container/60 rounded-lg cursor-pointer"
                            title="Connect"
                          >
                            <Power className="w-4 h-4" />
                          </button>
                        )}

                        {/* Disconnect */}
                        {server.status === 'connected' && (
                          <button
                            onClick={() => handleDisconnect(server.id)}
                            className="p-1.5 text-on-surface-variant hover:bg-surface-container rounded-lg cursor-pointer"
                            title="Disconnect"
                          >
                            <PowerOff className="w-4 h-4" />
                          </button>
                        )}

                        {/* Delete */}
                        <button
                          onClick={() => handleDelete(server.id)}
                          className="p-1.5 text-on-surface-variant hover:text-error hover:bg-error-container/60 rounded-lg cursor-pointer"
                          title="Delete"
                        >
                          <Trash2 className="w-4 h-4" />
                        </button>
                      </>
                    )}
                  </div>
                </div>

                {server.error && (
                  <p className="mt-2 ml-8 text-xs text-error">{server.error}</p>
                )}
              </div>

              {expanded.has(server.id) && server.status === 'connected' && (
                <div className="border-t border-outline-variant/10">
                  <CatalogPrompts server={server} />
                  <ServerToolList server={server} />
                </div>
              )}
              {expanded.has(server.id) && server.status !== 'connected' && (
                <div className="border-t border-outline-variant/10 px-4 py-3">
                  <p className="text-xs text-on-surface-variant ml-8">Connect to view available tools</p>
                </div>
              )}
            </div>
          ))
        )}
      </div>

      {editing && <ServerEditor serverId={editing} onClose={() => setEditing(null)} onSaved={() => void queryClient.invalidateQueries({ queryKey: ['mcp-servers'] })} />}
      <ImportSetup open={showImport} onClose={() => setShowImport(false)} />
      {showCatalog && <McpCatalog servers={servers} onClose={() => setShowCatalog(false)} onAdded={() => void queryClient.invalidateQueries({ queryKey: ['mcp-servers'] })} />}
      <AddServerModal
        open={showAdd}
        onClose={() => setShowAdd(false)}
        onAdded={() => queryClient.invalidateQueries({ queryKey: ['mcp-servers'] })}
      />
    </div>
  );
}
