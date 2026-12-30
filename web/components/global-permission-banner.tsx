'use client';

import { CLI_QUESTION_TOOL } from '../../src/shared/cli-questions';
import { CliQuestionForm } from './cli-question-form';
import { SecretRequestForm } from './secret-request-form';

import { CheckCircle, ChevronDown, ChevronUp, Clock, ListChecks, Shield, Square, XCircle } from 'lucide-react';
import { useState } from 'react';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { type ApprovalRequest, type PermissionRequest, usePermissions } from '@/lib/permission-context';
import { useLocalWorkspaceId } from '@/lib/workspace-context';

export function GlobalPermissionBanner({ inline = false, sessionId }: { inline?: boolean; sessionId?: string | null } = {}) {
  const {
    permissions: allPermissions,
    approvals: allApprovals,
    approvePermission,
    denyPermission,
    approveApproval,
    denyApproval,
    approvalNotice,
    dismissApprovalNotice,
  } = usePermissions();

  const permissions = sessionId === undefined ? allPermissions
    : allPermissions.filter(request => !request.sessionId || request.sessionId === sessionId);
  const approvals = sessionId === undefined ? allApprovals
    : allApprovals.filter(request => !request.sessionId || request.sessionId === sessionId);

  const [expandedId, setExpandedId] = useState<string | null>(null);
  const [showQueue, setShowQueue] = useState(false);

  // Show most recent permission or approval
  const latestPermission = permissions.length > 0 ? permissions[permissions.length - 1] : null;
  const latestApproval = approvals.length > 0 ? approvals[approvals.length - 1] : null;
  // The request currently rendered in the active banner (approval wins, else
  // the latest permission) — excluded from the queue list to avoid showing it twice.
  const shownId = latestApproval?.requestId ?? latestPermission?.requestId;

  // Nothing to show
  if (!latestPermission && !latestApproval && !approvalNotice) {
    return null;
  }

  const totalCount = permissions.length + approvals.length;
  const ordinaryPermissions = permissions.filter(p => p.skillId !== CLI_QUESTION_TOOL);

  // Inline mode (rendered by a page that wants the banner anchored to
  // its own bottom edge, e.g. /chat above the prompt input). Default
  // floating mode is fixed to the viewport bottom for other surfaces.
  return (
    <div className={inline ? 'pointer-events-none' : 'fixed bottom-0 left-0 right-0 z-50 pointer-events-none'}>
      <div className="pointer-events-auto animate-slide-up">
        {approvalNotice && (
          <div role="alert" className="mx-4 mb-2 flex items-start justify-between gap-3 rounded-xs border border-error/50 bg-error-container/30 px-4 py-2 text-sm text-on-surface font-mono">
            <span>{approvalNotice}</span>
            <button onClick={dismissApprovalNotice} className="text-on-surface-variant hover:text-on-surface cursor-pointer shrink-0" title="Dismiss">
              <XCircle className="w-4 h-4" />
            </button>
          </div>
        )}

        {/* Queue control — when more than one request is pending, let the user
            review the whole queue and batch-allow permission requests instead
            of accepting the active one blind to see what's behind it. */}
        {totalCount > 1 && (
          <div className="mx-4 mb-2 rounded-xs border border-outline-variant/60 bg-surface-container overflow-hidden font-mono">
            <div className="flex items-center justify-between gap-2 px-4 py-2">
              <button
                onClick={() => setShowQueue((v) => !v)}
                className="flex items-center gap-2 text-xs text-on-surface-variant hover:text-on-surface cursor-pointer"
              >
                <ListChecks className="w-3.5 h-3.5" />
                <span className="uppercase tracking-[0.12em] font-bold">{totalCount} pending</span>
                {showQueue ? <ChevronDown className="w-3 h-3" /> : <ChevronUp className="w-3 h-3" />}
              </button>
              {ordinaryPermissions.length > 1 && (
                <button
                  onClick={() => ordinaryPermissions.forEach((p) => approvePermission(p.requestId))}
                  className="text-xs px-2 py-1 rounded-xs border border-primary/50 text-primary hover:bg-primary-container/40 cursor-pointer"
                >
                  Allow all {ordinaryPermissions.length}
                </button>
              )}
            </div>
            {showQueue && (
              <ul className="border-t border-outline-variant/40 divide-y divide-outline-variant/30 max-h-48 overflow-y-auto">
                {/* Exclude the item already shown in the active banner below
                    (approval takes priority, else the latest permission). */}
                {permissions.filter((p) => p.requestId !== shownId).map((p) => (
                  <li key={p.requestId} className="flex items-center justify-between gap-2 px-4 py-1.5 text-xs">
                    <span className="truncate text-on-surface-variant">
                      <span className="font-medium">{p.skillId}</span>
                      {' · '}
                      {p.action}
                    </span>
                    <span className="flex items-center gap-1 shrink-0">
                      <button disabled={p.skillId === CLI_QUESTION_TOOL} onClick={() => approvePermission(p.requestId)} className="text-primary hover:opacity-80 cursor-pointer" title="Allow">
                        <CheckCircle className="w-3.5 h-3.5" />
                      </button>
                      <button onClick={() => denyPermission(p.requestId)} className="text-error hover:opacity-80 cursor-pointer" title="Deny">
                        <XCircle className="w-3.5 h-3.5" />
                      </button>
                    </span>
                  </li>
                ))}
                {approvals.filter((a) => a.requestId !== shownId).map((a) => (
                  <li key={a.requestId} className="flex items-center justify-between gap-2 px-4 py-1.5 text-xs">
                    <span className="truncate text-on-surface-variant">{a.summary || a.question}</span>
                    <button onClick={() => denyApproval(a.requestId)} className="text-error hover:opacity-80 cursor-pointer shrink-0" title="Dismiss">
                      <XCircle className="w-3.5 h-3.5" />
                    </button>
                  </li>
                ))}
              </ul>
            )}
          </div>
        )}

        {/* Show approval banner if one is pending (approvals take priority) */}
        {latestApproval && (
          <ApprovalBanner
            key={latestApproval.requestId}
            approval={latestApproval}
            autoOpen={inline}
            totalCount={totalCount}
            isExpanded={expandedId === latestApproval.requestId}
            onToggleExpand={() => setExpandedId(
              expandedId === latestApproval.requestId ? null : latestApproval.requestId
            )}
            onApprove={(response) => {
              approveApproval(latestApproval.requestId, response);
              setExpandedId(null);
            }}
            onDeny={() => {
              denyApproval(latestApproval.requestId);
              setExpandedId(null);
            }}
          />
        )}

        {/* Show permission banner if no approval is pending, or if there's also a permission */}
        {latestPermission && !latestApproval && (
          <PermissionBanner
            key={latestPermission.requestId}
            permission={latestPermission}
            totalCount={totalCount}
            isExpanded={expandedId === latestPermission.requestId}
            onToggleExpand={() => setExpandedId(
              expandedId === latestPermission.requestId ? null : latestPermission.requestId
            )}
            onAllow={(resolution) => {
              approvePermission(latestPermission.requestId, resolution);
              setExpandedId(null);
            }}
            onDeny={() => {
              denyPermission(latestPermission.requestId);
              setExpandedId(null);
            }}
          />
        )}
      </div>
    </div>
  );
}

/** Says which workspace a request comes from when that is not the selected one. */
function OtherWorkspace({ request }: { request: PermissionRequest | ApprovalRequest }) {
  const selected = useLocalWorkspaceId();
  if (!request.workspaceId || !request.workspaceName || request.workspaceId === selected) return null;
  return <p className="px-4 pt-2 text-xs text-on-surface-variant" data-testid="request-workspace">
    in {request.workspaceName}
    {request.sessionId && <>{' · '}<WorkspaceLink className="text-primary underline" href={`/chat?session=${encodeURIComponent(request.sessionId)}`} workspaceId={request.workspaceId}>Open session</WorkspaceLink></>}
  </p>;
}

function PermissionBanner({
  permission,
  totalCount,
  isExpanded,
  onToggleExpand,
  onAllow,
  onDeny,
}: {
  permission: PermissionRequest;
  totalCount: number;
  isExpanded: boolean;
  onToggleExpand: () => void;
  onAllow: (resolution?: string) => void;
  onDeny: () => void;
}) {
  if (permission.skillId === CLI_QUESTION_TOOL) return (
    <div className="mx-4 mb-4 rounded-xs border border-warning/40 bg-surface-container shadow-lg">
      <CliQuestionForm args={permission.args} onSubmit={onAllow} onCancel={onDeny} />
    </div>
  );
  const isRecovery = permission.skillId === 'action_recovery';
  const isPipelineResume = isRecovery && permission.action === 'replay_pipeline';
  const argsEntries = permission.args
    ? Object.entries(permission.args).filter(([, v]) => v != null && String(v).length > 0)
    : [];

  return (
    <div className="mx-4 mb-4 rounded-xs border border-warning/40 bg-surface-container glow-warn overflow-hidden font-mono">
      <OtherWorkspace request={permission} />
      <div className="flex flex-wrap items-center justify-end gap-y-2 px-4 py-3 sm:flex-nowrap sm:justify-between">
        <div className="flex w-full items-center gap-3 min-w-0 sm:mr-3 sm:w-auto sm:flex-1">
          <div className="shrink-0 w-8 h-8 rounded-xs border border-warning/40 bg-warning-container/40 flex items-center justify-center text-warning">
            <span aria-hidden className="dot dot-warn dot-live" />
            <Shield className="sr-only w-4 h-4" />
          </div>
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-2">
              <span className="text-[12px] font-bold uppercase tracking-[0.12em] text-warning">{isPipelineResume ? 'Resume pipeline' : isRecovery ? 'Review uncertain outcome' : 'permission request'}</span>
              {totalCount > 1 && (
                <span className="text-[10px] text-on-surface-variant bg-surface-container-highest border border-outline-variant/60 px-1.5 py-0.5 rounded-xs">
                  +{totalCount - 1} more
                </span>
              )}
            </div>
            <p className="text-sm text-on-surface-variant truncate">
              <span className="font-mono font-medium">{permission.skillId}</span>
              {' \u00B7 '}
              <span className="font-mono">{isPipelineResume ? 'Includes replay permission for all earlier actions' : isRecovery ? 'Check earlier effects before continuing' : permission.action}</span>
            </p>
          </div>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          {!isRecovery && argsEntries.length > 0 && (
            <button
              onClick={onToggleExpand}
              className="flex items-center gap-1 px-2 py-1 text-xs text-on-surface-variant hover:text-on-surface rounded-xs hover:bg-surface-container-highest transition-colors cursor-pointer"
            >
              {isExpanded ? <ChevronDown className="w-3 h-3" /> : <ChevronUp className="w-3 h-3" />}
              Details
            </button>
          )}
          <button
            onClick={() => onAllow()}
            className="flex items-center gap-1 px-3 py-1.5 text-[13px] font-semibold bg-primary text-on-primary rounded-xs hover:bg-primary-dim transition-colors cursor-pointer"
          >
            <CheckCircle className="w-4 h-4" /> {isPipelineResume ? 'Approve resume' : 'Allow'}
          </button>
          <button
            onClick={onDeny}
            className="flex items-center gap-1 px-3 py-1.5 text-[13px] font-semibold border border-error/50 text-error bg-error-container/30 rounded-xs hover:bg-error-container/60 transition-colors cursor-pointer"
          >
            <XCircle className="w-4 h-4" /> Deny
          </button>
        </div>
      </div>

      {/* Expandable details */}
      {(isExpanded || isRecovery) && argsEntries.length > 0 && (
        <div className="border-t border-outline-variant/10 px-4 py-3 bg-surface-container-low">
          <div className="space-y-1 max-h-[50vh] overflow-y-auto">
            {argsEntries.map(([key, value]) => (
              <div key={key} className="flex gap-2 text-xs">
                <span className="font-mono text-on-surface-variant shrink-0">{key}:</span>
                <span className="font-mono text-on-surface whitespace-pre-wrap break-words">{typeof value === 'object' ? JSON.stringify(value, null, 2) : String(value)}</span>
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function ApprovalBanner({
  autoOpen,
  approval,
  totalCount,
  isExpanded,
  onToggleExpand,
  onApprove,
  onDeny,
}: {
  autoOpen: boolean;
  approval: ApprovalRequest;
  totalCount: number;
  isExpanded: boolean;
  onToggleExpand: () => void;
  onApprove: (response?: string) => void;
  onDeny: () => void;
}) {
  const [response, setResponse] = useState('');
  if (approval.secret) return (
    <div className="mx-4 mb-4 rounded-xs border border-warning/40 bg-surface-container shadow-lg">
      <SecretRequestForm autoOpen={autoOpen} requestId={approval.requestId} secret={approval.secret} workspaceName={approval.workspaceName} onDeny={onDeny} />
    </div>
  );
  const freeQuestion = approval.kind === 'question' && !approval.options?.length;
  return (
    <div className="mx-4 mb-4 rounded-xs border border-warning/40 bg-surface-container glow-warn overflow-hidden font-mono">
      <OtherWorkspace request={approval} />
      <div className="flex flex-wrap items-center justify-end gap-y-2 px-4 py-3 sm:flex-nowrap sm:justify-between">
        <div className="flex w-full items-center gap-3 min-w-0 sm:mr-3 sm:w-auto sm:flex-1">
          <div className="shrink-0 w-8 h-8 rounded-xs border border-warning/40 bg-warning-container/40 flex items-center justify-center text-warning">
            <span aria-hidden className="dot dot-warn dot-live" />
            <Clock className="sr-only w-4 h-4" />
          </div>
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-2">
              <span className="text-[12px] font-bold uppercase tracking-[0.12em] text-warning">approval request</span>
              {totalCount > 1 && (
                <span className="text-[10px] text-on-surface-variant bg-surface-container-highest border border-outline-variant/60 px-1.5 py-0.5 rounded-xs">
                  +{totalCount - 1} more
                </span>
              )}
            </div>
            <p className="text-sm text-on-surface-variant truncate">{approval.summary}</p>
          </div>
        </div>

        <div className="flex items-center gap-2 shrink-0">
          {approval.question && (
            <button
              onClick={onToggleExpand}
              className="flex items-center gap-1 px-2 py-1 text-xs text-on-surface-variant hover:text-on-surface rounded-xs hover:bg-surface-container-highest transition-colors cursor-pointer"
            >
              {isExpanded ? <ChevronDown className="w-3 h-3" /> : <ChevronUp className="w-3 h-3" />}
              Details
            </button>
          )}

          {approval.options?.length ? (
            <>
              {approval.options.map((option, i) => (
                <button
                  key={i}
                  onClick={() => onApprove(option)}
                  className="px-3 py-1.5 text-[13px] font-medium bg-surface-container-highest border border-outline-variant/60 rounded-xs hover:border-primary/50 hover:bg-surface-container-high text-on-surface transition-colors cursor-pointer"
                >
                  {option}
                </button>
              ))}
              <button
                onClick={onDeny}
                className="flex items-center gap-1 px-3 py-1.5 text-[13px] font-semibold border border-error/50 text-error bg-error-container/30 rounded-xs hover:bg-error-container/60 transition-colors cursor-pointer"
              >
                <Square className="w-3 h-3" /> Stop
              </button>
            </>
          ) : freeQuestion ? (
            <button onClick={onDeny} className="px-3 py-1.5 text-sm text-error">Pause</button>
          ) : (
            <>
              <button
                onClick={() => onApprove()}
                className="flex items-center gap-1 px-3 py-1.5 text-[13px] font-semibold bg-primary text-on-primary rounded-xs hover:bg-primary-dim transition-colors cursor-pointer"
              >
                <CheckCircle className="w-4 h-4" /> Approve
              </button>
              <button
                onClick={onDeny}
                className="flex items-center gap-1 px-3 py-1.5 text-[13px] font-semibold border border-error/50 text-error bg-error-container/30 rounded-xs hover:bg-error-container/60 transition-colors cursor-pointer"
              >
                <Square className="w-3 h-3" /> Stop
              </button>
            </>
          )}
        </div>
      </div>

      {approval.kind === 'question' && <div className="border-t border-outline-variant/10 px-4 py-3 space-y-2">
        <p className="text-sm text-on-surface">{approval.question}</p>
        {freeQuestion && <form className="space-y-2" onSubmit={event => { event.preventDefault(); if (response.trim()) onApprove(response.trim()); }}>
          <label className="block text-sm">Your decision
            <textarea value={response} onChange={event => setResponse(event.target.value)} maxLength={4000}
              className="mt-1 block w-full rounded border border-outline-variant p-2 bg-surface" />
          </label>
          <button type="submit" disabled={!response.trim()} className="px-3 py-1.5 rounded bg-primary text-on-primary disabled:opacity-50">Submit decision</button>
        </form>}
      </div>}
      {/* Expandable details */}
      {isExpanded && approval.question && approval.kind !== 'question' && (
        <div className="border-t border-outline-variant/10 px-4 py-3 bg-surface-container-low">
          <p className="text-sm text-on-surface">{approval.question}</p>
        </div>
      )}
    </div>
  );
}
