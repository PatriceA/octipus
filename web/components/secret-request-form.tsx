'use client';

import { LockKeyhole, X } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import type { SecretRequest } from '../../src/shared/gateway-protocol';
import { api } from '@/lib/api';

const quiet = 'min-h-11 rounded-xl border border-outline-variant px-4 py-2 text-sm disabled:opacity-50';
const primary = 'min-h-11 rounded-xl bg-primary px-4 py-2 text-sm font-semibold text-on-primary disabled:opacity-50';
const field = 'mt-1 block min-h-11 w-full rounded-xl border border-outline-variant bg-surface-container-low px-3 py-2';

function Scope({ connection }: { connection: NonNullable<SecretRequest['connection']> }) {
  const { auth, origin, methods, pathPrefix } = connection;
  const writes = methods.some(method => !['GET', 'HEAD'].includes(method));
  return <section className="space-y-1 rounded-xl bg-surface-container-low p-4 text-sm">
    <h3 className="font-semibold">Requested access · <bdi>{connection.id}</bdi></h3>
    <p dir="ltr" className="break-all font-mono"><strong>{origin}</strong>{pathPrefix}</p>
    <p>{writes ? 'Can change data' : 'Read access'}{methods.includes('DELETE') && ', including deletion'} · {methods.join(', ')}</p>
    {auth?.type === 'login-token' && <>
      <p>Sign in via POST to <bdi className="break-all font-mono">{auth.loginPath}</bdi>
        {auth.refreshPath && <> and refreshes access at <bdi className="break-all font-mono">{auth.refreshPath}</bdi></>}.</p>
      <details>
        <summary className="cursor-pointer">Sign-in settings</summary>
        <ul className="mt-2 space-y-1 break-words text-xs">
          <li>Username and password fields · {auth.usernameField} / {auth.passwordField}</li>
          <li>Access token and expiry fields · {auth.accessTokenField} / {auth.expiresInField}</li>
          {auth.refreshPath && <li>Refresh token fields · {auth.refreshTokenField} / {auth.refreshTokenRequestField}</li>}
          {auth.language && <li>Language · {auth.language}</li>}
          {auth.sessionTtlSeconds && <li>Session lifetime · {auth.sessionTtlSeconds} seconds</li>}
          {auth.csrf && <li>CSRF query and header · {auth.csrf.query} / {auth.csrf.header}</li>}
        </ul>
      </details>
    </>}
    {auth?.type === 'login' && <p>HTTP Basic sends your login with each request.</p>}
    {auth?.type === 'basic' && <p>HTTP Basic with the public username <bdi className="break-all">{auth.username}</bdi>.</p>}
    {auth?.type === 'header' && <p>API key header <bdi className="break-all">{auth.name}</bdi>{auth.prefix && <> with prefix “<bdi>{auth.prefix}</bdi>”</>}.</p>}
    {auth?.type === 'bearer' && <p>Uses a bearer token.</p>}
    {auth?.type === 'basic-token' && <p>Uses a token with HTTP Basic.</p>}
    <p className="text-on-surface-variant">Only trust a service you recognize. Your agents can use this access until you remove it in Secrets.</p>
  </section>;
}

/** A dismissed draft stays pending. Unmount its inputs so a different request
 * or a later visit never inherits private fields. */
export function SecretRequestForm({ autoOpen, requestId, secret, workspaceName, onDeny }: {
  autoOpen: boolean;
  requestId: string;
  secret: SecretRequest;
  workspaceName?: string;
  onDeny: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const title = useId();
  const [open, setOpen] = useState(autoOpen);
  const [busy, setBusy] = useState(false);
  const [saved, setSaved] = useState(false);
  const [username, setUsername] = useState('');
  const [value, setValue] = useState('');
  const [error, setError] = useState('');
  const { connection, loginOrigin } = secret;
  const ready = !busy && (loginOrigin ? !!username.trim() && !!value : !!value.trim());
  useEffect(() => {
    const node = dialog.current;
    if (!node || !open || saved) return;
    node.showModal();
    return () => node.close();
  }, [open, saved]);
  const clear = () => { setUsername(''); setValue(''); setError(''); };
  const later = () => {
    if (busy) return;
    clear();
    setOpen(false);
  };
  const save = async (connect: boolean) => {
    if (!ready) return;
    setBusy(true);
    setError('');
    try {
      const fields = loginOrigin ? { username, password: value } : { value };
      const result = await api.post<{ success: boolean }>(`/chat/approvals/${encodeURIComponent(requestId)}/secret`, { ...fields, connect });
      if (result?.success !== true) throw new Error('Could not confirm the save. Check Secrets before retrying.');
      clear();
      setSaved(true);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'The vault entry could not be saved.');
    } finally {
      setBusy(false);
    }
  };
  if (saved) return <p role="status" className="p-3 text-sm">Saved to your vault. Waiting for the session to resume…</p>;
  if (!open) return <button type="button" className={quiet} onClick={() => setOpen(true)}>Review vault draft · {secret.name}</button>;
  return <dialog ref={dialog} aria-labelledby={title} onCancel={event => { event.preventDefault(); later(); }}
    className="m-auto max-h-[90dvh] w-[min(34rem,94vw)] overflow-y-auto rounded-2xl bg-surface text-on-surface shadow-xl backdrop:bg-black/50">
    <form className="space-y-3 p-4 text-sm sm:p-5" autoComplete="off" onSubmit={event => { event.preventDefault(); if (!connection) void save(false); }}>
      <header className="flex items-center gap-3">
        <LockKeyhole aria-hidden className="shrink-0 text-primary" />
        <div className="min-w-0 flex-1">
          <h2 id={title} className="text-lg font-semibold">Review vault draft</h2>
          <p className="break-all text-on-surface-variant">{workspaceName && <>{workspaceName} · </>}{secret.name}</p>
        </div>
        <button type="button" className="grid size-11 place-items-center" aria-label="Review later" disabled={busy} onClick={later}><X aria-hidden size={19} /></button>
      </header>
      <div>
        <h3 className="font-semibold">Why the agent is asking</h3>
        <p className="whitespace-pre-wrap break-words"><bdi>{secret.reason}</bdi></p>
      </div>
      {connection && <Scope connection={connection} />}
      {loginOrigin && <p>Authorized browser tools can fill this login on {connection ? 'this same site' : <strong className="break-all" dir="ltr">{loginOrigin}</strong>}.</p>}
      {secret.replaces && <p className="font-semibold text-error">This replaces the existing secret.{secret.existingOrigin && <> Its current connection to <bdi>{secret.existingOrigin}</bdi> will use the new value if you only save.</>}</p>}
      <p>Your entries go straight to your vault. The agent sees only the outcome.</p>
      <div className={loginOrigin ? 'grid gap-3 sm:grid-cols-2' : undefined}>
        {loginOrigin && <label className="block font-medium">Username or email
          <input className={field} autoComplete="off" spellCheck={false} autoCapitalize="none" maxLength={2000} value={username} disabled={busy} onChange={event => setUsername(event.target.value)} />
        </label>}
        <label className="block font-medium">{loginOrigin ? 'Password' : <>Secret for <bdi>{secret.name}</bdi></>}
          <input type="password" className={field} autoComplete="new-password" maxLength={20000} value={value} disabled={busy} onChange={event => setValue(event.target.value)} />
        </label>
      </div>
      {error && <p role="alert" className="break-words text-error">{error}</p>}
      <div className="flex flex-wrap gap-2 [&>button]:grow">
        {connection && <button type="button" disabled={!ready} onClick={() => void save(true)} className={primary}>Save and allow this API</button>}
        <button type={connection ? 'button' : 'submit'} disabled={!ready} onClick={connection ? () => void save(false) : undefined}
          className={connection ? quiet : primary}>{connection ? 'Only save' : 'Save'}</button>
        <button type="button" disabled={busy} onClick={() => { clear(); onDeny(); }} className={quiet}>Decline</button>
      </div>
    </form>
  </dialog>;
}
