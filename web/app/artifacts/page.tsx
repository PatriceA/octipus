'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Columns2, ExternalLink, Trash2 } from 'lucide-react';
import Link from 'next/link';
import { useState } from 'react';
import { useDesktopPanes } from '@/components/desktop/panes';
import { api } from '@/lib/api';
import { useWorkspaceAccess, useWorkspaceId } from '@/lib/workspace-context';

interface Artifact {
  id: string;
  slug: string;
  title: string;
  type: string;
  visibility: string;
  updatedAt: string;
  embedUrl: string;
  outerUrl: string;
}

interface HostMeta {
  mode:
    | { mode: 'subdomain'; host: string; proto: string }
    | { mode: 'path-prefix'; pathPrefix: string };
}

export default function ArtifactsPage() {
  const workspaceId = useWorkspaceId();
  const desktop = useDesktopPanes();
  const { canWrite } = useWorkspaceAccess();
  const canEdit = !desktop || canWrite;
  const qc = useQueryClient();
  const [confirmId, setConfirmId] = useState<string | null>(null);

  const list = useQuery({
    queryKey: ['artifacts', workspaceId],
    queryFn: () => api.get<{ artifacts: Artifact[] }>('/artifacts'),
  });
  const meta = useQuery({
    queryKey: ['artifacts', '_meta', workspaceId],
    queryFn: () => api.get<HostMeta>('/artifacts/_meta'),
  });

  const del = useMutation({
    mutationFn: (id: string) => api.delete(`/artifacts/${id}`),
    onSuccess: () => {
      setConfirmId(null);
      qc.invalidateQueries({ queryKey: ['artifacts'] });
    },
  });

  if (list.isLoading) return <div className="p-6">Loading…</div>;
  if (list.error) return <div className="p-6 text-error">Failed to load artifacts</div>;

  const items = list.data?.artifacts ?? [];
  const mode = meta.data?.mode;

  return (
    <div className="p-6">
      <header className="mb-6 flex flex-wrap items-center justify-between gap-3">
        <div>
          {desktop ? <h1 className="text-2xl font-semibold tracking-tight text-on-surface">Prototypes &amp; apps</h1>
            : <h1 className="flex items-center gap-2 text-base font-semibold lowercase">
            <span><span className="text-outline">octi:</span><span className="text-on-surface">~/artifacts</span><span className="text-primary font-bold"> $</span><span aria-hidden className="term-caret" /></span>
            <span className="rounded-sm border border-primary/40 bg-primary/10 px-1.5 py-0.5 text-[10px] font-semibold uppercase tracking-wider text-primary">
              BETA
            </span>
          </h1>}
          {mode && (
            <p className="mt-1 text-xs text-on-surface-variant">
              {mode.mode === 'subdomain'
                ? `Hosting at ${mode.proto}://${mode.host}/a/<slug>`
                : `Hosting locally at ${mode.pathPrefix}/a/<slug> — set artifacts.host in Settings → Configuration → Live Artifacts to use a subdomain.`}
            </p>
          )}
        </div>
        {canEdit && <Link
          href="/artifacts/new"
          className="rounded-xs bg-primary px-4 py-2 text-sm text-on-primary hover:bg-primary-dim"
        >
          New artifact
        </Link>}
      </header>

      {items.length === 0 ? (
        <p className="text-on-surface-variant">
          No artifacts yet — create one or have an agent build one with the{' '}
          <code className="rounded bg-surface-container px-1">create_live_artifact</code> tool.
        </p>
      ) : (
        <ul className="divide-y divide-[#262626] rounded-md border border-[#262626]">
          {items.map((a) => (
            <li
              key={a.id}
              className="flex items-center justify-between gap-3 p-4 hover:bg-surface-container"
            >
              <div className="min-w-0 flex-1">
                <Link
                  href={`/artifacts/view?id=${a.id}`}
                  className="text-base font-medium hover:underline"
                >
                  {a.title}
                </Link>
                <div className="mt-1 text-xs text-on-surface-variant">
                  {a.type} · {a.visibility} · /{a.slug}
                </div>
              </div>
              <span className="text-xs text-on-surface-variant">
                {new Date(a.updatedAt).toLocaleString()}
              </span>
              {desktop?.canOpen(`/artifacts/view?id=${a.id}`) && <button type="button"
                aria-label={`Open ${a.title} beside`} title="Open beside" onClick={() => desktop.open(`/artifacts/view?id=${a.id}`)}
                className="rounded p-1 text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface"><Columns2 size={16} aria-hidden /></button>}
              <a
                href={a.outerUrl}
                target="_blank"
                rel="noreferrer"
                className="rounded p-1 text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface"
                title="Open hosted page"
              >
                <ExternalLink className="h-4 w-4" />
              </a>
              {canEdit && (confirmId === a.id ? (
                <span className="flex items-center gap-2 text-xs">
                  <span className="text-error">Delete?</span>
                  <button
                    onClick={() => del.mutate(a.id)}
                    className="rounded-xs border border-error/50 bg-error-container/60 px-2 py-1 text-error hover:bg-error-container"
                  >
                    Yes
                  </button>
                  <button
                    onClick={() => setConfirmId(null)}
                    className="rounded border border-[#262626] px-2 py-1 hover:bg-surface-container-high"
                  >
                    No
                  </button>
                </span>
              ) : (
                <button
                  onClick={() => setConfirmId(a.id)}
                  className="rounded p-1 text-on-surface-variant hover:bg-error-container/60 hover:text-error"
                  title="Delete"
                >
                  <Trash2 className="h-4 w-4" />
                </button>
              ))}
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}
