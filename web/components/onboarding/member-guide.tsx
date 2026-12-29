'use client';

import { useQuery } from '@tanstack/react-query';
import Link from 'next/link';
import { useEffect, useRef } from 'react';
import { firstTasks } from '../../../src/shared/onboarding/first-tasks';
import { useWorkspaceProject } from '@/hooks/useWorkspaceProject';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { useModules, usePageOn } from '@/lib/modules';
import { onboardingQuery, workspaceChatModel } from '@/lib/onboarding';
import { promptHref } from '@/lib/prompt-link';
import { useWorkspace } from '@/lib/workspace-context';
import { inWorkspace } from '@/lib/workspace-links';

const primary = 'inline-flex rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary hover:bg-primary-dim';
const secondary = 'text-sm text-primary underline';
const myModels = '/settings?tab=my-models';

/** Everyday guidance for signed-in members. It reads access without changing settings. */
export function MemberGuide() {
  const { user } = useAuth();
  const { activeWorkspace, personalWorkspace, isLoading: workspaceLoading } = useWorkspace();
  const pageOn = usePageOn();
  const { data: modules } = useModules();
  const { data: state, error, isFetching, isPending, dataUpdatedAt, errorUpdatedAt, refetch } = useQuery({
    ...onboardingQuery, enabled: !workspaceLoading, staleTime: 0,
  });
  const project = useWorkspaceProject(personalWorkspace?.id ?? null);
  const override = project.isSuccess ? workspaceChatModel(project.data) : undefined;
  const chatAssigned = override?.available ?? (!error && state?.models.chatAssigned === true);
  const needsModel = project.isSuccess && !override && !error && state?.models.chatAssigned === false;
  const modelAccess = useQuery({
    queryKey: ['onboarding', 'model-access', user?.id],
    queryFn: () => api.get<{ installModels?: boolean }>('/auth/me', { once: true }),
    enabled: needsModel && user?.installModels === undefined,
    networkMode: 'always',
    retry: false,
  });
  const pending = isFetching || project.isFetching || modelAccess.isFetching;
  const headingRef = useRef<HTMLHeadingElement>(null);
  const rechecking = useRef(false);
  useEffect(() => {
    if (!pending && rechecking.current) {
      rechecking.current = false;
      headingRef.current?.focus();
    }
  }, [dataUpdatedAt, errorUpdatedAt, pending, project.dataUpdatedAt, project.errorUpdatedAt]);

  const checking = workspaceLoading || isPending || (!!personalWorkspace && project.isPending) || modelAccess.isLoading;
  const chatPageAvailable = !!personalWorkspace && pageOn('/chat');
  const canChat = chatPageAvailable && chatAssigned && !project.isError;
  const installModels = modelAccess.data?.installModels ?? user?.installModels;
  const personalOnly = installModels === false;
  const personalHref = (href: string) => personalWorkspace && activeWorkspace?.kind !== 'personal'
    ? inWorkspace(href, personalWorkspace.id) : href;
  const tasks = canChat && state
    ? firstTasks({ ...state, models: { ...state.models, chatAssigned }, mailbox: pageOn('/email') && pageOn('/calendar') ? state.mailbox : null }, [])
    : [];
  const heading = checking ? 'Checking chat access'
    : override?.available === false ? 'The workspace chat model is unavailable'
      : canChat ? 'Try your first task'
        : error || project.isError ? 'Chat access could not be checked'
          : needsModel ? 'Chat needs a model' : 'Chat is unavailable';

  return <section aria-label="Getting started guide" data-testid="onboarding" className="space-y-5 rounded-2xl border border-outline-variant/60 bg-surface-container p-4 sm:p-6">
    <div className="space-y-2">
      <h2 ref={headingRef} tabIndex={-1} className="text-lg font-semibold">{heading}</h2>
      {checking ? <p role="status" className="text-sm text-on-surface-variant">Checking what your account can use…</p>
        : override?.available === false ? <p role="alert" className="text-sm text-error">{override.reason || 'The model selected for this workspace cannot be used.'} Open <Link href={personalHref('/workspace-setup')} className="underline">Workspace setup</Link> to change its model.</p>
          : canChat ? <p className="text-sm text-on-surface-variant">{override ? 'Your workspace has a chat model assigned.' : 'Your account has a chat model assigned.'} Open a draft and edit it before sending.</p>
            : error || project.isError ? <p role="alert" className="text-sm text-error">Octipus could not read your current setup. Check your connection and recheck chat access. {error?.message ?? project.error?.message}</p>
              : needsModel ? <p className="text-sm text-on-surface-variant">
              {personalOnly
                ? 'Your account uses its own models. Add a model in My models and select the everyday lane, then recheck chat access.'
                : installModels === true
                  ? 'Ask your Octipus administrator to give your account a chat model. If you have your own provider credentials, you can assign a personal model to the everyday lane in My models.'
                  : 'If you have provider credentials, add a personal model in My models and assign it to the everyday lane. Your Octipus administrator can confirm your account’s model access.'}
            </p>
              : <p className="text-sm text-on-surface-variant">Ask your Octipus administrator to check that you have a personal workspace and access to chat.</p>}
    </div>
    <Link href="/onboarding?view=examples" className="block rounded-xl bg-surface-container-low p-4 hover:bg-surface-container">
      <span className="block text-sm font-semibold text-primary underline">Try a sample task in finance, office work or another area</span>
      <span className="mt-1 block text-sm text-on-surface-variant">Explore fictional data and check the expected answer even without chat access.</span>
    </Link>
    {tasks.length > 0 && <ul aria-label="First tasks" className="grid gap-2 sm:grid-cols-2">
      {tasks.map((task) => <li key={task.id}>
        <Link href={personalHref(promptHref(task.prompt))} className="block h-full rounded-xl border border-outline-variant/60 p-3 hover:border-primary">
          <span className="block text-sm font-semibold">{task.title}</span>
          <span className="mt-1 block text-xs text-on-surface-variant">{task.prompt}</span>
        </Link>
      </li>)}
    </ul>}
    <div className="flex flex-wrap items-center gap-3">
      {chatPageAvailable && !checking && !needsModel && <Link href={personalHref('/chat?new=1')} className={primary}>{canChat ? 'Ask something else' : 'Open chat'}</Link>}
      {!checking && needsModel && <Link href={myModels} className={personalOnly ? primary : secondary}>My models</Link>}
      {!canChat && !checking && <button type="button" className="rounded-full border border-outline-variant px-4 py-2 text-sm disabled:opacity-50"
        disabled={pending} onClick={() => {
          rechecking.current = true;
          void refetch();
          if (personalWorkspace) void project.refetch();
          if (needsModel && user?.installModels === undefined) void modelAccess.refetch();
        }}>
        {pending ? 'Checking chat access…' : 'Recheck chat access'}
      </button>}
    </div>
    <div className="space-y-2 border-t border-outline-variant/60 pt-4">
      <h3 className="text-sm font-semibold">Personal setup</h3>
      <ul className="flex flex-wrap gap-x-4 gap-y-2">
        <li><Link href="/settings?tab=integrations" className={secondary}>Accounts &amp; services</Link></li>
        {personalWorkspace && modules?.enabled.includes('mail') && <li><Link href={personalHref('/settings?tab=mailboxes')} className={secondary}>Mailboxes</Link></li>}
        {modules?.enabled.includes('channels') && <li><Link href="/settings?tab=channels" className={secondary}>Channels</Link></li>}
        {personalWorkspace && <li><Link href={personalHref('/workspace-setup')} className={secondary}>Workspace setup</Link></li>}
        {personalWorkspace && <li><Link href={personalHref('/onboarding?view=personal')} className={secondary}>Personal setup guide</Link></li>}
      </ul>
      {personalWorkspace && <p className="text-xs text-on-surface-variant">Use the workspace switcher on the Desktop to create or switch workspaces.</p>}
    </div>
  </section>;
}
