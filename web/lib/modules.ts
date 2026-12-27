import { useQuery } from '@tanstack/react-query';
import { MODULES } from '../../src/modules';
import type { ModulesResponse, ModuleView } from '../../src/shared/modules';
import { type CapabilityView, capabilityOfPage } from '../../src/shared/capabilities';
import { api } from './api';

export type { ModuleView, ModulesResponse, ProtectionStatus } from '../../src/shared/modules';

export const modulesKey = ['modules'] as const;
export const modulesQuery = { queryKey: modulesKey, queryFn: () => api.get<ModulesResponse>('/modules') };

/** What is on (docs/MODULES.md): the launcher and Settings → Features read it. */
export function useModules(enabled = true) {
  return useQuery({ ...modulesQuery, enabled, staleTime: 60_000 });
}

const under = (pathname: string, page: string) => pathname === page || pathname.startsWith(`${page}/`);

/** The module whose page `pathname` is, when that module is off. */
export function offModuleFor(pathname: string, modules: readonly ModuleView[] | undefined): ModuleView | undefined {
  return modules?.find((m) => !m.on && m.pages.some((page) => under(pathname, page)));
}

/** Is `pathname` a page of some module (from the declarations the build ships with)? */
export function isModulePage(pathname: string): boolean {
  return MODULES.some((m) => m.pages.some((page) => under(pathname, page)));
}

/**
 * Whether a page may be linked to. Until `/api/modules` has answered (or
 * when it fails), a module's page counts as off: it appears once known to be
 * on instead of flashing in and out.
 */
export function usePageOn(): (href: string) => boolean {
  const modules = useModules();
  return (href: string) => {
    const path = href.split('?')[0];
    if (!modules.data) return !isModulePage(path) && !capabilityOfPage(path);
    return offModuleFor(path, modules.data.modules) === undefined && offCapabilityFor(path, modules.data) === undefined;
  };
}

/**
 * The capability the page at `pathname` needs, when it is not configured
 * (src/shared/capabilities.ts → CAPABILITY_PAGES).
 */
export function offCapabilityFor(pathname: string, data: Pick<ModulesResponse, 'capabilities'> | undefined): CapabilityView | undefined {
  const cap = capabilityOfPage(pathname);
  if (!cap) return undefined;
  const view = data?.capabilities?.find((c) => c.id === cap);
  return view?.on ? undefined : (view ?? { id: cap, title: cap, on: false, setupHref: '/topics' });
}

/** Whether module `id` is on; false until `/api/modules` has answered. */
export function useModuleOn(id: string): boolean {
  const modules = useModules();
  return modules.data?.enabled.includes(id) ?? false;
}

/**
 * Whether capability `id` is configured (src/core/capabilities/gates.ts):
 * false until `/api/modules` has answered, so a control that needs a model
 * appears once known to work instead of flashing in and out.
 */
export function useCapabilityOn(id: import('../../src/shared/capabilities').Capability): boolean {
  const modules = useModules();
  return modules.data?.capabilities?.find((c) => c.id === id)?.on ?? false;
}
