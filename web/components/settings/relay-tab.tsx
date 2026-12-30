'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Loader2 } from 'lucide-react';
import { useState } from 'react';
import { api } from '@/lib/api';

type Feature = 'telegram' | 'slack' | 'push' | 'ingress';
interface RelayStatus {
  enrolled: boolean;
  instanceId: string | null;
  url: string;
  policyDisabled: boolean;
  running: boolean;
  lastPollOk: string | null;
  lastError: string | null;
  features: Record<Feature, boolean>;
  telegramActive: boolean;
  slackActive: boolean;
  slackLinked: boolean | null;
  ingressUrl: string | null;
}

const FEATURES: Array<[Feature, string, string]> = [
  ['telegram', 'Shared Telegram bot', 'ignored while an own Telegram bot token is set; takes effect after a restart'],
  ['slack', 'Shared Slack app', 'ignored while own Slack tokens are set; takes effect after a restart'],
  ['push', 'Mobile app pushes', ''],
  ['ingress', 'Public webhook address', 'webhooks reach this install through the relay; applies within a minute'],
];

const when = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'medium' });

/** The optional hosted relay (docs/RELAY.md): enroll with an invite, status, leave. Admins only. */
export function RelayTab() {
  const queryClient = useQueryClient();
  const [invite, setInvite] = useState('');
  const [confirmLeave, setConfirmLeave] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const [slackUrl, setSlackUrl] = useState<string | null>(null);
  const status = useQuery({ queryKey: ['admin-relay'], queryFn: () => api.get<RelayStatus>('/admin/relay'), refetchInterval: 15_000, refetchOnWindowFocus: 'always' });
  const refresh = () => queryClient.invalidateQueries({ queryKey: ['admin-relay'] });
  const enroll = useMutation({
    mutationFn: () => api.post('/admin/relay/enroll', { invite: invite.trim() }),
    onSuccess: () => { setInvite(''); setNotice(null); return refresh(); },
  });
  const leave = useMutation({
    mutationFn: () => api.post<{ message: string | null }>('/admin/relay/leave', {}),
    onSuccess: (left) => { setConfirmLeave(false); setNotice(left.message); return refresh(); },
  });
  const toggle = useMutation({
    mutationFn: ([key, value]: [Feature, boolean]) => api.put(`/settings/relay.${key}`, { value }),
    onSuccess: refresh,
  });
  const slackLink = useMutation({
    mutationFn: () => api.post<{ url: string }>('/admin/relay/slack', {}),
    // The link also shows below, in case the browser blocks the new tab.
    onSuccess: ({ url }) => { setSlackUrl(url); window.open(url, '_blank', 'noopener,noreferrer'); },
  });
  const slackUnlink = useMutation({
    mutationFn: () => api.delete<{ unlinked: boolean }>('/admin/relay/slack'),
    onSuccess: ({ unlinked }) => { setSlackUrl(null); setNotice(unlinked ? 'Slack workspace unlinked.' : 'No Slack workspace was linked.'); return refresh(); },
  });
  const relay = status.data;
  const failed = status.error ?? enroll.error ?? leave.error ?? toggle.error ?? slackLink.error ?? slackUnlink.error;
  const busy = enroll.isPending || leave.isPending;

  return (
    <div className="space-y-5 max-w-2xl">
      <div>
        <h2 className="text-lg font-extrabold tracking-tighter text-on-surface">Relay</h2>
        <p className="text-sm text-on-surface-variant mt-1">
          Optional. The hosted relay lets this install use a shared Telegram bot and Slack app, push to the official mobile app and receive public webhooks
          without a tunnel. Your own bot tokens, Firebase setup and tunnel keep working without it.
          The relay sees the messages it forwards and keeps them until this install fetches them, at most 24 hours.
        </p>
      </div>

      {failed && <p role="alert" className="text-sm text-error">{failed.message}</p>}
      {notice && <p role="status" className="text-sm text-on-surface">{notice}</p>}
      {status.isLoading && <Loader2 className="w-4 h-4 animate-spin text-on-surface-variant" aria-label="Loading" />}

      {relay?.policyDisabled && (
        <p className="text-sm text-on-surface">The policy file of this Octipus turns the relay off.</p>
      )}

      {relay && !relay.policyDisabled && !relay.enrolled && (
        <form className="flex flex-wrap items-end gap-2" onSubmit={event => { event.preventDefault(); if (invite.trim()) enroll.mutate(); }}>
          <label className="flex-1 min-w-60 text-sm text-on-surface">
            Invite code for {relay.url}
            <input value={invite} onChange={event => setInvite(event.target.value)} autoComplete="off" spellCheck={false}
              className="mt-1 block w-full rounded-lg border border-outline-variant bg-surface px-3 py-2 font-mono text-sm" />
          </label>
          <button type="submit" disabled={busy || !invite.trim()}
            className="px-4 py-2 bg-primary text-on-primary rounded-lg hover:opacity-90 font-medium text-sm disabled:opacity-50">
            {enroll.isPending ? 'Enrolling…' : 'Enroll'}
          </button>
        </form>
      )}

      {relay?.enrolled && (
        <div className="p-4 bg-surface-container-low rounded-lg space-y-2 text-sm text-on-surface">
          <p>Enrolled at <strong>{relay.url}</strong> as <code>{relay.instanceId}</code>.</p>
          <p>
            {relay.lastPollOk ? `Last fetched ${when(relay.lastPollOk)}.` : relay.running ? 'Connecting…' : 'Not connected.'}
            {relay.lastError && <span className="text-error"> {relay.lastError}</span>}
          </p>
          {confirmLeave ? (
            <div className="flex flex-wrap items-center gap-2">
              <span>Leave the relay? Features that use it stop working.</span>
              <button type="button" disabled={busy} onClick={() => leave.mutate()}
                className="px-3 py-1.5 rounded-lg bg-error text-on-error text-sm disabled:opacity-50">
                {leave.isPending ? 'Leaving…' : 'Leave'}
              </button>
              <button type="button" disabled={busy} onClick={() => setConfirmLeave(false)}
                className="px-3 py-1.5 rounded-lg border border-outline-variant hover:bg-surface-container text-sm">Cancel</button>
            </div>
          ) : (
            <button type="button" disabled={busy} onClick={() => setConfirmLeave(true)}
              className="px-3 py-1.5 rounded-lg border border-outline-variant hover:bg-surface-container text-sm disabled:opacity-50">
              Leave…
            </button>
          )}
        </div>
      )}

      {relay && (
        <fieldset className="space-y-2" disabled={toggle.isPending}>
          <legend className="text-sm font-medium text-on-surface mb-1">Features</legend>
          {FEATURES.map(([key, label, note]) => (
            <label key={key} className="flex items-center gap-2 text-sm text-on-surface">
              <input type="checkbox" role="switch" checked={relay.features[key]} onChange={event => toggle.mutate([key, event.target.checked])} />
              {label} {note && <span className="text-on-surface-variant">({note})</span>}
            </label>
          ))}
          {relay.telegramActive && (
            <p className="text-sm text-on-surface-variant">Telegram runs on the relay&apos;s bot. Users link their chat under Link account.</p>
          )}
          {relay.slackActive && (
            <div className="flex flex-wrap items-center gap-2 text-sm text-on-surface">
              <span className="text-on-surface-variant">
                Slack runs on the relay&apos;s app.{' '}
                {relay.slackLinked === true ? 'A workspace is linked.' : relay.slackLinked === false ? 'No workspace is linked yet.' : 'The relay did not say whether a workspace is linked.'}
                {' '}Users link their accounts by sending <code>link</code> to the app.
              </span>
              <button type="button" disabled={slackLink.isPending} onClick={() => slackLink.mutate()}
                className="px-3 py-1.5 rounded-lg border border-outline-variant hover:bg-surface-container text-sm disabled:opacity-50">
                {slackLink.isPending ? 'Opening…' : 'Link Slack workspace'}
              </button>
              {relay.slackLinked !== false && (
                <button type="button" disabled={slackUnlink.isPending} onClick={() => { if (window.confirm('Unlink the Slack workspace? The app is removed from it.')) slackUnlink.mutate(); }}
                  className="px-3 py-1.5 rounded-lg border border-outline-variant hover:bg-surface-container text-sm disabled:opacity-50">
                  {slackUnlink.isPending ? 'Unlinking…' : 'Unlink Slack workspace'}
                </button>
              )}
              {slackUrl && relay.slackLinked !== true && (
                <a href={slackUrl} target="_blank" rel="noopener noreferrer" className="underline">Open the Slack link</a>
              )}
            </div>
          )}
          {relay.features.ingress && relay.ingressUrl && (
            <div className="text-sm text-on-surface space-y-1">
              <p>Public webhook address: give senders this base followed by the webhook path, e.g. <code>/api/webhooks/github</code>.</p>
              <div className="flex flex-wrap items-center gap-2">
                <code className="break-all">{relay.ingressUrl}</code>
                <button type="button" onClick={() => { void navigator.clipboard.writeText(relay.ingressUrl ?? '').then(() => setCopied(true)); }}
                  className="px-3 py-1.5 rounded-lg border border-outline-variant hover:bg-surface-container text-sm">
                  {copied ? 'Copied' : 'Copy'}
                </button>
              </div>
            </div>
          )}
        </fieldset>
      )}
    </div>
  );
}
