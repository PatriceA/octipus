/** One enabled model the caller may pick, as the gateway's `/model list` sends it. */
export interface ModelOption { name: string; modelId: string; provider: string; isDefault: boolean }
/** What the gateway's `/model` sends as data: the caller's session override and the models to choose from. */
export interface ModelOptions { current: string | null; models: ModelOption[] }
