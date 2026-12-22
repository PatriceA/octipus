import { createContext } from 'react';
import type { AppRouter } from './navigation';

/** A desktop pane owns its navigation history independently of the address bar. */
export const PaneNavigation = createContext<AppRouter | null>(null);
