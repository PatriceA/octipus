'use client';

import { type AntigravitySignIn, subscriptionLogin } from '@/lib/subscription-login';
import { SubscriptionLoginInfo } from './subscription-login';

const LOGIN = subscriptionLogin({ provider: 'cli', modelId: 'cli/antigravity' });

const METHODS: Array<{ id: AntigravitySignIn; name: string; note: string }> = [
  { id: 'google-account', name: 'Google account', note: 'Uses the login of this machine. Sign in once by running “agy” there as the user Octipus runs as.' },
  { id: 'api-key', name: 'Gemini API key', note: 'Uses gemini_api_key from the Secrets page, or GEMINI_API_KEY of the server. Billed by use, not by your subscription.' },
  { id: 'google-cloud', name: 'Google Cloud (Gemini Enterprise, formerly Vertex AI)', note: 'Uses the application default credentials of the server and GOOGLE_CLOUD_PROJECT. Billed to that project.' },
];

/** How an Antigravity model signs in. Every method is open to choose. */
export function AntigravitySignInPicker({ value, onChange }: { value: AntigravitySignIn; onChange: (value: AntigravitySignIn) => void }) {
  return (
    <fieldset className="space-y-2">
      <legend className="block text-sm font-medium text-on-surface-variant mb-1">Sign-in</legend>
      {METHODS.map((method) => {
        const choice = (
          <label className="flex items-start gap-2 cursor-pointer text-sm text-on-surface">
            <input
              type="radio"
              name="antigravity-sign-in"
              checked={value === method.id}
              onChange={() => onChange(method.id)}
              className="w-4 h-4 mt-0.5 text-primary focus:ring-primary"
            />
            <span>
              {method.name}
              <span className="block text-xs mt-0.5 text-on-surface-variant">{method.note}</span>
            </span>
          </label>
        );
        return (
          <div key={method.id}>
            {method.id === 'google-account' && LOGIN ? <SubscriptionLoginInfo login={LOGIN} label={choice} /> : choice}
          </div>
        );
      })}
    </fieldset>
  );
}
