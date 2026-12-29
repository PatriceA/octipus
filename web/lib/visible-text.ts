/** What takes no visible place or changes how the text around it is shown; a line break and a space are kept. */
const HIDDEN = /[\p{Cf}\p{Zl}\p{Zp}\p{Co}\p{Cn}\p{Cs}\p{Default_Ignorable_Code_Point}]|(?!\n)\p{Cc}|(?! )\p{Zs}/gu;
/** A word with Latin letters next to Cyrillic or Greek ones, which can look the same. */
const MIXED = /(?=\p{L}*\p{Script=Latin})(?=\p{L}*[\p{Script=Cyrillic}\p{Script=Greek}])\p{L}+/u;

/** `text` with every hidden character written out, as `\u{202e}`. */
export function visibleText(text: string): { text: string; hidden: boolean; mixed: boolean } {
  let hidden = false;
  const shown = text.replace(HIDDEN, c => {
    hidden = true;
    return `\\u{${c.codePointAt(0)!.toString(16)}}`;
  });
  return { text: shown, hidden, mixed: MIXED.test(text) };
}
