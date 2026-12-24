'use client';

import { useQuery } from '@tanstack/react-query';
import { ExternalLink, Loader2 } from 'lucide-react';
import { useState } from 'react';
import { Modal } from '@/components/ui/modal';
import { api } from '@/lib/api';
import { issueUrl, problemLine, recentProblems, redact, SECURITY_POLICY_URL } from '@/lib/problem-report';
import { isDesktop } from '@/lib/tauri-backend';
import type { HealthStatus } from '@/lib/types/settings';

interface Run { status: string; role: string; model: string; createdAt: string; error?: string | null }
interface Model { provider: string; modelId: string; isDefault: boolean }

const DAY_MS = 24 * 60 * 60 * 1000;
const field = 'w-full bg-surface-container-low border border-outline-variant rounded-md px-3 py-2 text-[13px] text-on-surface focus:outline-none focus:border-primary';

/** What the draft says about this installation. A source that does not answer is said so. */
async function collect(): Promise<string> {
  const seen = recentProblems();
  const page = window.location.pathname;
  const [health, models, runs] = await Promise.all([
    api.get<HealthStatus>('/health/detailed').catch(() => null),
    api.get<{ models: Model[] }>('/models').catch(() => null),
    api.get<{ agents: Run[] }>('/agents?limit=50&offset=0').catch(() => null),
  ]);
  const model = models?.models.find(m => m.isDefault);
  const failing = Object.entries(health?.health ?? {}).filter(([, s]) => s.status === 'unhealthy' || s.status === 'degraded');
  const failed = (runs?.agents ?? []).filter(r => r.status === 'failed' && Date.now() - Date.parse(r.createdAt) < DAY_MS).slice(0, 5);
  const list = (title: string, lines: string[]) => ['', `${title}:`, ...(lines.length ? lines.map(l => `- ${l}`) : ['- none'])];
  return [
    `Octipus: ${health?.version ?? 'unknown'} (${isDesktop() ? 'desktop app' : 'web app'})`,
    `Browser: ${navigator.userAgent}`,
    `Page: ${redact(page)}`,
    `Default model: ${model ? problemLine([model.provider, model.modelId].filter(Boolean).join(' ')) : 'unknown'}`,
    ...(failing.length ? [`Services with problems: ${failing.map(([name, s]) => `${name} (${s.status})`).join(', ')}`] : []),
    ...list('Errors in this window', seen),
    ...(runs ? list('Failed runs in the last 24 hours', failed.map(r => problemLine(`${r.role} on ${r.model}: ${r.error || 'no error text'}`)))
      : ['', 'Failed runs in the last 24 hours: could not be read']),
  ].join('\n');
}

/** The "Report a problem" dialog: a draft the person edits and submits on GitHub. */
export function ReportProblem({ onClose }: { onClose: () => void }) {
  const [title, setTitle] = useState('');
  const [description, setDescription] = useState('');
  const [edited, setEdited] = useState<string | null>(null);
  const { data } = useQuery({ queryKey: ['problem-report'], queryFn: collect, staleTime: 0, gcTime: 0, refetchOnWindowFocus: false });
  const details = edited ?? data;
  const { url, cut } = issueUrl(title.trim(), description.trim(), details ?? '');
  const ready = !!title.trim() && details !== undefined;

  return (
    <Modal open onClose={onClose} title="Report a problem" maxWidth="lg">
      <div className="space-y-3 max-h-[75vh] overflow-y-auto">
        <p className="text-[13px] text-on-surface-variant">
          This drafts an issue on GitHub. Octipus sends nothing itself: you submit it there, with your own account.
          Issues are public, so check the text first.
        </p>
        <label className="block text-[12px] text-on-surface-variant">
          Title
          <input value={title} onChange={e => setTitle(e.target.value)} maxLength={200} className={field} />
        </label>
        <label className="block text-[12px] text-on-surface-variant">
          What happened, and what did you expect?
          <textarea value={description} onChange={e => setDescription(e.target.value)} maxLength={3000} rows={4} className={field} />
        </label>
        {details === undefined
          ? <p role="status" className="flex items-center gap-2 text-[13px] text-on-surface-variant"><Loader2 className="w-3.5 h-3.5 animate-spin" /> Collecting details…</p>
          : (
            <label className="block text-[12px] text-on-surface-variant">
              Details (keys, addresses and ids are removed; delete anything else you do not want to share)
              <textarea value={details} onChange={e => setEdited(e.target.value)} rows={8} spellCheck={false} className={`${field} font-mono text-[11px]`} />
            </label>
          )}
        {cut && <p role="status" className="text-[12px] text-on-surface-variant">The text is too long for a link, so its end will be left out.</p>}
        <div className="flex flex-wrap items-center justify-between gap-3">
          <a href={SECURITY_POLICY_URL} target="_blank" rel="noopener noreferrer" className="text-[12px] text-primary underline">
            Security problem? Report it privately
          </a>
          {ready
            ? (
              <a href={url} target="_blank" rel="noopener noreferrer" onClick={onClose} className="inline-flex items-center gap-2 rounded-lg bg-primary px-3 py-2 text-[13px] text-on-primary">
                Continue on GitHub <ExternalLink className="w-3.5 h-3.5" />
              </a>
            )
            : <button type="button" disabled className="rounded-lg bg-primary px-3 py-2 text-[13px] text-on-primary opacity-50">Continue on GitHub</button>}
        </div>
      </div>
    </Modal>
  );
}
