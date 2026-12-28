/**
 * Links that open a new chat with a draft:
 * `/chat?new=1&prompt=…&skill=…&role=…&workspace=…` (the desktop app takes
 * `octipus://new?…` with the same names).
 * The text comes from whoever made the link, so it is only ever put into the
 * composer, never sent, and characters nobody can see are taken out.
 */

const MAX_PROMPT = 8_000;

/**
 * Control, zero-width, direction and tag characters: they can hide text from
 * the reader but not from a model. The emoji variation selector stays.
 */
const HIDDEN = /(?![\t\n\r]|\ufe0f)[\p{Cc}\p{Cf}\p{Default_Ignorable_Code_Point}]/gu;

export interface LinkDraft { text: string; hidden: number; cut: boolean }

const oneLine = (name: string | null) => (name ?? '').replace(HIDDEN, '').replace(/\s+/g, ' ').trim().slice(0, 200);

export function linkDraft(prompt: string | null, skill: string | null, role: string | null = null): LinkDraft | null {
  const hidden = [...`${prompt ?? ''}${skill ?? ''}${role ?? ''}`.matchAll(HIDDEN)].length;
  const name = oneLine(skill);
  const by = oneLine(role);
  const all = (prompt ?? '').replace(HIDDEN, '').replace(/\r\n?/g, '\n').trim();
  const text = [name && `Use the skill "${name}".`, by && `Delegate this to the "${by}" role.`, all.slice(0, MAX_PROMPT)]
    .filter(Boolean).join('\n');
  return text ? { text, hidden, cut: all.length > MAX_PROMPT } : null;
}

export const promptHref = (prompt: string) => `/chat?${new URLSearchParams({ new: '1', prompt })}`;
/** `example` is the skill's own `example-prompt`, when it declares one. */
export const trySkillHref = (name: string, example?: string | null) =>
  `/chat?${new URLSearchParams({ new: '1', skill: name, ...(example ? { prompt: example } : {}) })}`;
