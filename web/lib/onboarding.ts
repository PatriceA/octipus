import type { OnboardingState } from '../../src/shared/onboarding/types';
import type { WorkspaceProject } from '../../src/shared/workspace-project';
import { api } from './api';

export async function readOnboarding(): Promise<OnboardingState> {
  const state = await api.get<OnboardingState>('/onboarding', { once: true });
  if (typeof state?.isAdmin !== 'boolean' || typeof state.models?.chatAssigned !== 'boolean' || !state.heartbeat) {
    throw new Error('The server did not return the current setup status.');
  }
  return { ...state, progress: state.progress ?? {} };
}

export const onboardingQuery = { queryKey: ['onboarding'], queryFn: readOnboarding, networkMode: 'always', retry: false } as const;

/** Ordinary chat first uses the workspace's general role model, then its everyday primary. */
export function workspaceChatModel(project: WorkspaceProject | undefined) {
  const primary = project?.models.filter((model) => model.slot === 'primary');
  return primary?.find((model) => model.scope === 'role' && model.name === 'general')
    ?? primary?.find((model) => model.scope === 'topic' && model.name === 'everyday');
}
