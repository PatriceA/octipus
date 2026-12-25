'use client';

import { AlertTriangle, Info } from 'lucide-react';
import { type ReactNode, useId, useState } from 'react';
import { useAuth } from '@/lib/auth-context';
import { PROVIDER_TERMS_URL, sharingTerms, type SubscriptionLogin } from '@/lib/subscription-login';

function TermsLink() {
  return (
    <a href={PROVIDER_TERMS_URL} target="_blank" rel="noreferrer" className="underline">
      Subscription logins and provider terms
    </a>
  );
}

/** The ⓘ on a CLI model that runs on a subscription login, or on the choice of one (`label`). */
export function SubscriptionLoginInfo({ login, label }: { login: SubscriptionLogin; label?: ReactNode }) {
  const [open, setOpen] = useState(false);
  const id = useId();
  return (
    <div>
      <div className="flex justify-between">
        {label ?? <span className="text-on-surface-variant">Login</span>}
        <button
          type="button"
          aria-expanded={open}
          aria-controls={id}
          aria-label={`About the ${login.cli} login`}
          onClick={() => setOpen(!open)}
          className="inline-flex items-center gap-1 text-xs text-on-surface hover:text-primary cursor-pointer"
        >
          {!label && `${login.provider} account`} <Info className="w-3.5 h-3.5 shrink-0" aria-hidden />
        </button>
      </div>
      <p id={id} hidden={!open} className="mt-1 text-xs text-on-surface-variant">
        {login.cli} runs on the login of this machine. A subscription usually covers your own use.
        {login.cli === 'Antigravity' && ' Google permits running the unmodified Antigravity CLI from other tools.'}
        {login.cli === 'Copilot' && ' With a seat from work, your organisation decides whether you may use it this way, and it can see the usage.'}
        {' '}If other people use this install, check the provider&apos;s terms first. <TermsLink />
      </p>
    </div>
  );
}

/**
 * Shown to an admin where other accounts can run on the machine's logins. It
 * informs and nothing else; dismissing it is remembered per user and set of
 * logins, so a newly shared login shows it again.
 */
export function SharedLoginNotice({ logins, lead }: { logins: SubscriptionLogin[]; lead: string }) {
  const { user } = useAuth();
  const key = `octipus.sharedLoginNotice:${user?.id ?? ''}:${logins.map((l) => l.cli).join(',')}`;
  const [dismissed, setDismissed] = useState<string | null>(null);
  if (logins.length === 0 || dismissed === key || localStorage.getItem(key)) return null;
  return (
    <div role="note" aria-label="Shared subscription login" className="flex items-start gap-2 rounded-xs border border-warning/60 bg-warning-container/40 px-4 py-3 text-sm text-on-surface">
      <AlertTriangle className="mt-0.5 w-4 h-4 shrink-0 text-warning" aria-hidden />
      <p className="flex-1">
        {lead} {new Intl.ListFormat('en').format(logins.map((l) => l.cli))}. {sharingTerms(logins)} An API key or a
        local model avoids this. The choice is yours. <TermsLink />
      </p>
      <button
        type="button"
        onClick={() => { localStorage.setItem(key, new Date().toISOString()); setDismissed(key); }}
        className="shrink-0 text-xs underline cursor-pointer"
      >
        Dismiss
      </button>
    </div>
  );
}
