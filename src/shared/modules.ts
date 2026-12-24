/**
 * Modules (docs/MODULES.md): parts of Octipus that ship with it but are not
 * everyone's, switched on install-wide. The shapes the API returns and the
 * web reads. Dependency-free, like the rest of `src/shared`.
 */

/** The onboarding use cases a module is switched on by (src/shared/onboarding/use-cases.ts). */
export type ModuleProfile = 'development' | 'company' | 'product' | 'research';

/** What `GET /api/modules` reports for one module. */
export interface ModuleView {
  id: string;
  title: string;
  description: string;
  /** The use cases that switch it on during onboarding. */
  profiles: ModuleProfile[];
  /** Modules it needs; turning it on turns them on. */
  dependsOn: string[];
  /** Modules that need it: it cannot be turned off while one of them is on. */
  requiredBy: string[];
  /** The web pages it brings (sidebar entries). */
  pages: string[];
  /** What it adds, for Settings → Modules: route prefixes, tools and jobs. */
  routes: string[];
  tools: string[];
  jobs: string[];
  on: boolean;
  /** Why it cannot be turned on, or does not work while it is: something it needs is missing. */
  blocked?: string;
}

/** What protection levels need and use (docs/PROTECTION-LEVELS.md), for the signed-in user. */
export interface ProtectionStatus {
  /** The local model that answers for protected content; null when there is none. */
  localModel: string | null;
  /** The local models that could. */
  localModels: string[];
  /** The one the setting `protection.localModel` names; null: chosen automatically. */
  preferred: string | null;
  /** Confidential content (level 3) may go to an external API model, anonymized by the local one. */
  externalConfidential: boolean;
  /** Why no local model can be used, and where to set one up. */
  missing: string | null;
}

export interface ModulesResponse {
  modules: ModuleView[];
  /** Ids of the modules that are on. */
  enabled: string[];
  /**
   * What this install has a model for (src/core/capabilities/gates.ts). A
   * page or control that needs a capability that is off is hidden, as one
   * of a module that is off.
   */
  capabilities: import('./capabilities').CapabilityView[];
  /** Absent from a server before local models could be chosen for protection. */
  protection?: ProtectionStatus;
}
