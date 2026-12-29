'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { CheckCircle2, Trash2 } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useState } from 'react';
import { useSearchParams } from 'next/navigation';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';

/**
 * Link account — Phase 2d.
 *
 * Lands here from a Telegram / Slack / WhatsApp / Teams deep-link
 * that the channel adapter sends when it receives a message from an
 * unbound external_id. The adapter mints a 6-character one-time code
 * via `createPendingLink()` server-side and ships the code in the
 * deep-link's query string (or in the channel reply text if the
 * deep-link is unavailable).
 *
 * The user lands here, signs in if necessary, enters or confirms the
 * code, and the server creates a `channel_identities` row keyed to
 * their authenticated user. From that point on, channel adapters can
 * resolve the external_id back to this user without any further
 * action.
 *
 * The page also lists existing bindings with an unbind button so a
 * user can revoke a channel mapping if they switch accounts (e.g.
 * new Slack workspace).
 */

interface ChannelBinding {
  id: string;
  channelType: string;
  externalId: string;
  externalHandle: string | null;
  verifiedAt: string | null;
  createdAt: string;
}

export default function LinkAccountPage() {
  const queryClient = useQueryClient();
  const { isAuthenticated, isLoading } = useAuth();
  const searchParams = useSearchParams();
  // If the deep-link carried `?code=ABCDEF`, pre-fill it (lazy initial state —
  // the field stays editable afterwards).
  const [code, setCode] = useState(() => {
    const fromUrl = searchParams.get('code');
    return fromUrl ? fromUrl.toUpperCase().slice(0, 12) : '';
  });
  const [error, setError] = useState<string | null>(null);
  const [success, setSuccess] = useState<ChannelBinding | null>(null);

  // A Telegram link from the relay's bot, until it expires.
  const [botLink, setBotLink] = useState<{ url: string; qr: string; expiresAt: string } | null>(null);
  useEffect(() => {
    if (!botLink) return;
    const timer = setTimeout(() => setBotLink(null), Math.max(0, Date.parse(botLink.expiresAt) - Date.now()));
    return () => clearTimeout(timer);
  }, [botLink]);

  const { data, refetch } = useQuery({
    queryKey: ['channel-bindings'],
    queryFn: () => api.get<{ bindings: ChannelBinding[] }>('/auth/channel-bindings'),
    enabled: isAuthenticated,
    // While a bot link is open, the new chat shows up here once confirmed.
    refetchInterval: botLink ? 3_000 : false,
  });

  const redeemMutation = useMutation({
    mutationFn: (c: string) => api.post<ChannelBinding>('/auth/channel-bindings/redeem', { code: c }),
    onSuccess: (binding) => {
      setSuccess(binding);
      setCode('');
      setError(null);
      queryClient.invalidateQueries({ queryKey: ['channel-bindings'] });
    },
    onError: (err: Error) => {
      setError(humanizeRedeemError(err.message));
      setSuccess(null);
    },
  });

  const relayTelegram = useQuery({
    queryKey: ['relay-telegram-link'],
    queryFn: () => api.get<{ active: boolean }>('/me/relay/telegram-link'),
    enabled: isAuthenticated,
  });
  const botLinkMutation = useMutation({
    mutationFn: async () => {
      const { url, expiresAt } = await api.post<{ url: string; expiresAt: string }>('/me/relay/telegram-link', {});
      const QRCode = (await import('qrcode')).default;
      return { url, expiresAt, qr: await QRCode.toDataURL(url, { width: 220, margin: 2 }) };
    },
    onSuccess: setBotLink,
  });

  const unbindMutation = useMutation({
    mutationFn: ({ channelType, externalId }: { channelType: string; externalId: string }) =>
      api.delete(`/auth/channel-bindings/${channelType}/${encodeURIComponent(externalId)}`),
    onSuccess: () => refetch(),
  });

  if (isLoading) return <div className="p-8 text-on-surface-variant font-mono">loading…</div>;
  if (!isAuthenticated) {
    return (
      <div className="max-w-xl mx-auto p-4 space-y-3">
        <PageHeader
          title="Link account"
          description="sign in first, then return to this page to enter the code from your channel."
        />
        <a href="/login" className="inline-block px-4 py-2 bg-primary text-on-primary rounded-xs text-[13px] hover:bg-primary-dim">
          Go to sign in
        </a>
      </div>
    );
  }

  const handleSubmit = () => {
    const trimmed = code.trim().toUpperCase();
    if (trimmed.length < 6) return;
    redeemMutation.mutate(trimmed);
  };

  return (
    <div className="max-w-xl mx-auto p-4 sm:p-8 space-y-6">
      <PageHeader
        title="Link account"
        description="connect a telegram chat, slack dm, discord account, mattermost account, whatsapp number, or teams account to this user."
        actions={<Link className="text-sm text-primary hover:underline" href="/">Return to Desktop</Link>}
      />

      <div className="bg-surface-container rounded-2xl p-5 space-y-4">
        <h2 className="section-label">enter the code from your channel</h2>
        <p className="text-xs text-on-surface-variant">
          The channel sent you a 6-character code along with this page. Codes expire after 15 minutes.
        </p>
        <input
          type="text"
          value={code}
          onChange={(e) => setCode(e.target.value.toUpperCase().replace(/[^A-Z0-9]/g, '').slice(0, 12))}
          placeholder="ABCDEF"
          className="w-full bg-surface-container-high border border-outline-variant rounded-md py-3 px-4 text-on-surface text-center font-mono text-2xl tracking-widest focus:ring-1 focus:ring-primary"
        />
        <button
          type="button"
          onClick={handleSubmit}
          disabled={code.length < 6 || redeemMutation.isPending}
          className="w-full py-3 bg-primary text-on-primary rounded-lg font-medium hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
        >
          {redeemMutation.isPending ? 'Linking…' : 'Link this channel'}
        </button>
        {error && (
          <div className="p-2 bg-error-container/40 border border-error/60 rounded-xs text-sm text-error">! {error}</div>
        )}
        {success && (
          <div className="p-3 bg-tertiary-container/40 border border-tertiary/60 rounded-xs text-sm text-tertiary flex items-center gap-2">
            <CheckCircle2 className="w-4 h-4" />
            <span>
              Linked <code className="font-mono">{success.channelType}</code>:
              <span className="font-mono ml-1">{success.externalId}</span>
            </span>
          </div>
        )}
      </div>

      {relayTelegram.data?.active && (
        <div className="bg-surface-container rounded-2xl p-5 space-y-3">
          <h2 className="section-label">telegram</h2>
          <p className="text-xs text-on-surface-variant">
            Open the link on the device with Telegram, or scan the code, press Start and reply YES. The link works once, for 15 minutes.
          </p>
          <button
            type="button"
            onClick={() => botLinkMutation.mutate()}
            disabled={botLinkMutation.isPending}
            className="px-4 py-2 bg-primary text-on-primary rounded-lg font-medium hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
          >
            {botLinkMutation.isPending ? 'Creating link…' : 'Link with the Octipus bot'}
          </button>
          {botLinkMutation.error && <p role="alert" className="text-sm text-error">{botLinkMutation.error.message}</p>}
          {botLink && (
            <div className="space-y-2">
              <a href={botLink.url} target="_blank" rel="noreferrer" className="text-sm text-primary hover:underline break-all">{botLink.url}</a>
              <img src={botLink.qr} alt="QR code of the Telegram link" width={220} height={220} className="rounded-lg bg-white" />
            </div>
          )}
        </div>
      )}

      {data && data.bindings.length > 0 && (
        <div className="bg-surface-container rounded-2xl p-5 space-y-3">
          <h2 className="section-label">linked channels</h2>
          <div className="space-y-2 stagger">
            {data.bindings.map((b) => (
              <div key={b.id} className="flex items-center justify-between p-3 bg-surface-container-low border border-outline-variant/40 rounded-xs">
                <div className="min-w-0 flex-1">
                  <div className="flex items-center gap-2">
                    <span className="text-sm font-medium text-on-surface capitalize">{b.channelType}</span>
                    <code className="text-xs text-on-surface-variant font-mono truncate">{b.externalId}</code>
                  </div>
                  {b.externalHandle && (
                    <p className="text-xs text-on-surface-variant">{b.externalHandle}</p>
                  )}
                </div>
                <button
                  type="button"
                  onClick={() => unbindMutation.mutate({ channelType: b.channelType, externalId: b.externalId })}
                  className="ml-3 p-2 rounded-lg text-on-surface-variant hover:bg-surface-container-high hover:text-error cursor-pointer"
                  aria-label={`Unbind ${b.channelType}`}
                  title="Unbind"
                >
                  <Trash2 className="w-4 h-4" />
                </button>
              </div>
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

function humanizeRedeemError(raw: string): string {
  if (raw.includes('unknown_code')) return 'That code doesn’t match anything. Double-check the message from your channel.';
  if (raw.includes('expired')) return 'That code has expired. Send a fresh message in your channel to get a new one.';
  if (raw.includes('already_redeemed')) return 'That code was already used. Send a fresh message in your channel to get a new one.';
  if (raw.includes('already_bound_to_another_user')) return 'This channel account is already linked to a different Octipus user.';
  return raw || 'Could not link the channel.';
}
