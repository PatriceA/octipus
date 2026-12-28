import { useQuery } from '@tanstack/react-query';
import { workspaceModelOptionsSchema, workspaceProjectSchema, type WorkspaceProject, type WorkspaceRepo } from '../../src/shared/workspace-project';
import { api } from '@/lib/api';

export const projectPath = (workspaceId: string) => `/me/workspaces/${encodeURIComponent(workspaceId)}/project`;

export const projectQuery = (workspaceId: string) => ({
  queryKey: ['workspace-project', workspaceId] as const,
  queryFn: async (): Promise<WorkspaceProject> => workspaceProjectSchema.parse(await api.get(projectPath(workspaceId))),
  retry: false,
  // Another device or window may have changed it.
  staleTime: 0,
});

/** What a workspace can choose for its models, and what applies where it chooses nothing. */
export function useWorkspaceModelOptions(workspaceId: string) {
  return useQuery({
    queryKey: ['workspace-model-options', workspaceId],
    queryFn: async () => workspaceModelOptionsSchema.parse(await api.get(`/me/workspaces/${encodeURIComponent(workspaceId)}/model-options`)),
    retry: false,
    // The general settings are changed on other pages.
    staleTime: 0,
  });
}

/** The setup of one of the user's own workspaces; null for a workspace that has none, such as a space. */
export function useWorkspaceProject(workspaceId: string | null) {
  return useQuery({ ...projectQuery(workspaceId ?? ''), enabled: workspaceId !== null });
}

/** A repository's name, with its folder when another one has the same name. */
export const repoLabel = (repo: WorkspaceRepo, all: readonly WorkspaceRepo[]) =>
  all.some(other => other.name === repo.name && other.rootPath !== repo.rootPath) ? `${repo.name} (${repo.rootPath})` : repo.name;

export const folderName = (path: string) => path.replace(/\\/g, '/').split('/').filter(Boolean).pop() ?? path;
