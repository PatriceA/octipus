import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Loader2 } from 'lucide-react';
import { useState } from 'react';
import { Modal } from '@/components/ui/modal';
import { api } from '@/lib/api';

interface FoundServer {
  name: string;
  source: string;
  /** A server of this name is already set up here (or found above). */
  exists: boolean;
  /** What was left out, by name: "variable GITHUB_TOKEN". */
  needs: string[];
  server: Record<string, unknown>;
}

interface ImportPlan {
  read: string[];
  servers: FoundServer[];
  instructions: Array<{ source: string; text: string }>;
  problems: string[];
}

type Item = { key: string; label: string; run: () => Promise<unknown> };

const BUTTON = 'rounded-lg border border-outline-variant px-4 py-2 text-on-surface hover:bg-surface-container-high disabled:opacity-40';

const noteTitle = (source: string) => `Instructions from ${source}`;

/** Takes over MCP servers and instructions from Claude Code, Codex, Cursor or OpenClaw. */
export function ImportSetup({ open, onClose }: { open: boolean; onClose: () => void }) {
  return (
    <Modal open={open} onClose={onClose} title="Import from Claude Code, Codex, Cursor or OpenClaw" maxWidth="lg">
      <ImportForm onClose={onClose} />
    </Modal>
  );
}

function ImportForm({ onClose }: { onClose: () => void }) {
  const queryClient = useQueryClient();
  const [text, setText] = useState('');
  const [pasted, setPasted] = useState<ImportPlan | null>(null);
  const [off, setOff] = useState<Set<string>>(new Set());
  const [result, setResult] = useState<Array<{ label: string; error?: string }> | null>(null);

  const found = useQuery({
    queryKey: ['import-setup'],
    queryFn: () => api.get<ImportPlan>('/onboarding/import'),
    gcTime: 0,
  });
  const read = useMutation({
    mutationFn: () => api.post<ImportPlan>('/onboarding/import', { text }),
    onSuccess: (plan) => { setPasted(plan); setOff(new Set()); },
  });
  const plan = pasted ?? found.data;

  const items: Item[] = plan ? [
    ...plan.servers.filter((s) => !s.exists).map((s) => ({
      key: `server:${s.source}:${s.name}`,
      label: s.name,
      run: () => api.post('/mcp/servers', s.server),
    })),
    ...plan.instructions.map((i) => ({
      key: `note:${i.source}`,
      label: noteTitle(i.source),
      run: async () => {
        const { note } = await api.post<{ note: { id: string } }>('/notes', {
          title: noteTitle(i.source), body: i.text, createOnly: true,
        });
        await api.patch(`/notes/${note.id}/pin`, { pinned: true });
      },
    })),
  ] : [];
  const chosen = items.filter((item) => !off.has(item.key));

  const run = useMutation({
    mutationFn: async () => {
      const done: Array<{ label: string; error?: string }> = [];
      for (const item of chosen) {
        try {
          await item.run();
          done.push({ label: item.label });
        } catch (err) {
          done.push({ label: item.label, error: err instanceof Error ? err.message : 'it could not be saved' });
        }
      }
      return done;
    },
    onSuccess: (done) => {
      setResult(done);
      void queryClient.invalidateQueries({ queryKey: ['mcp-servers'] });
    },
  });

  if (result) {
    return (
      <div className="space-y-3 text-sm" role="status">
        <ul className="space-y-1">
          {result.map((r) => (
            <li key={r.label} className={r.error ? 'text-error' : 'text-on-surface'}>
              {r.label}: {r.error ?? 'imported'}
            </li>
          ))}
        </ul>
        <p className="text-on-surface-variant">
          Imported servers are switched off. Edit each one on the MCP servers page to fill in what was left out, then switch it on.
        </p>
        <div className="flex justify-end"><button type="button" onClick={onClose} className={BUTTON}>Close</button></div>
      </div>
    );
  }

  const box = (key: string, name: string) => (
    <input
      type="checkbox"
      aria-label={name}
      className="mt-1"
      checked={!off.has(key)}
      onChange={() => setOff((prev) => {
        const next = new Set(prev);
        if (!next.delete(key)) next.add(key);
        return next;
      })}
    />
  );

  return (
    <div className="max-h-[70vh] space-y-4 overflow-auto text-sm">
      <p className="text-on-surface-variant">
        Nothing is changed until you press Import. Keys and passwords are not copied; you enter them again here. Check the
        commands before you switch a server on: it runs on the Octipus machine.
      </p>
      {found.isPending && <p role="status" className="flex items-center gap-2"><Loader2 className="h-4 w-4 animate-spin" />Looking for configurations…</p>}
      {found.error && !pasted && <p role="alert" className="text-error">{found.error.message}</p>}
      {plan && items.length === 0 && plan.servers.length === 0 && (
        <p>{pasted ? 'There are no MCP servers in this text.' : 'Nothing was found on the Octipus machine.'}</p>
      )}
      {plan && plan.servers.length > 0 && (
        <section>
          <h4 className="font-semibold">MCP servers</h4>
          <ul className="mt-2 space-y-2">
            {plan.servers.map((s) => {
              const key = `server:${s.source}:${s.name}`;
              const args = Array.isArray(s.server.args) ? s.server.args.join(' ') : '';
              return (
                <li key={key} className="flex items-start gap-2">
                  {!s.exists && box(key, s.name)}
                  <div className="min-w-0">
                    <p>{s.name} <span className="text-xs text-on-surface-variant">{s.source}{s.exists && ' · a server with this name is already here'}</span></p>
                    <p className="break-all font-mono text-xs text-on-surface-variant">{String(s.server.sseUrl ?? `${String(s.server.command)} ${args}`)}</p>
                    {!s.exists && s.needs.length > 0 && <p className="text-xs text-warning">To fill in: {s.needs.join(', ')}</p>}
                  </div>
                </li>
              );
            })}
          </ul>
        </section>
      )}
      {plan && plan.instructions.length > 0 && (
        <section>
          <h4 className="font-semibold">Instructions</h4>
          <p className="text-xs text-on-surface-variant">Each becomes a pinned note of yours. Agents see its title and look it up.</p>
          <ul className="mt-2 space-y-2">
            {plan.instructions.map((i) => (
              <li key={i.source} className="flex items-start gap-2">
                {box(`note:${i.source}`, noteTitle(i.source))}
                <details className="min-w-0">
                  <summary>{noteTitle(i.source)}</summary>
                  <pre className="mt-1 max-h-40 overflow-auto whitespace-pre-wrap text-xs text-on-surface-variant">{i.text}</pre>
                </details>
              </li>
            ))}
          </ul>
        </section>
      )}
      {plan?.problems.map((p) => <p key={p} className="text-xs text-on-surface-variant">{p}</p>)}
      <p className="text-xs text-on-surface-variant">Skills in the skill folders of Claude Code, Codex and OpenClaw on the Octipus machine need no import: they are already on the Skills page.</p>
      <details>
        <summary>The configuration is on another machine</summary>
        <label className="mt-2 block">
          Paste <code>.mcp.json</code>, <code>.claude.json</code>, <code>config.toml</code>, <code>mcp.json</code> or <code>openclaw.json</code>
          <textarea
            value={text}
            onChange={(e) => setText(e.target.value)}
            rows={5}
            className="mt-1 w-full rounded border border-outline-variant bg-surface-container px-3 py-2 font-mono text-xs"
          />
        </label>
        {read.error && <p role="alert" className="text-error">{read.error.message}</p>}
        <button type="button" disabled={!text.trim() || read.isPending} onClick={() => read.mutate()} className={`${BUTTON} mt-1`}>Read it</button>
      </details>
      <div className="flex justify-end gap-2">
        <button type="button" onClick={onClose} className={BUTTON}>Cancel</button>
        <button type="button" disabled={chosen.length === 0 || run.isPending} onClick={() => run.mutate()} className="rounded-lg bg-primary px-4 py-2 text-on-primary hover:bg-primary-dim disabled:opacity-40">
          {run.isPending ? 'Importing…' : `Import ${chosen.length}`}
        </button>
      </div>
    </div>
  );
}
