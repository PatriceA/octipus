'use client';

import { useRouter } from 'next/navigation';
import { useEffect } from 'react';
import { isDesktop } from '@/lib/tauri-backend';
import { onQuickAskOpen } from '@/lib/tauri-quick-ask';
import { sessionHref } from '@/lib/workspace-links';

/** Takes the main window where the quick-ask panel asked. */
export function QuickAskOpener() {
  const router = useRouter();
  useEffect(() => {
    if (!isDesktop()) return;
    let stop: (() => void) | undefined;
    let gone = false;
    void onQuickAskOpen(session => router.push(session ? sessionHref(session, null) : '/companion'))
      .then(unlisten => { if (gone) unlisten(); else stop = unlisten; });
    return () => { gone = true; stop?.(); };
  }, [router]);
  return null;
}
