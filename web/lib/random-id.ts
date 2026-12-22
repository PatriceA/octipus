/** A browser-generated ID, including on an HTTP connection to a LAN host. */
export function randomId(): string {
  return Array.from(crypto.getRandomValues(new Uint32Array(4)), word => word.toString(16).padStart(8, '0')).join('');
}
