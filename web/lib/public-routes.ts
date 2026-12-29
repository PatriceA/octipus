/**
 * Pages that render without a signed-in user. The app shell shows them bare
 * (no workspace shell, no sign-in redirect), and a 401 on one of them is "not signed
 * in yet", not an expired session to bounce to the sign-in page from.
 *
 * `/join/:token` previews an invite before sign-in and offers sign-in itself;
 * `/forms/:token` is a public form (docs/RECORDS.md → Forms). `/guest/:token`
 * is a chat shared read-only (docs/GUEST-LINKS.md). `/quick-ask` is
 * the desktop's small window, which says itself that a sign-in is needed.
 */
const PUBLIC_ROUTES = ['/login', '/register', '/forgot-password', '/setup', '/join/', '/forms/', '/guest/', '/quick-ask'];

export function isPublicPath(pathname: string): boolean {
  return PUBLIC_ROUTES.some((route) => pathname.startsWith(route));
}
