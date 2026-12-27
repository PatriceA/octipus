'use client';

import { useEffect } from 'react';
import { refuseStrayDrops } from '@/lib/stray-drops';
import { isDesktop } from '@/lib/tauri-backend';

/** Keeps a file or link dropped where nothing takes it from replacing the desktop app's page. */
export function StrayDrops() {
  useEffect(() => isDesktop() ? refuseStrayDrops() : undefined, []);
  return null;
}
