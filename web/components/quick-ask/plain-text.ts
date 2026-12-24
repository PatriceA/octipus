/** A reply as a few lines of plain text: the panel renders no markdown. */
export function plainText(markdown: string): string {
  return markdown
    .replace(/```[\s\S]*?(```|$)/g, ' (code) ')
    .replace(/!\[[^\]]*\]\([^)]*\)/g, '')
    .replace(/\[([^\]]*)\]\([^)]*\)/g, '$1')
    .replace(/^\s{0,3}(#{1,6}\s+|>\s?|[-*+]\s+|\d+\.\s+)/gm, '')
    .replace(/\*\*|__|~~|`/g, '')
    .replace(/(^|\W)\*(\S[^*\n]*?)\*/g, '$1$2')
    .replace(/\s+/g, ' ')
    .trim();
}
