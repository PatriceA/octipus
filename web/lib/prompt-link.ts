/**
 * Links that open a new chat with a draft: `/chat?new=1&prompt=…&skill=…`.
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

export function linkDraft(prompt: string | null, skill: string | null): LinkDraft | null {
  const hidden = [...`${prompt ?? ''}${skill ?? ''}`.matchAll(HIDDEN)].length;
  const name = (skill ?? '').replace(HIDDEN, '').replace(/\s+/g, ' ').trim().slice(0, 200);
  const all = (prompt ?? '').replace(HIDDEN, '').replace(/\r\n?/g, '\n').trim();
  const text = [name && `Use the skill "${name}".`, all.slice(0, MAX_PROMPT)].filter(Boolean).join('\n');
  return text ? { text, hidden, cut: all.length > MAX_PROMPT } : null;
}

export const promptHref = (prompt: string) => `/chat?${new URLSearchParams({ new: '1', prompt })}`;
export const trySkillHref = (name: string) => `/chat?${new URLSearchParams({ new: '1', skill: name })}`;
