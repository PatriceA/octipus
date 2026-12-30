// Web Push only (no offline cache). The server sends {title, body, url, tag, data}
// (rust/crates/octipus-api/src/web_push.rs).
self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', event => event.waitUntil(self.clients.claim()));

self.addEventListener('push', event => {
  let msg = {};
  try {
    msg = event.data ? event.data.json() : {};
  } catch {
    msg = { body: event.data ? event.data.text() : '' };
  }
  event.waitUntil(self.registration.showNotification(msg.title || 'Octipus', {
    body: msg.body || '',
    tag: msg.tag || undefined,
    data: { url: msg.url || '/' },
    icon: '/companion-192.png',
    badge: '/companion-192.png',
  }));
});

self.addEventListener('notificationclick', event => {
  event.notification.close();
  const url = new URL(event.notification.data?.url || '/', self.location.origin).href;
  event.waitUntil((async () => {
    const tabs = await self.clients.matchAll({ type: 'window', includeUncontrolled: true });
    const same = tabs.find(c => c.url === url) || tabs.find(c => new URL(c.url).origin === self.location.origin);
    if (same) {
      await same.focus();
      if (same.url !== url && 'navigate' in same) await same.navigate(url).catch(() => undefined);
      return;
    }
    await self.clients.openWindow(url);
  })());
});
