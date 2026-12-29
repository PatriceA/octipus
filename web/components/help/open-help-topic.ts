export const OPEN_HELP_TOPIC = 'octipus:open-help-topic';

/** Open a guide by ID. The Help dialog resolves it against the current workspace. */
export function openHelpTopic(id: string): void {
  window.dispatchEvent(new CustomEvent(OPEN_HELP_TOPIC, { detail: id }));
}
