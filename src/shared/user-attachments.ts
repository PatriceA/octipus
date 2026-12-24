/**
 * The files a person attached to a message, as the web chat and the
 * terminal app show them with it.
 *
 * They come from the message row's `metadata.attachments` (entries whose
 * `source` is `user`), or, for a message just sent, from the upload. Messages
 * stored before attachments were (and older terminal apps') name them in the
 * text instead, as `Attached file: <path>` lines.
 *
 * No `@/` imports: the web app and its specs import this file directly.
 */

export interface UserAttachment {
  kind: 'image' | 'audio' | 'file';
  /** Read through the session files API. */
  path: string;
  filename: string;
  mimeType?: string;
  size?: number;
}

const IMAGE = /\.(png|jpe?g|gif|webp|bmp)$/i;
const AUDIO = /\.(mp3|wav|ogg|oga|opus|m4a|flac|webm)$/i;
const LEGACY_LINE = /(?:^|\n+)Attached file: ([^\n]*\.octipus\/attachments\/[^\n]+)\s*$/;

function fileName(path: string): string {
  return path.replace(/[/\\]+$/, '').split(/[/\\]/).pop() || path;
}

/** An attachment known only by its path (and what the upload said of it). */
export function attachmentOf(path: string, known: { mimeType?: string; size?: number } = {}): UserAttachment {
  return {
    kind: IMAGE.test(path) ? 'image' : AUDIO.test(path) ? 'audio' : 'file',
    path,
    filename: fileName(path),
    ...(known.mimeType && { mimeType: known.mimeType }),
    ...(known.size !== undefined && { size: known.size }),
  };
}

function stored(attachments: unknown): UserAttachment[] {
  if (!Array.isArray(attachments)) return [];
  return attachments.flatMap((raw: unknown) => {
    if (typeof raw !== 'object' || raw === null) return [];
    const entry = raw as Record<string, unknown>;
    if (entry.source !== 'user' || typeof entry.path !== 'string' || !entry.path) return [];
    const base = attachmentOf(entry.path, {
      ...(typeof entry.mimeType === 'string' && { mimeType: entry.mimeType }),
      ...(typeof entry.size === 'number' && { size: entry.size }),
    });
    return [entry.type === 'image' || entry.type === 'audio' || entry.type === 'file' ? { ...base, kind: entry.type } : base];
  });
}

/** What a message made only of files says: the server takes no empty message. */
export function attachmentsText(attachments: readonly UserAttachment[]): string {
  return `Attached: ${attachments.map(file => file.filename).join(', ')}`;
}

/** A stored user message as the chat shows it: its text without the attachment lines, and its files. */
export function userMessageView(content: string, attachments: unknown): { content: string; attachments?: UserAttachment[] } {
  const named: UserAttachment[] = [];
  let text = content;
  for (let match = LEGACY_LINE.exec(text); match; match = LEGACY_LINE.exec(text)) {
    named.unshift(attachmentOf(match[1].trim()));
    text = text.slice(0, match.index);
  }
  const files = stored(attachments);
  const shown = files.length ? files : named;
  return shown.length ? { content: text, attachments: shown } : { content };
}

/** The part of a message worth a bubble: none when it only names its files. */
export function shownText(content: string, attachments: readonly UserAttachment[] | undefined): string {
  return attachments?.length && content === attachmentsText(attachments) ? '' : content;
}

export function fileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}
