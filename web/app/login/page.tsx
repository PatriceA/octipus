'use client';

import { EntryPanel } from '@/components/ui/entry-panel';
import { useQuery } from '@tanstack/react-query';
import { Eye, EyeOff, Loader2 } from 'lucide-react';
import { useRouter, useSearchParams } from 'next/navigation';
import { useState } from 'react';
import { useLocation } from 'react-router-dom';
import { isSafeReturnTo } from '../../../src/shared/return-to';
import type { RegistrationInfo } from '../../../src/shared/spaces';
import { ApiError, api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { cn } from '@/lib/utils';
import { rememberWorkspaceSelection } from '@/lib/workspace-context';

// The desktop client is cross-origin to the backend, so the HttpOnly session
// cookie set by `/auth/login` is never sent back (SameSite) — auth silently
// fails. Native clients use `/auth/login-mobile`, which returns a bearer token
// in the body that the api client stores and sends via the Authorization
// header (cross-origin safe). Baked at build time (see next.config.mjs).
const IS_DESKTOP_BUILD = process.env.NEXT_PUBLIC_DESKTOP_BUILD === '1';
const LOGIN_ENDPOINT = IS_DESKTOP_BUILD ? '/auth/login-mobile' : '/auth/login';

interface SignInResponse {
  token?: string;
  user?: { id: string; username: string; isAdmin: boolean };
  returnTo?: string;
  /** Registering with an invite link joined this space (S6). */
  joinedSpaceId?: string;
  error?: string;
}

/**
 * What another page hands the login page in the history state: where to go
 * after signing in, and the invite token to redeem with a new account.
 */
export interface LoginNavigationState {
  returnTo?: string;
  invite?: string;
}

/** A 401 that asks for the second factor rather than rejecting the password. */
function isTotpChallenge(err: unknown): boolean {
  return err instanceof ApiError && err.status === 401 && err.body.requiresTOTP === true;
}

export default function LoginPage() {
  const router = useRouter();
  const { login } = useAuth();
  // `?returnTo=` is attacker-controllable; anything but a same-origin path is
  // ignored. Captured once: the server echoes back what it validated.
  const searchParams = useSearchParams();
  // The invite page passes its return path and token in the history state,
  // never in this page's URL (the token is a bearer secret).
  const navState = (useLocation().state ?? null) as LoginNavigationState | null;
  const requestedReturnTo = typeof navState?.returnTo === 'string' ? navState.returnTo : searchParams.get('returnTo');
  const [returnTo] = useState(() => (isSafeReturnTo(requestedReturnTo) ? requestedReturnTo : undefined));
  // `?mode=register` opens on the register tab (the invite page's Register link).
  const [isLogin, setIsLogin] = useState(() => searchParams.get('mode') !== 'register');
  // The invite link the visitor came from, redeemed with the account (S6).
  const [inviteToken] = useState(() => (typeof navState?.invite === 'string' && navState.invite ? navState.invite : undefined));
  // The install's registration mode (`security.registration`): closed hides
  // registering, invite_only needs an invite link. The first account always may.
  const registration = useQuery({
    queryKey: ['auth', 'registration'],
    queryFn: () => api.get<RegistrationInfo>('/auth/registration'),
    retry: false,
  });
  const mode = registration.data ? (registration.data.firstAccount ? 'open' : registration.data.mode) : null;
  const registerHidden = mode === 'closed';
  const inviteMissing = mode === 'invite_only' && !inviteToken;
  // The first account from another machine needs the code in the server's log.
  const setupCodeRequired = registration.data?.firstAccount === true && registration.data.setupCodeRequired === true;
  const showLogin = isLogin || registerHidden;
  const [showPassword, setShowPassword] = useState(false);
  const [isLoading, setIsLoading] = useState(false);
  const [error, setError] = useState('');

  const [totpRequired, setTotpRequired] = useState(false);
  const [totpCode, setTotpCode] = useState('');

  const [formData, setFormData] = useState({
    username: '',
    email: '',
    password: '',
    confirmPassword: '',
    setupCode: '',
  });

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError('');
    setIsLoading(true);

    try {
      if (!showLogin && formData.password !== formData.confirmPassword) {
        setError('passwords do not match');
        setIsLoading(false);
        return;
      }

      const endpoint = showLogin ? LOGIN_ENDPOINT : '/auth/register';
      const body = showLogin
        ? { username: formData.username, password: formData.password, returnTo }
        : {
            username: formData.username,
            email: formData.email,
            password: formData.password,
            returnTo,
            inviteToken,
            setupCode: setupCodeRequired ? formData.setupCode : undefined,
          };

      let data: SignInResponse;
      try {
        data = await api.post<SignInResponse>(endpoint, body);
      } catch (err) {
        // The password was right and the account has TOTP on: the server
        // answers 401 `{ requiresTOTP: true }`; ask for the code and resubmit.
        if (showLogin && isTotpChallenge(err)) {
          setTotpRequired(true);
          return;
        }
        throw err;
      }

      if (data.error) throw new Error(data.error);

      if (data.user) {
        // Desktop registration creates a cookie-only session; exchange the
        // credentials for a bearer token so cross-origin requests authenticate.
        let token = data.token || '';
        if (IS_DESKTOP_BUILD && !token && !showLogin) {
          const m = await api.post<{ token?: string }>('/auth/login-mobile', {
            username: formData.username,
            password: formData.password,
          });
          token = m.token || '';
        }
        // The invite was redeemed with the account: land in its space, not
        // back on the (now used) invite link.
        if (data.joinedSpaceId) rememberWorkspaceSelection(data.joinedSpaceId);
        login(token, {
          id: data.user.id,
          username: data.user.username,
          isAdmin: data.user.isAdmin,
        });
        router.push(data.joinedSpaceId ? '/' : data.returnTo ?? '/');
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : 'authentication failed');
    } finally {
      setIsLoading(false);
    }
  };

  const handleTotpVerify = async (e: React.FormEvent) => {
    e.preventDefault();
    setError('');
    setIsLoading(true);
    try {
      const data = await api.post<SignInResponse>(LOGIN_ENDPOINT, {
        username: formData.username,
        password: formData.password,
        totpCode,
        returnTo,
      });
      if (data.error) throw new Error(data.error);
      if (data.user) {
        login(data.token || '', {
          id: data.user.id,
          username: data.user.username,
          isAdmin: data.user.isAdmin,
        });
        router.push(data.returnTo ?? '/');
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : 'verification failed');
    } finally {
      setIsLoading(false);
    }
  };

  const inputClass =
    'w-full px-3 py-2 bg-surface-container-low border border-outline-variant/60 rounded-lg text-[13px] text-on-surface placeholder-on-surface-variant focus:outline-none focus:border-primary transition-colors';
  const labelClass = 'block text-sm capitalize text-on-surface-variant mb-1';

  return (
    <EntryPanel title="Octipus">
      {totpRequired ? (
        <div className="space-y-3">
          <p className="text-[12px] text-on-surface-variant">
            Enter the 6-digit code from your authenticator app.
          </p>
          <form onSubmit={handleTotpVerify} className="space-y-3">
            <input
              type="text"
              aria-label="Verification code" autoComplete="one-time-code" inputMode="numeric"
              value={totpCode}
              onChange={(e) => setTotpCode(e.target.value.replace(/\D/g, '').slice(0, 6))}
              placeholder="000000"
              className="w-full px-3 py-3 text-center text-2xl tracking-[0.5em] bg-surface-container-low border border-outline-variant/60 rounded-lg text-on-surface placeholder-on-surface-variant focus:outline-none focus:border-primary"
              autoFocus
              required
            />
            {error && (
              <div className="px-2 py-1.5 border border-error/60 bg-error-container/40 rounded-lg text-[12px] text-error">
                ! {error}
              </div>
            )}
            <button
              type="submit"
              disabled={isLoading || totpCode.length !== 6}
              className="w-full py-2 bg-primary text-on-primary rounded-lg hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed flex items-center justify-center gap-2 text-[13px]"
            >
              {isLoading ? <Loader2 className="w-4 h-4 animate-spin" /> : 'Verify'}
            </button>
            <button
              type="button"
              onClick={() => { setTotpRequired(false); setTotpCode(''); setError(''); }}
              className="w-full text-[12px] text-on-surface-variant hover:text-on-surface"
            >
              ← back to login
            </button>
          </form>
        </div>
      ) : (
        <div className="overflow-hidden">
          <div className="flex gap-1 rounded-xl bg-surface-container-low p-1">
            <button
              type="button"
              aria-pressed={showLogin}
              onClick={() => setIsLogin(true)}
              className={cn(
                'flex-1 rounded-lg py-2 text-center text-sm capitalize transition-colors',
                showLogin
                  ? 'bg-primary-container/40 text-primary'
                  : 'text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high'
              )}
            >
              sign in
            </button>
            {/* Registration closed (`security.registration`): no register tab. */}
            {!registerHidden && (
              <button
                type="button"
                aria-pressed={!showLogin}
                data-testid="register-tab"
                onClick={() => setIsLogin(false)}
                className={cn(
                  'flex-1 rounded-lg py-2 text-center text-sm capitalize transition-colors',
                  !showLogin
                    ? 'bg-primary-container/40 text-primary'
                    : 'text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high'
                )}
              >
                register
              </button>
            )}
          </div>

          {!showLogin && inviteMissing ? (
            <div className="p-4 space-y-2" data-testid="invite-required">
              <p className="text-[13px] text-on-surface">invite required</p>
              <p className="text-[12px] text-on-surface-variant">
                This install registers new accounts from an invite link only. Ask a member of a shared space for one,
                open it, and register from there.
              </p>
            </div>
          ) : (
          <form onSubmit={handleSubmit} className="pt-5 space-y-4">
            <div>
              <label htmlFor="login-username" className={labelClass}>username</label>
              <input
                type="text"
                id="login-username" value={formData.username}
                onChange={(e) => setFormData({ ...formData, username: e.target.value })}
                placeholder="alice"
                className={inputClass}
                required
              />
            </div>

            {!showLogin && (
              <div>
                <label htmlFor="login-email" className={labelClass}>email</label>
                <input
                  type="email"
                  id="login-email" value={formData.email}
                  onChange={(e) => setFormData({ ...formData, email: e.target.value })}
                  placeholder="alice@example.com"
                  className={inputClass}
                  required={!showLogin}
                />
              </div>
            )}

            <div>
              <label htmlFor="login-password" className={labelClass}>password</label>
              <div className="relative">
                <input
                  type={showPassword ? 'text' : 'password'}
                  id="login-password" value={formData.password}
                  onChange={(e) => setFormData({ ...formData, password: e.target.value })}
                  placeholder="••••••••"
                  className={cn(inputClass, 'pr-9')}
                  required
                />
                <button
                  type="button"
                  onClick={() => setShowPassword(!showPassword)}
                  aria-label={showPassword ? 'Hide password' : 'Show password'}
                  className="absolute right-2 top-1/2 -translate-y-1/2 text-on-surface-variant hover:text-on-surface"
                >
                  {showPassword ? <EyeOff className="w-4 h-4" /> : <Eye className="w-4 h-4" />}
                </button>
              </div>
            </div>

            {!showLogin && (
              <div>
                <label htmlFor="login-confirmPassword" className={labelClass}>confirm password</label>
                <input
                  type="password"
                  id="login-confirmPassword" value={formData.confirmPassword}
                  onChange={(e) => setFormData({ ...formData, confirmPassword: e.target.value })}
                  placeholder="••••••••"
                  className={inputClass}
                  required={!showLogin}
                />
              </div>
            )}

            {!showLogin && setupCodeRequired && (
              <div>
                <label htmlFor="login-setupCode" className={labelClass}>setup code</label>
                <input
                  type="text"
                  id="login-setupCode" value={formData.setupCode}
                  onChange={(e) => setFormData({ ...formData, setupCode: e.target.value })}
                  placeholder="ABCDE-FGHJK"
                  autoComplete="one-time-code"
                  spellCheck={false}
                  className={inputClass}
                  required
                />
                <p className="mt-1 text-[11px] text-on-surface-variant">
                  The first account becomes the administrator. From another machine it needs the setup code that the
                  server wrote to its log when it started.
                </p>
              </div>
            )}

            {error && (
              <div className="px-2 py-1.5 border border-error/60 bg-error-container/40 rounded-lg text-[12px] text-error">
                ! {error}
              </div>
            )}

            <button
              type="submit"
              disabled={isLoading}
              className="w-full py-2 bg-primary text-on-primary rounded-lg hover:bg-primary-dim disabled:opacity-50 disabled:cursor-not-allowed flex items-center justify-center gap-2 text-[13px]"
            >
              {isLoading ? (
                <>
                  <Loader2 className="w-4 h-4 animate-spin" />
                  {showLogin ? 'signing in…' : 'creating account…'}
                </>
              ) : (
                <>{showLogin ? 'sign in' : 'create account'}</>
              )}
            </button>
          </form>
          )}
        </div>
      )}
    </EntryPanel>
  );
}
