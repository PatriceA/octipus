import type { WorkspaceRun } from '../../../src/shared/workspace-desk';
import { usePermissions } from '@/lib/permission-context';
import { SessionLink } from './session-link';

/** Only offer a decision when the current workspace identifies the session.
 * The answer goes to its actual approval request, never through chat. */
export function CompanionApproval({ sessions, workspaceId, close }: {
  sessions: WorkspaceRun[];
  workspaceId: string;
  close: () => void;
}) {
  const { approvals, approveApproval, denyApproval, approvalNotice } = usePermissions();
  const gate = approvals.find(request => (request.kind === undefined || request.kind === 'gate') && !request.secret &&
    (!request.workspaceId || request.workspaceId === workspaceId) &&
    sessions.some(session => session.id === request.sessionId));
  const session = sessions.find(item => item.id === gate?.sessionId);
  if (!gate || !session) return null;
  return <section key={gate.requestId} aria-label="Session approval" className="space-y-2 rounded-xl border border-outline-variant bg-surface-container-low p-3 text-sm [overflow-wrap:anywhere]">
    <div className="font-semibold">Approval requested by{' '}
      <SessionLink href={`/chat?session=${encodeURIComponent(session.id)}`} onClick={close} className="text-primary underline">
        {session.title}
      </SessionLink>
    </div>
    {gate.summary && gate.summary !== gate.question && <p>{gate.summary}</p>}
    <p className="whitespace-pre-wrap">{gate.question}</p>
    <div className="flex flex-wrap gap-2">
      {gate.options?.length ? gate.options.map((option, index) =>
        <button type="button" className="rounded-lg border border-outline px-3 py-2" key={index}
          onClick={() => approveApproval(gate.requestId, option)}>{option}</button>)
        : <button type="button" className="rounded-lg bg-primary px-3 py-2 text-on-primary"
          onClick={() => approveApproval(gate.requestId)}>Approve</button>}
      <button type="button" className="rounded-lg border border-outline px-3 py-2"
        onClick={() => denyApproval(gate.requestId)}>Decline</button>
    </div>
    {approvalNotice && <p role="alert">{approvalNotice}</p>}
  </section>;
}
