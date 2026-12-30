'use client';

import { useEffect, useState } from 'react';
import { api } from '@/lib/api';

/** Why this browser cannot take pushes, or null when it can. */
function unsupported(): string | null {
  if (typeof window === 'undefined') return 'Not available here.';
  if (!window.isSecureContext) return 'Needs a secure (https) address.';
  if (!('serviceWorker' in navigator) || !('PushManager' in window) || !('Notification' in window)) {
    return 'This browser does not support push notifications. On iPhone and iPad, add Octipus to the home screen first.';
  }
  if (Notification.permission === 'denied') return 'Notifications are blocked for this site in the browser settings.';
  return null;
}

/** `applicationServerKey` wants bytes; the server sends base64url. */
function keyBytes(b64url: string): Uint8Array<ArrayBuffer> {
  const b64 = b64url.replace(/-/g, '+').replace(/_/g, '/') + '='.repeat((4 - (b64url.length % 4)) % 4);
  return Uint8Array.from(atob(b64), c => c.charCodeAt(0));
}

async function currentSubscription(): Promise<PushSubscription | null> {
  const reg = await navigator.serviceWorker.getRegistration('/');
  return reg ? reg.pushManager.getSubscription() : null;
}

/** "Notify me on this device": Web Push for the installed web app (web/public/sw.js). */
export function WebPushSwitch() {
  const [reason, setReason] = useState<string | null>(() => unsupported());
  const [on, setOn] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    if (reason) return;
    currentSubscription().then(sub => setOn(!!sub)).catch(() => setOn(false));
  }, [reason]);

  const enable = async () => {
    const permission = await Notification.requestPermission();
    if (permission !== 'granted') {
      setReason(permission === 'denied' ? 'Notifications are blocked for this site in the browser settings.' : null);
      throw new Error('Notifications were not allowed.');
    }
    const reg = await navigator.serviceWorker.register('/sw.js', { scope: '/' });
    await navigator.serviceWorker.ready;
    const { publicKey } = await api.get<{ publicKey: string }>('/devices/web-push-key');
    const existing = await reg.pushManager.getSubscription();
    // A subscription made with another key is refused by the push service.
    if (existing) await existing.unsubscribe();
    const sub = await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: keyBytes(publicKey) });
    const result = await api.put<{ registered?: boolean; error?: string }>('/devices/push-token', {
      token: JSON.stringify(sub),
      platform: 'web',
      deviceName: navigator.userAgent.slice(0, 120),
    });
    if (!result.registered) {
      await sub.unsubscribe();
      throw new Error(result.error || 'Could not register this device.');
    }
  };

  const disable = async () => {
    const sub = await currentSubscription();
    if (!sub) return;
    await api.delete(`/devices/push-token/${encodeURIComponent(JSON.stringify(sub))}`);
    await sub.unsubscribe();
  };

  const toggle = async () => {
    setBusy(true);
    setError(null);
    try {
      if (on) await disable();
      else await enable();
      setOn(!on);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Could not change push notifications.');
    }
    setBusy(false);
  };

  return (
    <div className="space-y-1">
      <label className={`flex items-start gap-3 ${reason ? 'opacity-60' : 'cursor-pointer'}`}>
        <input
          type="checkbox"
          role="switch"
          checked={on}
          onChange={toggle}
          disabled={busy || reason !== null}
          aria-describedby="web-push-reason"
          className="w-4 h-4 rounded accent-primary mt-0.5"
        />
        <div>
          <span className="text-on-surface">Notify me on this device</span>
          <p id="web-push-reason" className="text-xs text-on-surface-variant mt-0.5">
            {reason ?? 'Push notifications for replies and approvals in this browser, even when Octipus is closed.'}
          </p>
        </div>
      </label>
      {error && <p role="alert" className="text-sm text-error">{error}</p>}
    </div>
  );
}
