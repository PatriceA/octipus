'use client';

import { FileSpreadsheet, FileText, FileType, Image as ImageIcon, Presentation } from 'lucide-react';
import { useSessionMediaUrl } from '@/components/chat/turn-media';
import { fileSize, type UserAttachment } from '../../../src/shared/user-attachments';
import { cn } from '@/lib/utils';

const TILE = 'overflow-hidden rounded-xl border border-outline-variant/40 bg-surface-container text-on-surface shadow-xs hover:border-primary/60 focus-visible:outline-2 focus-visible:outline-primary disabled:hover:border-outline-variant/40';

function FileIcon({ file }: { file: UserAttachment }) {
  const look = { className: 'h-6 w-6 shrink-0 text-primary', 'aria-hidden': true };
  if (file.kind === 'image') return <ImageIcon {...look} />;
  const extension = file.filename.split('.').pop()?.toLowerCase();
  if (extension === 'pdf') return <FileType {...look} />;
  if (extension && ['csv', 'xls', 'xlsx'].includes(extension)) return <FileSpreadsheet {...look} />;
  if (extension && ['ppt', 'pptx'].includes(extension)) return <Presentation {...look} />;
  return <FileText {...look} />;
}

interface TileProps { file: UserAttachment; onOpenFile?: (path: string) => void }

function FileCard({ file, onOpenFile, detail }: TileProps & { detail?: string }) {
  const extension = file.filename.includes('.') ? file.filename.split('.').pop()!.toUpperCase() : 'File';
  return (
    <button type="button" disabled={!onOpenFile} onClick={() => onOpenFile?.(file.path)} title={file.filename}
      aria-label={`Open ${file.filename}`} data-testid="user-attachment-file"
      className={cn(TILE, 'flex max-w-64 items-center gap-2.5 px-3 py-2 text-left')}>
      <FileIcon file={file} />
      <span className="min-w-0">
        <span className="block truncate text-xs font-medium">{file.filename}</span>
        <span className="block text-[11px] text-on-surface-variant">
          {detail ?? [extension, file.size !== undefined && fileSize(file.size)].filter(Boolean).join(' · ')}
        </span>
      </span>
    </button>
  );
}

function ImageTile({ file, onOpenFile, sessionId, single }: TileProps & { sessionId: string; single: boolean }) {
  const { url, error } = useSessionMediaUrl(sessionId, file.path, 'image', true);
  if (error) return <FileCard file={file} onOpenFile={onOpenFile} detail={`Image ${error}`} />;
  const box = single ? 'h-48 min-w-24 max-w-72' : 'h-28 w-28';
  return (
    <button type="button" disabled={!onOpenFile} onClick={() => onOpenFile?.(file.path)} title={file.filename}
      aria-label={`Open ${file.filename}`} data-testid="user-attachment-image" className={TILE}>
      {url
        // Plain <img>: the source is an object URL, which no optimizer can process.
        ? <img src={url} alt={file.filename} className={cn(box, 'object-cover')} />
        : <span role="status" aria-label={`Loading ${file.filename}`} className={cn(box, 'block animate-pulse bg-surface-container-high', single && 'w-48')} />}
    </button>
  );
}

function AudioTile({ file, onOpenFile, sessionId }: TileProps & { sessionId: string }) {
  const { url, error } = useSessionMediaUrl(sessionId, file.path, 'audio');
  if (error) return <FileCard file={file} onOpenFile={onOpenFile} detail={`Audio ${error}`} />;
  return url
    ? <audio controls preload="metadata" src={url} aria-label={file.filename} data-testid="user-attachment-audio" className="h-10 w-72 max-w-full" />
    : <span role="status" aria-label={`Loading ${file.filename}`} className="block h-10 w-72 max-w-full animate-pulse rounded-full bg-surface-container-high" />;
}

/** The files a person attached, with their message: each opens in the chat's file view. */
export function UserAttachments({ attachments, sessionId, onOpenFile, align = 'end' }: { attachments: UserAttachment[]; sessionId: string; onOpenFile?: (path: string) => void; align?: 'start' | 'end' }) {
  const single = attachments.length === 1;
  return (
    <div role="group" aria-label="Attached files" data-testid="user-attachments"
      className={cn('flex max-w-md flex-wrap items-end gap-2 py-0.5', align === 'end' ? 'justify-end' : 'justify-start')}>
      {attachments.map(file => file.kind === 'image'
        ? <ImageTile key={file.path} file={file} sessionId={sessionId} onOpenFile={onOpenFile} single={single} />
        : file.kind === 'audio'
          ? <AudioTile key={file.path} file={file} sessionId={sessionId} onOpenFile={onOpenFile} />
          : <FileCard key={file.path} file={file} onOpenFile={onOpenFile} />)}
    </div>
  );
}
