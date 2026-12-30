import { api } from './api';

/** This browser's Web Push subscription (web/public/sw.js), if any. */
export async function currentSubscription(): Promise<PushSubscription | null> {
  if (typeof navigator === 'undefined' || !('serviceWorker' in navigator)) return null;
  const reg = await navigator.serviceWorker.getRegistration('/');
  return reg ? reg.pushManager.getSubscription() : null;
}

/** Store `sub` for the signed-in user; the server moves a row another account held. */
export async function registerSubscription(sub: PushSubscription): Promise<void> {
  const result = await api.put<{ registered?: boolean; error?: string }>('/devices/push-token', {
    token: JSON.stringify(sub),
    platform: 'web',
    deviceName: navigator.userAgent.slice(0, 120),
  });
  if (!result.registered) throw new Error(result.error || 'Could not register this device.');
}

/**
 * Forget this browser's subscription on the server, then always in the
 * browser: a row the server kept answers 410 at the next push and is dropped.
 */
export async function forgetSubscription(): Promise<void> {
  const sub = await currentSubscription();
  if (!sub) return;
  await api.delete(`/devices/push-token/${encodeURIComponent(JSON.stringify(sub))}`)
    .catch(err => console.warn('push subscription not removed on the server; the browser drops it', err));
  await sub.unsubscribe();
}
