'use client';

import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import Link from 'next/link';
import { useEffect, useId, useRef, useState } from 'react';
import { useParams, useSearchParams } from 'react-router-dom';
import { PageHeader } from '@/components/ui/page-header';
import { api, retryNewScope } from '@/lib/api';
import { plain, visibleText } from '@/lib/visible-text';
import type { Space } from '@/lib/workspace-context';
import '../space-pages.css';

type State = 'waiting' | 'approved' | 'running' | 'done' | 'failed' | 'unclear' | 'stopped' | 'rejected' | 'returned' | 'withdrawn' | 'expired';

interface Person { id: string; name: string | null }

interface Summary {
  id: string;
  number: number;
  connection: { id: string; name: string };
  state: State;
  stateReason: string | null;
  callsDone: number;
  callsTotal: number;
  requester: Person | null;
  createdAt: string;
  expiresAt: string;
  decidedBy: Person | null;
  decidedAt: string | null;
  finishedAt: string | null;
  resolvedAt: string | null;
}

interface Call {
  tool: string;
  /** What the server says about the tool. */
  title: string | null;
  arguments: string;
  check: { tool: string; arguments: string | null; before: string | null } | null;
  state: 'pending' | 'started' | 'done' | 'failed' | 'unclear';
  result: string | null;
}

interface Detail extends Summary {
  reason: string;
  digest: string;
  protectionLevel: number;
  replaces: number | null;
  comment: string | null;
  happened: boolean | null;
  resolvedBy: Person | null;
  resolutionNote: string | null;
  connectionState: string | null;
  obstacle: string | null;
  madeBefore: number[];
  own: boolean;
  canDecide: boolean;
  canWithdraw: boolean;
  canResolve: boolean;
  calls: Call[];
}

const buttonClass = 'inline-flex items-center gap-1.5 px-2.5 py-1 text-[12px] rounded-xs border border-outline-variant/60 text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high disabled:opacity-50 cursor-pointer';
const primaryClass = 'inline-flex items-center gap-1.5 px-2.5 py-1 text-[12px] rounded-xs bg-primary text-on-primary hover:bg-primary-dim disabled:opacity-50 cursor-pointer';
const inputClass = 'block w-full min-w-0 px-2 py-1 bg-surface-container-low border border-outline-variant rounded-xs text-[13px] text-on-surface focus:outline-none focus:border-primary';
const preClass = 'whitespace-pre-wrap [overflow-wrap:anywhere] rounded-xs border border-outline-variant/40 p-2 font-mono text-[12px] text-on-surface';
const warningClass = 'border-l-2 border-warning pl-2 text-[13px] text-on-surface';

const STATES: Record<State, string> = {
  waiting: 'waits for approval',
  approved: 'approved, not started yet',
  running: 'running',
  done: 'done',
  failed: 'failed',
  unclear: 'unclear whether it was done',
  stopped: 'stopped, not done',
  rejected: 'rejected',
  returned: 'returned with a comment',
  withdrawn: 'withdrawn',
  expired: 'expired',
};
const CALL_STATES: Record<Call['state'], string> = {
  pending: 'not sent',
  started: 'sent, no answer yet',
  done: 'done',
  failed: 'failed',
  unclear: 'sent, no answer',
};

/** The state as it is: calls that were made stay made, also if the rest is not. */
function stateOf({ state, callsDone, callsTotal }: Summary): string {
  if (!callsDone || !['approved', 'failed', 'unclear', 'stopped'].includes(state)) return STATES[state];
  const made = `${callsDone} of ${callsTotal} calls`;
  return state === 'approved' ? `approved, goes on after ${made}` : `${state} after ${made}`;
}

const when = (iso: string) => new Date(iso).toLocaleString();
const nameOf = (p: Person | null) => (p?.name ? plain(p.name) : 'a former member');

/**
 * Text of somebody else, exactly as it is: no links, no formatting, nothing hidden.
 * `whole` shows all of it at once, for what a person decides about.
 */
function Exact({ text, label, whole = false }: { text: string; label: string; whole?: boolean }) {
  const shown = visibleText(text);
  return (
    <>
      {shown.hidden && (
        <p className={warningClass}>This text has hidden or unusual characters. They are written out, such as {'\\u{202e}'}.</p>
      )}
      {shown.mixed && (
        <p className={warningClass}>A word here mixes letters of different alphabets that can look the same.</p>
      )}
      {shown.gaps && (
        <p className={warningClass}>This text has long gaps. They are written out, such as ⟨40 spaces⟩.</p>
      )}
      <pre tabIndex={0} aria-label={label} className={whole ? preClass : `max-h-[32rem] overflow-auto ${preClass}`}>{shown.text}</pre>
    </>
  );
}

function Problem({ error, onRetry, busy }: { error: Error; onRetry: () => void; busy: boolean }) {
  return (
    <div className="space-y-2">
      <p role="alert" className="text-[12px] text-error">! {plain(error.message)}</p>
      <button type="button" className={buttonClass} disabled={busy} onClick={onRetry}>Try again</button>
    </div>
  );
}

function Row({ change }: { change: Summary }) {
  return (
    <li className="px-3 py-2.5 text-[13px]">
      <Link href={`?change=${change.id}`} className="font-semibold text-primary hover:underline">
        #{change.number} in {plain(change.connection.name)}
      </Link>
      <p className="text-[12px] text-on-surface">{stateOf(change)}{change.resolvedAt && ', cleared up'}</p>
      <p className="break-words text-[12px] text-on-surface-variant">
        {nameOf(change.requester)}’s agent, {when(change.createdAt)}
        {change.state === 'waiting' && <> · expires {when(change.expiresAt)}</>}
      </p>
    </li>
  );
}

function List({ spaceId, log }: { spaceId: string; log: boolean }) {
  const q = useInfiniteQuery({
    queryKey: ['space', spaceId, 'changes', log ? 'log' : 'open'],
    queryFn: ({ pageParam }) => api.get<{ changes: Summary[]; more: boolean; canDecide: boolean }>(
      `/spaces/${spaceId}/changes?view=${log ? 'log' : 'open'}${pageParam ? `&before=${pageParam}` : ''}`,
    ),
    initialPageParam: null as number | null,
    getNextPageParam: last => (last.more ? last.changes[last.changes.length - 1].number : undefined),
    refetchInterval: 15_000,
    retry: retryNewScope,
  });
  const changes = q.data?.pages.flatMap(p => p.changes) ?? [];
  const stuck = log ? [] : changes.filter(c => c.state === 'unclear');
  return (
    <section aria-label={log ? 'Log' : 'Open'} className="space-y-2">
      <div className="flex flex-wrap gap-2">
        <Link href="?" aria-current={log ? undefined : 'page'} className={log ? buttonClass : primaryClass}>Open</Link>
        <Link href="?view=log" aria-current={log ? 'page' : undefined} className={log ? primaryClass : buttonClass}>Log</Link>
      </div>
      {stuck.map(c => (
        <p key={c.id} className={warningClass}>
          Nobody knows whether #{c.number} was done. Until an owner or editor has looked in “{plain(c.connection.name)}” and noted it,
          no other change runs there. <Link href={`?change=${c.id}`} className="text-primary underline">Clear up #{c.number}</Link>
        </p>
      ))}
      {q.isPending && <p role="status" className="text-[12px]">Loading…</p>}
      {q.error && <Problem error={q.error} busy={q.isFetching} onRetry={() => void q.refetch()} />}
      {q.data && (changes.length === 0 ? (
        <p className="text-[13px] text-on-surface-variant">
          {log ? 'Nothing has ended yet.' : 'Nothing waits here. When a member asks their agent for a change in a connected system, it appears here.'}
        </p>
      ) : (
        <ul aria-label={log ? 'Ended changes' : 'Open changes'} className="term-frame divide-y divide-outline-variant/40 rounded-xs">
          {changes.map(c => <Row key={c.id} change={c} />)}
        </ul>
      ))}
      {q.hasNextPage && (
        <button type="button" className={buttonClass} disabled={q.isFetchingNextPage} onClick={() => void q.fetchNextPage()}>Show older</button>
      )}
    </section>
  );
}

function CallView({ call, index, open }: { call: Call; index: number; open: boolean }) {
  const tool = plain(call.tool);
  const label = `Call ${index + 1}: ${tool}`;
  return (
    <li className="space-y-2 border-t border-outline-variant/40 pt-3" aria-label={label}>
      <h3 className="break-words text-[13px] font-semibold text-on-surface">
        {index + 1}. <span className="font-mono">{tool}</span>
        {!open && <span className="font-normal text-on-surface-variant"> · {CALL_STATES[call.state]}</span>}
      </h3>
      {call.title && <p className="whitespace-pre-wrap break-words text-[12px] text-on-surface-variant">The server says: {plain(call.title)}</p>}
      <p className="text-[12px] text-on-surface-variant">Exactly this is sent:</p>
      <Exact text={call.arguments} label={`Arguments of call ${index + 1}`} whole={open} />
      {call.check ? (
        <details open={open}>
          <summary className="cursor-pointer text-[12px] text-on-surface-variant">The entry when this was proposed, read with {plain(call.check.tool)}</summary>
          <div className="mt-1 space-y-1">
            <p className="text-[12px] text-on-surface-variant">Asked with:</p>
            <Exact text={call.check.arguments ?? '{}'} label={`Arguments of the check of call ${index + 1}`} whole={open} />
            <p className="text-[12px] text-on-surface-variant">Answer:</p>
            <Exact text={call.check.before ?? ''} label={`Entry before call ${index + 1}`} whole={open} />
          </div>
        </details>
      ) : (
        open && <p className={warningClass}>Nothing checks whether somebody else has changed this entry in the meantime.</p>
      )}
      {call.result !== null && (
        <>
          <p className="text-[12px] text-on-surface-variant">Answer:</p>
          <Exact text={call.result} label={`Answer to call ${index + 1}`} />
        </>
      )}
    </li>
  );
}

function Decide({ change, act, busy }: { change: Detail; act: (path: string, body?: unknown) => void; busy: boolean }) {
  const [comment, setComment] = useState('');
  const [needed, setNeeded] = useState(false);
  const field = useRef<HTMLTextAreaElement>(null);
  const id = useId();
  const decide = (decision: 'approve' | 'return' | 'reject') => {
    if (decision === 'return' && !comment.trim()) {
      setNeeded(true);
      field.current?.focus();
      return;
    }
    act('decision', { decision, digest: change.digest, ...(comment.trim() && { comment: comment.trim() }) });
  };
  return (
    <section aria-label="Decide" className="space-y-2 border-t border-outline-variant/40 pt-3">
      {change.own && <p className={warningClass}>Your own agent proposed this.</p>}
      <label htmlFor={id} className="block text-[12px] text-on-surface">Comment for {nameOf(change.requester)}</label>
      <textarea
        ref={field}
        id={id}
        rows={2}
        maxLength={2000}
        value={comment}
        aria-invalid={needed || undefined}
        aria-describedby={needed ? `${id}-needed` : undefined}
        onChange={e => { setComment(e.target.value); setNeeded(false); }}
        className={inputClass}
      />
      {needed && <p id={`${id}-needed`} role="alert" className="text-[12px] text-error">! Say what should be different.</p>}
      <div className="flex flex-wrap gap-2">
        <button type="button" className={primaryClass} disabled={busy || !!change.obstacle} onClick={() => decide('approve')}>Approve and run</button>
        <button type="button" className={buttonClass} disabled={busy} onClick={() => decide('return')}>Return with comment</button>
        <button type="button" className={buttonClass} disabled={busy} onClick={() => decide('reject')}>Reject</button>
      </div>
    </section>
  );
}

function Resolve({ change, act, busy }: { change: Detail; act: (path: string, body?: unknown) => void; busy: boolean }) {
  const [note, setNote] = useState('');
  const id = useId();
  const resolve = (happened: boolean) => act('resolve', { happened, note: note.trim() });
  return (
    <section aria-label="Clear up" className="space-y-2 border-t border-outline-variant/40 pt-3">
      <p className={warningClass}>
        Look in “{plain(change.connection.name)}” whether this was done, then note it here. It is not sent again. Until then no other change
        runs in this connection.
      </p>
      <label htmlFor={id} className="block text-[12px] text-on-surface">What you found (optional)</label>
      <textarea id={id} rows={2} maxLength={2000} value={note} onChange={e => setNote(e.target.value)} className={inputClass} />
      <div className="flex flex-wrap gap-2">
        <button type="button" className={buttonClass} disabled={busy} onClick={() => resolve(true)}>It was done</button>
        <button type="button" className={buttonClass} disabled={busy} onClick={() => resolve(false)}>It was not done</button>
      </div>
    </section>
  );
}

function ChangeView({ spaceId, changeId }: { spaceId: string; changeId: string }) {
  const qc = useQueryClient();
  const path = `/spaces/${spaceId}/changes/${changeId}`;
  const key = ['space', spaceId, 'changes', 'one', changeId];
  const heading = useRef<HTMLHeadingElement>(null);
  const q = useQuery({
    queryKey: key,
    queryFn: () => api.get<Detail>(path),
    retry: retryNewScope,
    refetchInterval: query => (['approved', 'running'].includes(query.state.data?.state ?? '') ? 2_000 : 15_000),
  });
  const run = useMutation({
    mutationFn: (v: { action: string; body?: unknown }) => api.post<Detail>(`${path}/${v.action}`, v.body),
    onSuccess: change => { qc.setQueryData(key, change); heading.current?.focus(); },
    // Somebody was faster, or it can no longer run: show how it is now.
    onSettled: () => qc.invalidateQueries({ queryKey: ['space', spaceId, 'changes'] }),
  });
  const loaded = !!q.data;
  useEffect(() => { if (loaded) heading.current?.focus(); }, [loaded]);
  const act = (action: string, body?: unknown) => run.mutate({ action, body });
  const change = q.data;
  const open = change?.state === 'waiting';
  return (
    <section aria-label="Change" className="space-y-3">
      <Link href="?" className="text-[12px] text-primary hover:underline">← All changes</Link>
      {q.isPending && <p role="status" className="text-[12px]">Loading…</p>}
      {q.error && <Problem error={q.error} busy={q.isFetching} onRetry={() => void q.refetch()} />}
      {change && (
        <>
          <h2 ref={heading} tabIndex={-1} className="break-words text-[15px] font-semibold text-on-surface focus:outline-none">
            #{change.number} in {plain(change.connection.name)}: <span aria-live="polite">{stateOf(change)}</span>
          </h2>
          <p className="break-words text-[12px] text-on-surface-variant">
            {nameOf(change.requester)}’s agent proposed this, {when(change.createdAt)}
            {open && <> · expires {when(change.expiresAt)}</>}
            {' · '}protection level {change.protectionLevel}
            {change.replaces !== null && <> · replaces #{change.replaces}</>}
          </p>
          {change.stateReason && <p className="break-words text-[13px] text-on-surface">{plain(change.stateReason)}</p>}
          {change.decidedBy && (
            <p className="break-words text-[12px] text-on-surface-variant">Decided by {nameOf(change.decidedBy)}, {change.decidedAt && when(change.decidedAt)}</p>
          )}
          {change.comment && <><p className="text-[12px] text-on-surface-variant">Comment:</p><Exact text={change.comment} label="Comment" /></>}
          {change.resolvedAt && (
            <p className="break-words text-[13px] text-on-surface">
              {nameOf(change.resolvedBy)} looked: it was {change.happened ? '' : 'not '}done.{change.resolutionNote && ` ${plain(change.resolutionNote)}`}
            </p>
          )}
          {change.state === 'approved' && change.connectionState !== 'active' && (
            <p className={warningClass}>The connection is off now. This starts when it is on again, up to an hour after the approval.</p>
          )}
          {change.obstacle && <p role="alert" className={warningClass}>This can no longer run. {plain(change.obstacle)}</p>}
          {change.madeBefore.length > 0 && (
            <p className={warningClass}>The same call was sent before, in {change.madeBefore.map(n => `#${n}`).join(', ')}.</p>
          )}
          <ol className="space-y-4">
            {change.calls.map((call, i) => <CallView key={i} call={call} index={i} open={open} />)}
          </ol>
          <div className="space-y-1 border-t border-outline-variant/40 pt-3">
            <p className="text-[12px] text-on-surface-variant">Reason, written by the agent. What counts is what is sent, above.</p>
            <Exact text={change.reason} label="Reason" whole={open} />
          </div>
          {change.canDecide && <Decide change={change} act={act} busy={run.isPending} />}
          {open && !change.canDecide && <p className="text-[12px] text-on-surface-variant">An owner or editor of this space decides about it.</p>}
          {change.canResolve && <Resolve change={change} act={act} busy={run.isPending} />}
          {change.canWithdraw && (
            <button type="button" className={buttonClass} disabled={run.isPending} onClick={() => act('withdraw')}>
              {open ? 'Withdraw' : change.callsDone ? 'Stop the other calls' : 'Stop before it starts'}
            </button>
          )}
          {run.error && <p role="alert" className="text-[12px] text-error">! {plain(run.error.message)}</p>}
        </>
      )}
    </section>
  );
}

/**
 * `/spaces/:id/changes`: the changes that agents proposed in the systems this
 * space is connected to (docs/PROJECT-CONNECTIONS.md). Owners and editors
 * approve them; every member but a guest reads them.
 */
export default function SpaceChangesPage() {
  const { id = '' } = useParams<{ id: string }>();
  const [search] = useSearchParams();
  const change = search.get('change');
  const spaceQ = useQuery({
    queryKey: ['space', id, 'name'],
    queryFn: () => api.get<Space>(`/spaces/${id}`),
    retry: retryNewScope,
  });
  return (
    <div className="space-studio mx-auto max-w-4xl space-y-5">
      <PageHeader title="Changes" description={spaceQ.data ? `In the systems ${spaceQ.data.name} is connected to` : undefined} />
      {change ? <ChangeView key={change} spaceId={id} changeId={change} /> : <List spaceId={id} log={search.get('view') === 'log'} />}
    </div>
  );
}
