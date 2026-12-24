import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CalendarClock } from 'lucide-react';
import { useEffect, useState } from 'react';
import { describeCron, SchedulePicker } from '@/components/schedule-picker';
import { api } from '@/lib/api';

interface Hook {
  id: string;
  name: string;
  action: string;
  actionConfig: { notifyMessage?: string; agentPrompt?: string };
  triggerConfig: { cronExpression?: string; scheduledAt?: string; proposal?: { sessionId: string; reason: string } };
  isEnabled: boolean;
  nextRunAt?: string;
}

/**
 * A schedule the agent offered in this conversation (`propose_schedule`,
 * docs/HOOKS.md "Proposed schedules"). It exists switched off; only the
 * button here, or Hooks & Tasks, switches it on. `refreshKey` changes when the
 * session answered.
 */
export function ScheduleProposal({ sessionId, refreshKey }: { sessionId: string; refreshKey: number }) {
  const { data, refetch } = useQuery({
    queryKey: ['schedule-proposal', sessionId],
    queryFn: () => api.get<{ hooks: Hook[] }>('/hooks'),
  });
  useEffect(() => { if (refreshKey) void refetch(); }, [refetch, refreshKey]);
  const hook = data?.hooks?.find((h) => !h.isEnabled && h.triggerConfig?.proposal?.sessionId === sessionId);
  return hook ? <ProposalCard key={hook.id} hook={hook} /> : null;
}

function ProposalCard({ hook }: { hook: Hook }) {
  const client = useQueryClient();
  const [cron, setCron] = useState(hook.triggerConfig.cronExpression ?? '');
  const [at, setAt] = useState<string | null>(hook.triggerConfig.scheduledAt ?? null);
  const [editing, setEditing] = useState(false);
  const [done, setDone] = useState<string | null>(null);

  const answer = useMutation({
    mutationFn: async (accept: boolean) => {
      if (!accept) {
        await api.delete(`/hooks/${hook.id}`);
        return 'Not scheduled.';
      }
      if (at && Date.parse(at) <= Date.now()) throw new Error('This time has passed. Change it first.');
      const saved = await api.patch<Hook & { error?: string }>(`/hooks/${hook.id}`, {
        isEnabled: true,
        triggerConfig: at ? { scheduledAt: at } : { cronExpression: cron },
        maxExecutions: at ? 1 : null,
      });
      // A hook that is gone answers 200 with an error.
      if (saved.error) throw new Error('This proposal is no longer there.');
      return `Scheduled: ${hook.name}.${saved.nextRunAt ? ` Next run ${new Date(saved.nextRunAt).toLocaleString()}.` : ''}`;
    },
    onSuccess: (message) => {
      setDone(message);
      void client.invalidateQueries({ queryKey: ['hooks'] });
    },
  });

  if (done) {
    return (
      <p role="status" className="mx-4 my-1 rounded-lg border border-outline-variant/20 px-3 py-2 text-xs text-on-surface-variant">
        {done} <a href="/hooks" className="text-primary hover:underline">Hooks &amp; Tasks</a>
      </p>
    );
  }

  const agent = hook.action === 'spawn_agent';
  const when = at ? `Once, ${new Date(at).toLocaleString()}` : describeCron(cron);
  return (
    <section aria-label="Schedule this job?" className="mx-4 my-1 space-y-2 rounded-lg border border-outline-variant/40 bg-surface-container px-3 py-2 text-sm">
      <h3 className="flex items-center gap-2 font-semibold text-on-surface">
        <CalendarClock className="h-4 w-4 shrink-0 text-primary" />Schedule this job? {hook.name}
      </h3>
      <p className="text-on-surface-variant">{hook.triggerConfig.proposal?.reason}</p>
      <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-xs text-on-surface-variant">
        <dt>When</dt>
        <dd className="text-on-surface">
          {when}{!at && ' (server time)'}{' '}
          <button type="button" onClick={() => setEditing((v) => !v)} aria-expanded={editing} className="text-primary underline">Change</button>
        </dd>
        <dt>{agent ? 'Task' : 'Message'}</dt>
        <dd className="max-h-24 overflow-auto whitespace-pre-wrap break-words text-on-surface">{hook.actionConfig.agentPrompt ?? hook.actionConfig.notifyMessage}</dd>
        <dt>Result</dt>
        <dd>To your notifications</dd>
        <dt>Permissions</dt>
        <dd>{agent ? 'An agent run with your tool permissions; it can cost model usage' : 'None: it only sends you this message'}</dd>
      </dl>
      {editing && (
        <SchedulePicker
          value={cron}
          onChange={(value) => { setCron(value); setAt(null); }}
          scheduledAt={at}
          onScheduledAtChange={setAt}
        />
      )}
      {answer.error && <p role="alert" className="text-xs text-error">{answer.error.message}</p>}
      <div className="flex gap-2">
        <button type="button" disabled={answer.isPending || (!at && !cron)} onClick={() => answer.mutate(true)}
          className="rounded-lg bg-primary px-3 py-1 text-on-primary hover:bg-primary-dim disabled:opacity-50">Schedule</button>
        <button type="button" disabled={answer.isPending} onClick={() => answer.mutate(false)}
          className="rounded-lg border border-outline-variant px-3 py-1 text-on-surface hover:bg-surface-container-high disabled:opacity-50">No thanks</button>
      </div>
    </section>
  );
}
