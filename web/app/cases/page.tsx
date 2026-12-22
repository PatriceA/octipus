'use client';

import { keepPreviousData, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, BellRing, BriefcaseBusiness, Link2, Plus, Search, Trash2, X } from 'lucide-react';
import Link from 'next/link';
import { useId, useState } from 'react';
import { BUTTON, ErrorText, formatWhen, INPUT, LABEL, PRIMARY, browserZone, problemsOf, useDebounced } from '@/components/business/common';
import { useDirectoryView } from '@/components/business/use-directory-view';
import { businessDetailHref, useBusinessSelection } from '@/components/business/use-selection';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { cn } from '@/lib/utils';
import { useWorkspaceAccess, useWorkspaceId } from '@/lib/workspace-context';
import {
  CASE_ENTITY_VALUES,
  CASE_STATUS_VALUES,
  type CaseDetailView,
  type CaseEntityValue,
  type CaseView,
  type ContactView,
  type RecordView,
} from '../../../src/shared/business';
import '@/components/business/directory.css';

const STATUS_TITLE: Record<string, string> = { open: 'Open', waiting: 'Waiting', done: 'Done', archived: 'Archived' };
const STATUS_STYLE: Record<string, string> = {
  open: 'bg-primary-container/60 text-primary',
  waiting: 'bg-warning-container/60 text-warning',
  done: 'bg-tertiary-container/60 text-tertiary',
  archived: 'bg-surface-container-high text-on-surface-variant',
};

/**
 * Cases ("Vorgänge", docs/CASES.md): the matters of business, with what
 * belongs to each and the follow-ups that bring them back. In a space every
 * member sees the space's cases; editors change them.
 */
export default function CasesPage() {
  const workspaceId = useWorkspaceId();
  const { canWrite } = useWorkspaceAccess();
  const [status, setStatus] = useState<string>('active');
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useBusinessSelection('case');
  const [creating, setCreating] = useState(false);
  const term = useDebounced(query.trim());

  const params = new URLSearchParams();
  if (status === 'active') params.set('active', 'true');
  else if (status !== 'all') params.set('status', status);
  if (term) params.set('q', term);
  const list = useQuery({
    queryKey: ['cases', workspaceId, status, term],
    queryFn: () => api.get<CaseView[]>(`/cases?${params.toString()}`),
    placeholderData: keepPreviousData,
  });

  const isCreating = canWrite && creating;
  const inspect = isCreating || !!selected;
  const { list: listRef, inspector: inspectorRef, rememberList } = useDirectoryView(inspect, selected, isCreating);

  return (
    <div className="business-directory">
      <PageHeader title="Cases"
        actions={canWrite ? <button type="button" className={PRIMARY} onClick={event => { rememberList(event.currentTarget); setCreating(true); }}>
          <Plus className="size-4" aria-hidden />New case
        </button> : undefined}
      />
      <div className="business-directory-grid" data-inspecting={inspect || undefined}>
        <section ref={listRef} className="business-directory-list" aria-label="Case list">
          <div className="business-directory-filters">
            <label>
              <Search className="size-4" aria-hidden />
              <input className={INPUT} type="search" placeholder="Search title and summary" value={query} onChange={(e) => setQuery(e.target.value)} aria-label="Search cases" />
            </label>
            <select className={INPUT} value={status} onChange={(e) => setStatus(e.target.value)} aria-label="Filter by status">
              <option value="active">Open and waiting</option>
              {CASE_STATUS_VALUES.map((s) => <option key={s} value={s}>{STATUS_TITLE[s]}</option>)}
              <option value="all">All</option>
            </select>
          </div>
          {list.isLoading && <p role="status" className="business-directory-meta">Loading cases…</p>}
          {list.error && <ErrorText error={problemsOf(list.error)} />}
          {list.data?.length === 0 && <p className="business-directory-meta">{term || status !== 'all' ? 'No matching cases.' : 'No cases yet.'}</p>}
          <ul className="business-directory-results">
            {list.data?.map((c) => <li key={c.id}>
              <button type="button" aria-pressed={selected === c.id} className="business-directory-row"
                onClick={event => { rememberList(event.currentTarget); setSelected(c.id); }}>
                <BriefcaseBusiness className="size-4" aria-hidden />
                <span className="min-w-0">
                  <span className="business-directory-title">{c.title}</span>
                  <span className="mt-1 flex flex-wrap items-center gap-1">
                    <span className={cn('business-directory-chip', STATUS_STYLE[c.status])}>{STATUS_TITLE[c.status] ?? c.status}</span>
                    {c.kind && <span className="business-directory-meta mt-0">{c.kind}</span>}
                  </span>
                  <span className="business-directory-meta">Updated {formatWhen(c.updatedAt)}</span>
                </span>
              </button>
            </li>)}
          </ul>
        </section>
        {inspect && <section ref={inspectorRef} tabIndex={-1} className="business-directory-inspector" aria-label="Case details">
          {isCreating && <NewCase onClose={() => setCreating(false)}
            onCreated={(id) => { setCreating(false); setSelected(id); }} />}
          {selected && <div className={isCreating ? 'business-directory-detail-during-create mt-3' : undefined}>
            <CaseDetail key={selected} id={selected} canWrite={canWrite} onClose={() => setSelected(null)} />
          </div>}
        </section>}
      </div>
    </div>
  );
}

function NewCase({ onClose, onCreated }: { onClose: () => void; onCreated: (id: string) => void }) {
  const qc = useQueryClient();
  const fields = useId();
  const [title, setTitle] = useState('');
  const [kind, setKind] = useState('');
  const [summary, setSummary] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const submit = async () => {
    setBusy(true);
    setError(null);
    try {
      const created = await api.post<CaseView>('/cases', { title, ...(kind.trim() ? { kind } : {}), ...(summary.trim() ? { summary } : {}) });
      await qc.invalidateQueries({ queryKey: ['cases'] });
      onCreated(created.id);
    } catch (err) {
      setError(problemsOf(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <form className="business-directory-card space-y-3" onSubmit={(e) => { e.preventDefault(); void submit(); }}>
      <div className="flex justify-between items-center">
        <h2 className="text-sm font-semibold text-on-surface">New case</h2>
        <button type="button" onClick={onClose} aria-label="Cancel new case" className="text-on-surface-variant cursor-pointer"><X className="w-4 h-4" /></button>
      </div>
      <div>
        <label className={LABEL} htmlFor={`${fields}-title`}>Title *</label>
        <input id={`${fields}-title`} className={INPUT} value={title} onChange={(e) => setTitle(e.target.value)} required />
      </div>
      <div>
        <label className={LABEL} htmlFor={`${fields}-kind`}>Kind</label>
        <input id={`${fields}-kind`} className={INPUT} placeholder="invoice, complaint, inquiry…" value={kind} onChange={(e) => setKind(e.target.value)} />
      </div>
      <div>
        <label className={LABEL} htmlFor={`${fields}-summary`}>Summary</label>
        <textarea id={`${fields}-summary`} className={cn(INPUT, 'min-h-20')} value={summary} onChange={(e) => setSummary(e.target.value)} />
      </div>
      <ErrorText error={error} />
      <button type="submit" className={PRIMARY} disabled={busy || !title.trim()}>Create</button>
    </form>
  );
}

const caseTargets: Partial<Record<CaseEntityValue, [string, string]>> = {
  contact: ['/contacts', 'contact'], document: ['/documents', 'document'], task: ['/tasks', 'task'],
  note: ['/notes', 'note'], artifact: ['/artifacts/view', 'id'], record: ['/records', 'record'],
};

function CaseDetail({ id, canWrite, onClose }: { id: string; canWrite: boolean; onClose: () => void }) {
  const qc = useQueryClient();
  const workspaceId = useWorkspaceId();
  const statusField = useId();
  const detail = useQuery({ queryKey: ['case', id, workspaceId], queryFn: () => api.get<CaseDetailView>(`/cases/${id}`) });
  const [error, setError] = useState<string | null>(null);
  const refresh = () => Promise.all([qc.invalidateQueries({ queryKey: ['case', id] }), qc.invalidateQueries({ queryKey: ['cases'] })]);
  const act = async (fn: () => Promise<unknown>) => {
    setError(null);
    try {
      await fn();
      await refresh();
    } catch (err) {
      setError(problemsOf(err));
    }
  };

  const close = <div className="mb-2"><button type="button" className={BUTTON} onClick={onClose}>
    <ArrowLeft className="size-4" aria-hidden />Close case
  </button></div>;
  if (detail.isLoading) return <div>{close}<p role="status" className="business-directory-meta">Loading case…</p></div>;
  if (detail.error || !detail.data) return <div>{close}<ErrorText error={detail.error ? problemsOf(detail.error) : 'Case not found'} /></div>;
  const c = detail.data;
  return (
    <div>
      {close}
      <div className="business-directory-card space-y-4">
        <h2 className="text-lg font-semibold text-on-surface">{c.title}</h2>
        <div className="space-y-2">
          <EditableText label="Title" required value={c.title} disabled={!canWrite} onSave={(title) => act(() => api.patch(`/cases/${id}`, { title }))} />
          <div className="business-directory-fields">
            <div>
              <label className={LABEL} htmlFor={statusField}>Status</label>
              <select id={statusField} className={cn(INPUT, 'w-auto')} value={c.status} disabled={!canWrite} onChange={(e) => act(() => api.patch(`/cases/${id}`, { status: e.target.value }))}>
                {CASE_STATUS_VALUES.map((s) => <option key={s} value={s}>{STATUS_TITLE[s]}</option>)}
              </select>
            </div>
            <div>
              <EditableText label="Kind" value={c.kind ?? ''} disabled={!canWrite} onSave={(kind) => act(() => api.patch(`/cases/${id}`, { kind: kind || null }))} />
            </div>
          </div>
          <EditableText label="Summary" multiline value={c.summary ?? ''} disabled={!canWrite} onSave={(summary) => act(() => api.patch(`/cases/${id}`, { summary: summary || null }))} />
          {c.closedAt && <p className="text-xs text-on-surface-variant">Closed {formatWhen(c.closedAt)}</p>}
        </div>

        <section>
          <h3 className="text-sm font-semibold text-on-surface flex items-center gap-1.5 mb-2"><Link2 className="w-4 h-4" />Linked</h3>
          {c.links.length === 0 && <p className="text-sm text-on-surface-variant">Nothing linked yet.</p>}
          <ul className="space-y-1">
            {c.links.map((l) => {
              const target = caseTargets[l.entityType];
              const href = target ? `${businessDetailHref(...target, l.entityId, workspaceId)}${l.entityType === 'task' && l.detail === 'archived' ? '&list=archived' : ''}` : null;
              return (
                <li key={l.id} className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-2 rounded-lg bg-surface-container/70 p-2 text-sm">
                  <div>
                    <div className="text-on-surface">{href
                      ? <Link className="text-primary hover:underline" href={href}>{l.label}</Link>
                      : l.label}{l.detail ? <span className="text-on-surface-variant"> · {l.detail}</span> : null}</div>
                    <div className="mt-0.5 flex flex-wrap items-center gap-1.5">
                      <span className="text-xs text-on-surface-variant">{l.entityType}</span>
                      {l.role && <span className="business-directory-chip bg-surface-container-high">{l.role}</span>}
                    </div>
                  </div>
                  {canWrite && (
                    <button type="button" aria-label={`Unlink ${l.label}`} className="grid size-8 cursor-pointer place-items-center rounded-lg text-on-surface-variant hover:bg-surface-container-high hover:text-error"
                      onClick={() => act(() => api.delete(`/cases/${id}/links/${l.id}`))}>
                      <X className="size-4" aria-hidden />
                    </button>
                  )}
                </li>
              );
            })}
          </ul>
          {canWrite && <details className="mt-2">
            <summary className="w-fit cursor-pointer rounded-lg px-2 py-1 text-sm font-medium text-primary hover:bg-surface-container-high">Link an item</summary>
            <AddLink caseId={id} onLinked={refresh} />
          </details>}
        </section>

        {canWrite && <AddFollowUp caseId={id} onAdded={refresh} />}

        <ErrorText error={error} />
        {canWrite && (
          <button
            type="button"
            className={cn(BUTTON, 'text-error')}
            onClick={() => { if (window.confirm('Delete this case and its links? Linked documents, contacts and tasks stay.')) void act(async () => { await api.delete(`/cases/${id}`); onClose(); }); }}
          >
            <Trash2 className="w-4 h-4" />Delete case
          </button>
        )}
      </div>
    </div>
  );
}

/** A text that edits in place and saves on blur, when it changed. */
function EditableText({ label, value, onSave, disabled, multiline, required }: { label: string; value: string; onSave: (v: string) => void; disabled?: boolean; multiline?: boolean; required?: boolean }) {
  const [draft, setDraft] = useState(value);
  const [seen, setSeen] = useState(value);
  if (seen !== value) {
    setSeen(value);
    setDraft(value);
  }
  const id = useId();
  const save = () => {
    // A required text left empty goes back to what is stored instead of being sent.
    if (required && !draft.trim()) {
      setDraft(value);
      return;
    }
    if (draft.trim() !== value.trim()) onSave(draft.trim());
  };
  return (
    <div>
      <label className={LABEL} htmlFor={id}>{label}</label>
      {multiline
        ? <textarea id={id} className={cn(INPUT, 'min-h-20')} value={draft} disabled={disabled} onChange={(e) => setDraft(e.target.value)} onBlur={save} />
        : <input id={id} className={INPUT} value={draft} disabled={disabled} onChange={(e) => setDraft(e.target.value)} onBlur={save} />}
    </div>
  );
}

/** Pick what to link: contacts and records by search; any other entity by its id. */
function AddLink({ caseId, onLinked }: { caseId: string; onLinked: () => Promise<unknown> }) {
  const workspaceId = useWorkspaceId();
  const [entityType, setEntityType] = useState<CaseEntityValue>('contact');
  const [search, setSearch] = useState('');
  const [entityId, setEntityId] = useState('');
  const [role, setRole] = useState('');
  const [error, setError] = useState<string | null>(null);
  const searchable = entityType === 'contact' || entityType === 'record';
  const term = useDebounced(search.trim());
  const found = useQuery({
    queryKey: ['link-search', entityType, term, workspaceId],
    enabled: searchable && term.length > 0,
    placeholderData: keepPreviousData,
    queryFn: async () => {
      const q = encodeURIComponent(term);
      if (entityType === 'contact') return (await api.get<ContactView[]>(`/contacts?q=${q}&limit=10`)).map((c) => ({ id: c.id, label: c.name }));
      return (await api.get<RecordView[]>(`/records?q=${q}&limit=10`)).map((r) => ({ id: r.id, label: r.title ?? r.id }));
    },
  });
  const link = async (id: string) => {
    setError(null);
    try {
      await api.post(`/cases/${caseId}/links`, { entityType, entityId: id, ...(role.trim() ? { role } : {}) });
      setSearch('');
      setEntityId('');
      await onLinked();
    } catch (err) {
      setError(problemsOf(err));
    }
  };
  return (
    <div className="mt-3 space-y-2">
      <div className="business-directory-fields">
        <select className={cn(INPUT, 'w-auto')} value={entityType} onChange={(e) => setEntityType(e.target.value as CaseEntityValue)} aria-label="What to link">
          {CASE_ENTITY_VALUES.map((t) => <option key={t} value={t}>{t}</option>)}
        </select>
        <input className={INPUT} placeholder="role (optional)" value={role} onChange={(e) => setRole(e.target.value)} aria-label="Role" />
        {searchable
          ? <input className={INPUT} placeholder={`Search ${entityType}s`} value={search} onChange={(e) => setSearch(e.target.value)} aria-label="Find something to link" />
          : (
            <>
              <input className={INPUT} placeholder={`${entityType} id`} value={entityId} onChange={(e) => setEntityId(e.target.value)} aria-label="Id" />
              <button type="button" className={BUTTON} disabled={!entityId.trim()} onClick={() => link(entityId.trim())}>Link</button>
            </>
          )}
      </div>
      {searchable && found.data && (
        <ul className="space-y-1">
          {found.data.length === 0 && <li className="text-xs text-on-surface-variant">No match.</li>}
          {found.data.map((r) => (
            <li key={r.id}>
              <button type="button" className={cn(BUTTON, 'w-full justify-start')} onClick={() => link(r.id)}><Plus className="w-3.5 h-3.5" />{r.label}</button>
            </li>
          ))}
        </ul>
      )}
      <ErrorText error={error} />
    </div>
  );
}

/** A follow-up ("Wiedervorlage"): a task that comes back on a date. */
function AddFollowUp({ caseId, onAdded }: { caseId: string; onAdded: () => Promise<unknown> }) {
  const [title, setTitle] = useState('');
  const [remindAt, setRemindAt] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const add = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.post(`/cases/${caseId}/follow-ups`, { title, remindAt, tz: browserZone() });
      setTitle('');
      setRemindAt('');
      await onAdded();
    } catch (err) {
      setError(problemsOf(err));
    } finally {
      setBusy(false);
    }
  };
  return (
    <section>
      <h3 className="text-sm font-semibold text-on-surface flex items-center gap-1.5 mb-2"><BellRing className="w-4 h-4" />Follow-up</h3>
      <form className="business-directory-fields" onSubmit={(e) => { e.preventDefault(); void add(); }}>
        <input className={INPUT} placeholder="What to follow up on" value={title} onChange={(e) => setTitle(e.target.value)} aria-label="Follow-up" />
        <input className={cn(INPUT, 'w-auto')} type="date" value={remindAt} onChange={(e) => setRemindAt(e.target.value)} aria-label="Remind on" />
        <button type="submit" className={BUTTON} disabled={busy || !title.trim() || !remindAt}><Plus className="w-4 h-4" />Add</button>
      </form>
      <ErrorText error={error} />
    </section>
  );
}
