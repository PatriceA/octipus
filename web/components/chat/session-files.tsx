'use client';

import { FileText } from 'lucide-react';
import { WorkProducts } from './work-products';

export function SessionFiles({ sessionId, onOpenFile }: {
  sessionId: string | null;
  onOpenFile?: (path: string) => void;
}) {
  return <WorkProducts sessionId={sessionId} mode="files" renderItem={item =>
    <button type="button" title={item.path} disabled={!onOpenFile} onClick={() => onOpenFile?.(item.path)}
      className="flex w-full items-center gap-2 p-2 text-left text-sm hover:bg-surface-container-high disabled:cursor-default">
      <FileText size={16} aria-hidden className="shrink-0 text-primary" />
      <span className="min-w-0 flex-1 break-all">{item.displayPath}</span>
      <span className="text-xs text-on-surface-variant">{item.status}</span>
    </button>
  } />;
}
