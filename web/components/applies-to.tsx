import { useWorkspace, useWorkspaceId } from '@/lib/workspace-context';

/** Where something of the user applies, in the same words on every page; null is every workspace. */
export function useAppliesTo(): (id: string | null) => string {
  const workspaceId = useWorkspaceId();
  const { workspaces } = useWorkspace();
  return id => id === null ? 'All workspaces' : id === workspaceId ? 'This workspace' : `Only in ${workspaces.find(own => own.id === id)?.name ?? 'another workspace'}`;
}

export function AppliesTo({ id }: { id: string | null }) {
  const where = useAppliesTo();
  return <span className="border border-outline-variant px-2 py-0.5 rounded-full text-xs text-on-surface-variant"
    title={id === null ? 'Used in every workspace' : 'Used only in this one workspace'}>{where(id)}</span>;
}

/** Every workspace, or one of the user's own; a shared space cannot be chosen. */
export function AppliesToSelect({ id, value, disabled, onChange, className, label }: {
  id?: string; value: string | null; disabled?: boolean; onChange: (workspaceId: string | null) => void; className?: string; label?: string;
}) {
  const where = useAppliesTo();
  const { workspaces } = useWorkspace();
  const known = value === null || workspaces.some(own => own.id === value);
  return <select id={id} aria-label={label} value={value ?? ''} disabled={disabled} onChange={event => onChange(event.target.value || null)} className={className}>
    <option value="">{where(null)}</option>
    {workspaces.map(own => <option key={own.id} value={own.id}>{where(own.id)}</option>)}
    {!known && value !== null && <option value={value}>{where(value)}</option>}
  </select>;
}
