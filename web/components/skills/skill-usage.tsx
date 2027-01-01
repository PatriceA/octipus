import { useState } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { api } from '@/lib/api';
import { cn } from '@/lib/utils';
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
  const { activeWorkspace } = useWorkspace();
  const query = useQuery({
    queryKey: ['skill-usage', sessionId ?? 'defaults', activeWorkspace?.id],
    queryFn: () => api.get<{ skills: SkillChoice[]; workspaceId: string | null }>(`/skills/usage${sessionId ? `?sessionId=${encodeURIComponent(sessionId)}` : ''}`),
    enabled: !!sessionId || open,
  });
  // A chat counts in its own workspace, and an old one may be in none.
  const workspaceId = activeWorkspace?.kind !== 'personal' ? undefined
    : sessionId ? query.data?.workspaceId ?? undefined : activeWorkspace.id;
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
          {' '}A choice counts once you save it, for new turns and agents. Selected skills also apply to subagents when relevant.
        </p>
        {running && <p className="text-xs text-on-surface-variant">A turn is running. Its current agents keep their existing selection.</p>}
        <input aria-label="Filter skill selection" value={search} onChange={event => setSearch(event.target.value)}
          placeholder="Find a skill…" className="w-full px-2 py-1.5 border border-outline-variant bg-surface rounded-lg" />
        {query.isPending && <p role="status">Loading skills…</p>}
        {query.isError && <p role="alert" className="text-error">{query.error.message} <button type="button" onClick={() => void query.refetch()}>Retry</button></p>}
        <div className="divide-y divide-outline-variant/60">
          {skills.filter(skill => `${skill.name} ${skill.description}`.toLowerCase().includes(search.toLowerCase())).map(skill => (
            <SkillRow key={`${sessionId}:${workspaceId}:${skill.id}`} skill={skill} sessionId={sessionId} workspaceId={workspaceId} />
          ))}
          {query.data && !skills.length && <p className="py-2 text-on-surface-variant">No skills available.</p>}
        </div>
      </div>}
    </section>
  );
}

/** One skill: passing through the list only drafts a choice, Save makes it count. */
function SkillRow({ skill, sessionId, workspaceId }: { skill: SkillChoice; sessionId?: string; workspaceId?: string }) {
  const client = useQueryClient();
  const { workspaces } = useWorkspace();
  const choice: Choice = skill.mode === 'always' && !skill.alwaysEverywhere ? 'workspace' : skill.mode;
  const [draft, setDraft] = useState<Choice>();
  const save = useMutation({
    mutationFn: (next: Choice) => api.patch('/skills/usage',
      next === 'workspace' ? { skillId: skill.id, mode: 'always', sessionId, workspaceId } : { skillId: skill.id, mode: next, sessionId }),
    onSuccess: async (_, next) => {
      await client.invalidateQueries({ queryKey: ['skill-usage'] });
      setDraft(current => current === next ? undefined : current);
    },
  });
  const others = workspaces.filter(own => own.id !== workspaceId && skill.alwaysWorkspaceIds.includes(own.id));
  const idle = draft === undefined || save.isPending;
  return (
    <div className="py-2">
      <div className="flex items-center justify-between gap-3">
        <div className="min-w-0">
          <label htmlFor={`skill-mode-${skill.id}`} className="font-medium">{skill.name}{!skill.available && ' (unavailable)'}</label>
          <p className="text-xs text-on-surface-variant line-clamp-2">{skill.description}</p>
          {others.length > 0 && <p className="text-xs text-on-surface-variant">Always on in {others.map(own => own.name).join(', ')}</p>}
        </div>
        <div className="flex max-w-[50%] min-w-0 flex-wrap items-center justify-end gap-2">
          <select id={`skill-mode-${skill.id}`} value={draft ?? choice}
            onChange={event => {
              const next = event.target.value as Choice;
              if (!save.isPending) save.reset();
              setDraft(next === choice && !save.isPending ? undefined : next);
            }}
            className="min-w-0 max-w-full border border-outline-variant bg-surface px-2 py-1.5 rounded-lg">
            <option value="automatic">Automatic</option>
            {(skill.workspaceId === null || choice === 'always') && <option value="always" disabled={!skill.available}>Always</option>}
            {(workspaceId || choice === 'workspace') && <option value="workspace" disabled={!skill.available}>{skill.alwaysEverywhere ? 'Always in this workspace only (replaces Always)' : 'Always in this workspace'}</option>}
            {sessionId && <option value="session" disabled={!skill.available}>This session</option>}
          </select>
          {/* It stays while it has the focus, which would else fall to the page. */}
          {(draft !== undefined || !save.isIdle) && <button type="button" aria-disabled={idle} aria-label={`${save.isPending ? 'Saving' : draft === undefined ? 'Saved' : 'Save'} ${skill.name}`}
            onClick={() => { if (!idle) save.mutate(draft); }} onBlur={() => { if (draft === undefined) save.reset(); }}
            className={cn('rounded-lg px-3 py-1.5', idle ? 'text-on-surface-variant cursor-default' : 'bg-primary text-on-primary cursor-pointer')}>
            {save.isPending ? 'Saving…' : draft === undefined ? 'Saved' : 'Save'}
          </button>}
        </div>
      </div>
      {save.isError && <p role="alert" className="mt-1 text-error">{save.error.message}</p>}
    </div>
  );
}
