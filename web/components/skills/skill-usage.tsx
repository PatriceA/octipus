import { useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { api } from '@/lib/api';
import { useWorkspace } from '@/lib/workspace-context';

type Mode = 'automatic' | 'always' | 'session';
/** `workspace`: Always, in the chats of the selected workspace only. */
type Choice = Mode | 'workspace';
interface SkillChoice {
  id: string;
  name: string;
  description: string;
  /** What counts here. */
  mode: Mode;
  available: boolean;
  /** The one workspace the skill itself applies to. */
  workspaceId: string | null;
  alwaysEverywhere: boolean;
  alwaysWorkspaceIds: string[];
}

/** Shared control for personal defaults and the active conversation's overrides. */
export function SkillUsage({ sessionId, running = false }: { sessionId?: string; running?: boolean }) {
  const [open, setOpen] = useState(false);
  const [search, setSearch] = useState('');
  const client = useQueryClient();
  const { activeWorkspace, workspaces } = useWorkspace();
  const choiceOf = (skill: SkillChoice): Choice =>
    skill.mode === 'always' && !skill.alwaysEverywhere ? 'workspace' : skill.mode;
  const query = useQuery({
    queryKey: ['skill-usage', sessionId ?? 'defaults', activeWorkspace?.id],
    queryFn: () => api.get<{ skills: SkillChoice[]; workspaceId: string | null }>(`/skills/usage${sessionId ? `?sessionId=${encodeURIComponent(sessionId)}` : ''}`),
    enabled: !!sessionId || open,
  });
  // A chat counts in its own workspace, and an old one may be in none.
  const workspaceId = activeWorkspace?.kind !== 'personal' ? undefined
    : sessionId ? query.data?.workspaceId ?? undefined : activeWorkspace.id;
  const save = useMutation({
    mutationFn: ({ skillId, choice }: { skillId: string; choice: Choice }) => api.patch('/skills/usage',
      choice === 'workspace' ? { skillId, mode: 'always', sessionId, workspaceId } : { skillId, mode: choice, sessionId }),
    onSuccess: async () => { await client.invalidateQueries({ queryKey: ['skill-usage'] }); },
  });
  const skills = query.data?.skills ?? [];
  const pinned = skills.filter(skill => skill.mode !== 'automatic').length;
  return (
    <section className={sessionId ? "text-sm" : "rounded-xl border border-outline-variant text-sm"}>
      {!sessionId && <button type="button" aria-expanded={open} onClick={() => setOpen(value => !value)}
        className="w-full px-3 py-2 text-left text-on-surface hover:bg-surface-container">
        {open ? '▾' : '▸'} Skills {query.data ? `· ${pinned} selected` : ''}
      </button>}
      {(sessionId || open) && <div className={sessionId ? "space-y-3" : "px-3 pb-3 space-y-3"}>
        <p className="text-xs text-on-surface-variant">
          {sessionId
            ? 'Always applies to all chats, or to those of this workspace. This session loads the skill here only. Automatic lets the agent choose for this chat.'
            : 'Always loads the full skill in all your chats, or in those of this workspace. Automatic lets the agent select it as needed. Choose skills for a single session from its chat.'}
          {' '}Changes apply to new turns and agents. Selected skills also apply to subagents when relevant.
        </p>
        {running && <p className="text-xs text-on-surface-variant">A turn is running. Its current agents keep their existing selection.</p>}
        <input aria-label="Filter skill selection" value={search} onChange={event => setSearch(event.target.value)}
          placeholder="Find a skill…" className="w-full px-2 py-1.5 border border-outline-variant bg-surface rounded-lg" />
        {query.isPending && <p role="status">Loading skills…</p>}
        {query.isError && <p role="alert" className="text-error">{query.error.message} <button type="button" onClick={() => void query.refetch()}>Retry</button></p>}
        {save.isError && <p role="alert" className="text-error">{save.error.message}</p>}
        <div className="divide-y divide-outline-variant/60">
          {skills.filter(skill => `${skill.name} ${skill.description}`.toLowerCase().includes(search.toLowerCase())).map(skill => {
            const choice = choiceOf(skill);
            const others = workspaces.filter(own => own.id !== workspaceId && skill.alwaysWorkspaceIds.includes(own.id));
            return (
            <div key={skill.id} className="flex items-center justify-between gap-3 py-2">
              <div className="min-w-0">
                <label htmlFor={`skill-mode-${skill.id}`} className="font-medium">{skill.name}{!skill.available && ' (unavailable)'}</label>
                <p className="text-xs text-on-surface-variant line-clamp-2">{skill.description}</p>
                {others.length > 0 && <p className="text-xs text-on-surface-variant">Always on in {others.map(own => own.name).join(', ')}</p>}
              </div>
              <select id={`skill-mode-${skill.id}`} value={choice} disabled={save.isPending}
                onChange={event => save.mutate({ skillId: skill.id, choice: event.target.value as Choice })}
                className="min-w-0 max-w-[50%] border border-outline-variant bg-surface px-2 py-1.5 rounded-lg">
                <option value="automatic">Automatic</option>
                {(skill.workspaceId === null || choice === 'always') && <option value="always" disabled={!skill.available}>Always</option>}
                {(workspaceId || choice === 'workspace') && <option value="workspace" disabled={!skill.available}>{skill.alwaysEverywhere ? 'Always in this workspace only (replaces Always)' : 'Always in this workspace'}</option>}
                {sessionId && <option value="session" disabled={!skill.available}>This session</option>}
              </select>
            </div>
            );
          })}
          {query.data && !skills.length && <p className="py-2 text-on-surface-variant">No skills available.</p>}
        </div>
      </div>}
    </section>
  );
}
