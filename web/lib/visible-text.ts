/**
 * What takes no visible place or changes how the text around it is shown; a line break and a space are kept.
 * Blank braille is one more blank. ⟨ is how a gap is written out, so that nobody else can write one.
 */
const HIDDEN = /[\u2800⟨\p{Cf}\p{Zl}\p{Zp}\p{Co}\p{Cn}\p{Cs}\p{Default_Ignorable_Code_Point}]|(?!\n)\p{Cc}|(?! )\p{Zs}/gu;
/** A word with Latin letters next to Cyrillic or Greek ones, which can look the same. */
const MIXED = /(?=\p{L}*\p{Script=Latin})(?=\p{L}*[\p{Script=Cyrillic}\p{Script=Greek}])\p{L}+/u;
/** Four blank lines or more, or 33 spaces or more; up to 64 at the start of a line are an indent. */
const GAPS = /\n(?: *\n){4,}|(^ {1,64})| {33,}/gm;

/** `text` with every hidden character written out, as `\u{202e}`, and every long gap, as `⟨40 spaces⟩`. */
export function visibleText(text: string): { text: string; hidden: boolean; mixed: boolean; gaps: boolean } {
  let hidden = false;
  const shown = text.replace(HIDDEN, c => {
    hidden = true;
    return `\\u{${c.codePointAt(0)!.toString(16)}}`;
  });
  let gaps = false;
  const closed = shown.replace(GAPS, (gap, indent?: string) => {
    if (indent) return gap;
    gaps = true;
    const lines = gap.split('\n').length - 2;
    return lines > 0 ? `\n⟨${lines} blank lines⟩\n` : `⟨${gap.length} spaces⟩`;
  });
  return { text: closed, hidden, mixed: MIXED.test(text), gaps };
}

/** `visibleText` for a name or one line, without what there is to say about it. */
export const plain = (text: string): string => visibleText(text).text;
