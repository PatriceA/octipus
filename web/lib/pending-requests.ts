/**
 * What is waiting for the user, in the small form the tray menu and the
 * quick-ask panel show it. Both let you approve only what they show in full:
 * a request with more to read is opened in the app instead.
 */
import { CLI_QUESTION_TOOL } from '../../src/shared/cli-questions';
import type { NeedsYouItem } from '../../src/shared/companion-threads';
import type { ApprovalRequest, PermissionRequest } from './permission-context';

export interface Waiting {
  id: string;
  kind: 'permission' | 'approval' | 'thread';
  /** What is asked, in one line. */
  title: string;
  detail: string[];
  /** Offered only when `title` and `detail` are all of it. */
  canApprove: boolean;
  /** Stopping needs no reading; a question has no yes or no. */
  canDeny: boolean;
  sessionId?: string;
  workspaceId?: string;
  goalId?: string;
}

export const MAX_TITLE = 80;
export const MAX_LINES = 3;
export const MAX_LINE = 80;

// Controls, zero-width and direction marks can make a line read as something else.
// eslint-disable-next-line no-control-regex -- finding them is the point
const HIDDEN = /[\u0000-\u0008\u000b-\u001f\u007f-\u009f\u00ad\u061c\u200b-\u200f\u2028-\u202e\u2060-\u2069\ufeff]/g;

const clip = (text: string, max: number) => (text.length > max ? `${text.slice(0, max - 1)}…` : text);

/** `title` and `text` cut to size, and whether nothing was lost doing it. */
function fit(title: string, text: string): { title: string; detail: string[]; whole: boolean } {
  const lines = text.split('\n').filter((line) => line.trim() !== '');
  const whole = !`${title}\n${text}`.match(HIDDEN) && !title.includes('\n') && title.length <= MAX_TITLE
    && lines.length <= MAX_LINES && lines.every((line) => line.length <= MAX_LINE);
  const clean = (line: string, max: number) => clip(line.replace(HIDDEN, ' ').replace(/\s/g, ' '), max);
  return { title: clean(title, MAX_TITLE), detail: lines.slice(0, MAX_LINES).map((line) => clean(line, MAX_LINE)), whole };
}

export function waitingPermission(request: PermissionRequest): Waiting {
  const question = request.skillId === CLI_QUESTION_TOOL;
  // Recovering an uncertain action asks you to check its effects first.
  const recovery = request.skillId === 'action_recovery';
  const args = Object.entries(request.args ?? {})
    .filter(([, value]) => value != null && String(value).length > 0)
    .map(([key, value]) => `${key}: ${typeof value === 'object' ? JSON.stringify(value) : String(value)}`)
    .join('\n');
  const { title, detail, whole } = fit(question ? 'A question for you' : `${request.skillId} · ${request.action}`, question ? '' : args);
  return {
    id: request.requestId, kind: 'permission', title, detail,
    canApprove: whole && !question && !recovery, canDeny: !question,
    sessionId: request.sessionId, workspaceId: request.workspaceId,
  };
}

export function waitingApproval(request: ApprovalRequest): Waiting {
  // A choice, a free answer or a key is given in the app.
  const gate = !request.secret && (request.kind ?? 'gate') === 'gate';
  const summary = request.summary || request.question;
  const { title, detail, whole } = fit(summary, request.question === summary ? '' : request.question);
  return {
    id: request.requestId, kind: 'approval', title, detail,
    canApprove: whole && gate && !request.options?.length, canDeny: gate,
    sessionId: request.sessionId, workspaceId: request.workspaceId,
  };
}

/** A thread of the Needs you list with no request to answer here: read and answered in the app. */
export function waitingThread(item: NeedsYouItem): Waiting {
  const { title, detail } = fit(item.title, item.activity);
  return {
    id: item.id, kind: 'thread', title, detail, canApprove: false, canDeny: false,
    sessionId: item.sessionId ?? undefined, workspaceId: item.workspaceId,
    goalId: item.sessionId ? undefined : item.id,
  };
}
