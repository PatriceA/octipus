import { openSessionsLauncher } from './launcher-navigation';
import { useDesktopPanes } from './panes';

/** Reveal an existing window or select the main window before the caller navigates. */
export function useOpenDestination() {
  const desktop = useDesktopPanes();
  return (href: string): boolean => {
    if (href === '/chat') {
      openSessionsLauncher();
      return true;
    }
    const pane = desktop?.allPanes.find(item => item.href === href);
    if (pane) {
      desktop?.focus(pane.id);
      return true;
    }
    if (desktop?.openCurrent(href)) return true;
    desktop?.focus('main');
    return false;
  };
}
