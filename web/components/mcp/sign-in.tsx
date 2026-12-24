import { useEffect, useRef, useState } from 'react';
import { Loader2, LogIn, LogOut } from 'lucide-react';
import { api, ApiError } from '@/lib/api';
import { Portal } from '@/components/ui/portal';
import type { MCPServerSummary } from '../../../src/shared/mcp-config';

// The service may cut the window off from this page, which looks the same as closing it.
const NO_ANSWER = 'The sign-in window was closed or did not report back. If you finished the sign-in there, close this message.';

interface Refusal { error: string; needsClient?: boolean; redirectUri?: string }

/** Sign-in of a remote MCP server with OAuth; `signIn` is absent where there is none. */
export function McpSignIn({ server, onChanged }: { server: MCPServerSummary; onChanged: () => void }) {
  const [busy, setBusy] = useState(false);
  const [refusal, setRefusal] = useState<Refusal | null>(null);
  const stop = useRef<() => void>(() => {});
  useEffect(() => () => stop.current(), []);
  if (!server.signIn) return null;
  const path = `/mcp/servers/${encodeURIComponent(server.id)}/oauth`;

  async function signIn(client?: { clientId: string; clientSecret: string; scope: string }) {
    stop.current();
    setBusy(true);
    // Opened on the click itself: browsers block a window that comes later.
    const popup = window.open('', 'mcp-sign-in', 'width=600,height=750,left=200,top=100');
    try {
      const { url, redirectUri } = await api.post<{ url: string; redirectUri?: string }>(path, client ?? {});
      if (!popup) {
        setRefusal({ error: 'The browser blocked the sign-in window. Allow pop-ups for this page and try again.' });
        setBusy(false);
        return;
      }
      setRefusal(null);
      popup.location.href = url;
      const finish = (error?: string) => {
        stop.current();
        setBusy(false);
        if (error) setRefusal({ error, redirectUri });
        onChanged();
      };
      const onMessage = (event: MessageEvent) => {
        if (event.origin !== window.location.origin || event.source !== popup || event.data?.type !== 'oauth_callback') return;
        finish(event.data.success === false ? String(event.data.error) : undefined);
      };
      window.addEventListener('message', onMessage);
      const check = setInterval(() => { if (popup.closed) finish(NO_ANSWER); }, 1000);
      stop.current = () => {
        window.removeEventListener('message', onMessage);
        clearInterval(check);
        stop.current = () => {};
      };
    } catch (err) {
      popup?.close();
      const body = err instanceof ApiError ? (err.body as Partial<Refusal> | undefined) : undefined;
      setRefusal({ error: err instanceof Error ? err.message : 'Could not start the sign-in', needsClient: body?.needsClient, redirectUri: body?.redirectUri });
      setBusy(false);
    }
  }

  async function signOut() {
    if (!confirm(`Sign out of ${server.name}? Agents can no longer use it.`)) return;
    setBusy(true);
    try { await api.delete(path); } catch (err) { setRefusal({ error: err instanceof Error ? err.message : 'Could not sign out' }); }
    setBusy(false);
    onChanged();
  }

  const again = server.signIn === 'ended' || server.signIn === 'more';
  return <>
    {(again || (server.signIn === 'none' && server.status !== 'connected')) && (
      <button onClick={() => void signIn()} disabled={busy} title={server.signIn === 'more' ? 'The server asked for more permissions' : undefined} className="flex items-center gap-1 px-2 py-1 text-xs text-primary hover:bg-primary-container/60 rounded-lg cursor-pointer disabled:opacity-50">
        {busy ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : <LogIn className="w-3.5 h-3.5" />}
        {again ? 'Sign in again' : 'Sign in'}
      </button>
    )}
    {server.signIn !== 'none'
      && <button onClick={() => void signOut()} disabled={busy} title={`Sign out of ${server.name}`} className="p-1.5 text-on-surface-variant hover:bg-surface-container rounded-lg cursor-pointer"><LogOut className="w-4 h-4" /></button>}
    {refusal && <SignInProblem server={server} refusal={refusal} busy={busy} onClose={() => { setRefusal(null); onChanged(); }} onRetry={signIn} />}
  </>;
}

function SignInProblem({ server, refusal, busy, onClose, onRetry }: {
  server: MCPServerSummary; refusal: Refusal; busy: boolean; onClose: () => void;
  onRetry: (client?: { clientId: string; clientSecret: string; scope: string }) => Promise<void>;
}) {
  const [clientId, setClientId] = useState('');
  const [clientSecret, setClientSecret] = useState('');
  const [scope, setScope] = useState('');
  const [other, setOther] = useState(false);
  const enter = refusal.needsClient || other;
  const inputClass = 'w-full rounded border border-outline-variant bg-surface-container px-3 py-2 text-on-surface';
  return <Portal><div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4">
    <form role="dialog" aria-modal="true" aria-label={`Sign in to ${server.name}`} className="w-full max-w-lg max-h-[90vh] overflow-auto rounded-xl bg-surface p-6 space-y-4"
      onSubmit={event => { event.preventDefault(); void onRetry(enter ? { clientId, clientSecret, scope } : undefined); }}>
      <h2 className="text-lg font-semibold">Sign in to {server.name}</h2>
      <p role="alert" className="text-sm text-error break-words">{refusal.error}</p>
      {enter && <>
        {refusal.redirectUri && <p className="text-sm text-on-surface-variant">Allow this redirect address for the client: <code className="block mt-1 break-all select-all text-on-surface">{refusal.redirectUri}</code></p>}
        <label className="block text-sm">Client ID<input className={inputClass} value={clientId} required autoComplete="off" onChange={e => setClientId(e.target.value)} /></label>
        <label className="block text-sm">Client secret, if it has one<input className={inputClass} type="password" autoComplete="new-password" value={clientSecret} onChange={e => setClientSecret(e.target.value)} /></label>
        <label className="block text-sm">Permissions (scopes), if the default is not right<input className={inputClass} value={scope} autoComplete="off" onChange={e => setScope(e.target.value)} /></label>
      </>}
      <div className="flex justify-end gap-3">
        {!enter && refusal.redirectUri && <button type="button" className="mr-auto text-sm text-primary" onClick={() => setOther(true)}>Use another client ID</button>}
        <button type="button" onClick={onClose}>Close</button>
        <button type="submit" disabled={busy} className="rounded bg-primary px-4 py-2 text-on-primary disabled:opacity-50">{enter ? 'Sign in' : 'Try again'}</button>
      </div>
    </form>
  </div></Portal>;
}
