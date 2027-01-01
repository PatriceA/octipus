'use client';
import { useSyncExternalStore } from 'react';

export type ThemePreference = 'light' | 'dark' | 'system';
export const designs = [
  { id: 'ocean', name: 'Ocean', image: '/desktop-ocean.webp' },
  { id: 'pink', name: 'Full Pink', image: '/themes/pink.webp' },
  { id: 'pixel', name: 'Pixel City', image: '/themes/pixel.webp' },
  { id: 'fire', name: 'Fire', image: '/themes/fire.webp' },
  { id: 'jade', name: 'Jade Forest', image: '/themes/jade.webp' },
  { id: 'basic', name: 'Basic', image: null },
] as const;
type DesignId = typeof designs[number]['id'];

export function setDesign(design: DesignId) {
  localStorage.setItem('octipus-design', design);
  window.dispatchEvent(new Event('octipus-theme-change'));
}

function subscribe(listener: () => void) {
  window.addEventListener('octipus-theme-applied', listener);
  return () => window.removeEventListener('octipus-theme-applied', listener);
}
export function setTheme(preference: ThemePreference) {
  localStorage.setItem('octipus-theme', preference);
  window.dispatchEvent(new Event('octipus-theme-change'));
}
export function useTheme() {
  const preference = useSyncExternalStore(subscribe, () => document.documentElement.dataset.themePreference ?? 'system', () => 'system');
  const dark = useSyncExternalStore(subscribe, () => document.documentElement.classList.contains('dark'), () => false);
  const design = useSyncExternalStore(subscribe, () => document.documentElement.dataset.design ?? 'ocean', () => 'ocean');
  return { preference, dark, setTheme, design };
}
