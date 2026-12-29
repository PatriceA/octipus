'use client';

import { type ReactNode, useState } from 'react';
import { api } from '@/lib/api';

/** Recognize the download URL emitted by the document export tool. */
export function documentDownloadId(href: string | undefined, origin: string): string | undefined {
  if (!href) return undefined;
  const sameOrigin = origin !== 'null' && href.startsWith(`${origin}/`);
  const path = sameOrigin ? href.slice(origin.length) : href;
  return /^\/api\/documents\/([0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12})\/raw\?download=1$/.exec(path)?.[1];
}

function dispositionName(headers: Headers): string | undefined {
  const encoded = /;\s*filename\*=UTF-8''([^;]+)/i.exec(headers.get('Content-Disposition') ?? '')?.[1];
  if (!encoded) return undefined;
  try {
    return decodeURIComponent(encoded.trim());
  } catch {
    // A malformed filename is unusable. The scoped metadata can supply it instead.
    return undefined;
  }
}

function safeFilename(name: string | undefined, id: string): string {
  const basename = name?.split(/[\\/]/).at(-1);
  const safe = basename?.replace(/[\p{Cc}<>:"|?*\u202a-\u202e\u2066-\u2069]/gu, '_').trim().replace(/^\.+|[ .]+$/g, '');
  return safe || `document-${id}`;
}

export function DocumentDownload({ id, children }: { id: string; children: ReactNode }) {
  const [downloading, setDownloading] = useState(false);
  const [failed, setFailed] = useState(false);

  async function download() {
    if (downloading) return;
    setDownloading(true);
    setFailed(false);
    try {
      const path = `/documents/${id}`;
      const { blob, headers } = await api.getBlobWithHeaders(`${path}/raw?download=1`, 'error');
      // A desktop connection can read the blob without access to Content-Disposition.
      const name = dispositionName(headers) ?? (await api.get<{ originalName: string }>(path)).originalName;
      const url = URL.createObjectURL(blob);
      const link = document.createElement('a');
      link.href = url;
      link.download = safeFilename(name, id);
      document.body.appendChild(link);
      link.click();
      link.remove();
      setTimeout(() => URL.revokeObjectURL(url), 10_000);
    } catch {
      setFailed(true);
    } finally {
      setDownloading(false);
    }
  }

  return <>
    <button type="button" onClick={() => { void download(); }} aria-disabled={downloading} aria-busy={downloading}
      className="text-primary underline hover:opacity-80 aria-disabled:opacity-60">{children}</button>
    {failed && <span role="alert" className="ml-1 text-error">Could not download this file. Try again.</span>}
  </>;
}
