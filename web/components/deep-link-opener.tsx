'use client';

import { useRouter } from 'next/navigation';
import { useEffect } from 'react';
import { isDesktop } from '@/lib/tauri-backend';
import { onDeepLink, takeDeepLink } from '@/lib/tauri-deep-link';

/** Opens the page of an `octipus://` link the desktop app was given. */
export function DeepLinkOpener() {
  const router = useRouter();
  useEffect(() => {
    // The mobile shell is a Tauri webview too, and has no links of its own.
    if (!isDesktop() || /Android|iPhone|iPad/.test(navigator.userAgent)) return;
    let stop: (() => void) | undefined;
    let gone = false;
    const open = () => void takeDeepLink()
      .then(page => { if (page) router.push(page); })
      .catch(error => console.warn('could not read the link', error));
    void onDeepLink(open).then(unlisten => {
      if (gone) return unlisten();
      stop = unlisten;
      // A link that started the app came before anyone listened.
      open();
    });
    return () => { gone = true; stop?.(); };
  }, [router]);
  return null;
}
