import { useMutation, useQuery } from '@tanstack/react-query';
import { useRef, useState } from 'react';
import { api } from '@/lib/api';
import { randomUuid } from '@/lib/random-id';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { useLocalWorkspaceId } from '@/lib/workspace-context';
import { sessionHref } from '@/lib/workspace-links';
import { firstLine } from '@/lib/utils';
import type { ChatMessageData } from './message-timeline';
import { useSessionModelControls } from './session-model-controls';
import { shownRowContent } from './guest-links';
import { userMessageView } from '../../../src/shared/user-attachments';

const NOTES_LIMIT = 10_000;
const REQUEST_LIMIT = 20_000;
const KINDS = [
  ['todo', 'To-do', 'Pick it up later, or give it to a role agent.'],
  ['goal', 'Goal', 'Your companion follows this chat until the outcome is reached.'],
  ['pipeline', 'Pipeline', 'Fixed stages with approvals, started in this chat.'],
] as const;
type Kind = (typeof KINDS)[number][0];

const field = 'mt-1 w-full rounded border border-outline-variant bg-surface-container px-3 py-2 text-sm text-on-surface';

/** The to-do's notes: the request, the last answer cut to fit, and the way back. */
export function todoNotes(request: string, answer: string, link: string): string {
  const head = request.trim().slice(0, 6_000);
  const tail = `\n\nChat: ${link}`;
  const intro = '\n\nLast answer in the chat:\n';
  const room = NOTES_LIMIT - head.length - tail.length - intro.length;
  return head + (answer.trim() ? intro + answer.trim().slice(0, room) : '') + tail;
}

/** Turns a conversation into a to-do, a goal or a pipeline without retyping it. */
export function HandOver({ sessionId, messages, hasOlder, workspaceKind, running, onSend }: {
  sessionId: string;
  messages: ChatMessageData[];
  /** The chat has messages before these; its first request is read from the server. */
  hasOlder: boolean;
  workspaceKind?: string;
  running: boolean;
  /** Sends a message in this chat and closes the panel. */
  onSend: (message: string) => void;
}) {
  const workspaceId = useLocalWorkspaceId();
  const [kind, setKind] = useState<Kind>('todo');
  const [edited, setRequest] = useState<string | null>(null);
  const firstAsked = useQuery({
    queryKey: ['first-request', workspaceId, sessionId],
    queryFn: () => api.get<{ messages: Array<{ content: string; metadata?: { guest?: unknown; attachments?: unknown } | null }> }>(`/sessions/${sessionId}/messages?roles=user&limit=1`),
    enabled: hasOlder,
  });
  // A stored row is cleaned as the chat's history is; a shown message already was.
  const row = hasOlder ? firstAsked.data?.messages[0] : undefined;
  const asked = hasOlder
    ? row && userMessageView(shownRowContent(row), row.metadata?.attachments).content
    : messages.find((m) => m.role === 'user')?.content;
  const request = edited ?? asked?.trim().slice(0, REQUEST_LIMIT) ?? '';
  const [outcome, setOutcome] = useState('');
  const [criteria, setCriteria] = useState('');
  const [template, setTemplate] = useState('');
  // One key per goal, so a second try after a lost answer does not make two.
  const requestKey = useRef<{ intent: string; key: string } | null>(null);
  const answer = messages.findLast((m) => m.role === 'assistant')?.content ?? '';
  const personal = workspaceKind === 'personal';
  // Small models get no pipelines (docs/SMALL-MODELS.md).
  const small = useSessionModelControls(sessionId).data?.pipelines === false;
  const kinds = KINDS.filter(([id]) => id === 'todo' || (personal && !(id === 'pipeline' && small)));

  const templates = useQuery({
    queryKey: ['pipeline-templates'],
    queryFn: () => api.get<{ templates: Array<{ id: string; name: string }> }>('/pipelines/templates'),
    enabled: kind === 'pipeline',
  });

  const create = useMutation({
    mutationFn: async (): Promise<{ text: string; href: string; warning?: string }> => {
      if (kind === 'todo') {
        const task = await api.post<{ id: string }>('/tasks', {
          title: firstLine(request),
          notes: todoNotes(request, answer, `${window.location.origin}${sessionHref(sessionId, workspaceId)}`),
        });
        return { text: 'To-do created.', href: `/tasks?task=${task.id}` };
      }
      const acceptanceCriteria = criteria.split('\n').map((line) => line.trim()).filter(Boolean);
      const body = { title: firstLine(request), request: request.trim(), outcome: outcome.trim(), acceptanceCriteria };
      const intent = JSON.stringify(body);
      if (requestKey.current?.intent !== intent) requestKey.current = { intent, key: randomUuid() };
      const goal = await api.post<{ id: string; revision: number }>('/companion/goals', { ...body, requestKey: requestKey.current.key });
      const made = { text: 'Goal created.', href: `/companion?goal=${goal.id}` };
      try {
        await api.post(`/companion/goals/${goal.id}/adopt`, { expectedRevision: goal.revision, sessionId, purpose: outcome.trim().slice(0, 2000) });
        return made;
      } catch (err) {
        return { ...made, warning: `This chat could not be linked to it: ${err instanceof Error ? err.message : 'unknown error'}` };
      }
    },
  });

  if (create.data) {
    return (
      <div role="status" className="space-y-2 text-sm">
        <p>{create.data.text} <WorkspaceLink href={create.data.href} workspaceId={workspaceId} className="text-primary underline">Open it</WorkspaceLink></p>
        {create.data.warning && <p className="text-error">{create.data.warning}</p>}
      </div>
    );
  }

  const ready = !!request.trim() && !create.isPending
    && (kind !== 'goal' || (!!outcome.trim() && !!criteria.trim()))
    && (kind !== 'pipeline' || (!!template && !running));
  return (
    <form className="space-y-4 text-sm" onSubmit={(event) => {
      event.preventDefault();
      if (kind === 'pipeline') onSend(`Run this as a pipeline with the template "${template}". Use what we already found in this conversation.\n\n${request.trim()}`);
      else create.mutate();
    }}>
      <fieldset className="space-y-2">
        <legend className="sr-only">Turn this chat into</legend>
        {kinds.map(([id, label, help]) => (
          <label key={id} className="flex items-start gap-2">
            <input type="radio" name="hand-over" className="mt-1" checked={kind === id} onChange={() => { setKind(id); create.reset(); }} />
            <span>{label}<span className="block text-xs text-on-surface-variant">{help}</span></span>
          </label>
        ))}
      </fieldset>
      <label className="block">What should be done
        <textarea className={field} rows={4} required maxLength={REQUEST_LIMIT} value={request} onChange={(e) => setRequest(e.target.value)} />
      </label>
      {hasOlder && firstAsked.error && <p role="alert" className="text-error">This chat’s first request could not be loaded: {firstAsked.error.message}</p>}
      {kind === 'todo' && (
        <p className="text-xs text-on-surface-variant">
          The last answer and a link to this chat go into the notes.{!personal && ' Everyone in this space can read them.'}
        </p>
      )}
      {kind === 'goal' && <>
        <label className="block">Desired outcome
          <input className={field} required maxLength={4000} value={outcome} onChange={(e) => setOutcome(e.target.value)} />
        </label>
        <label className="block">How to tell it is done, one point per line
          <textarea className={field} rows={2} required maxLength={10_000} value={criteria} onChange={(e) => setCriteria(e.target.value)} />
        </label>
        <p className="text-xs text-on-surface-variant">This chat becomes the goal's work, supervised as set under Goals &amp; reports.</p>
      </>}
      {kind === 'pipeline' && <>
        <label className="block">Template
          <select className={field} required value={template} onChange={(e) => setTemplate(e.target.value)}>
            <option value="">Choose…</option>
            {templates.data?.templates?.map((t) => <option key={t.id} value={t.name}>{t.name}</option>)}
          </select>
        </label>
        {templates.error && <p role="alert" className="text-error">{templates.error.message}</p>}
        <p className="text-xs text-on-surface-variant">
          {running ? 'Wait until the current answer is finished.' : 'Sends your request as a message here. Octipus starts the pipeline and asks for the permissions it needs.'}
        </p>
      </>}
      {create.error && <p role="alert" className="text-error">{create.error.message}</p>}
      <button type="submit" disabled={!ready} className="rounded-lg bg-primary px-4 py-2 text-on-primary hover:bg-primary-dim disabled:opacity-40">
        {create.isPending ? 'Creating…' : kind === 'pipeline' ? 'Start in this chat' : kind === 'goal' ? 'Create goal' : 'Create to-do'}
      </button>
    </form>
  );
}
