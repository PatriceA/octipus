'use client';

import { createContext, useContext, useState, useEffect, useCallback, useRef, type ReactNode } from 'react';
import { useQueryClient } from '@tanstack/react-query';
import { useRouter } from 'next/navigation';
import { loginPathReturningTo } from '../../src/shared/return-to';
import { isPublicPath } from './public-routes';
import { api, ApiError } from './api';
import { clearChatDrafts } from './chat-drafts';
import { forgetWorkspace } from './last-workspace';
import { clearNoteDrafts } from './note-drafts';
import { forgetUnsentLines } from './unsent-line';
import { forgetSubscription } from './web-push';

interface User {
  id: string;
  username: string;
  isAdmin: boolean;
  /** Runs on the install's models; else only on its own (Settings → My models). */
  installModels?: boolean;
}

interface AuthContextValue {
  user: User | null;
  token: string | null;
  isAuthenticated: boolean;
  isLoading: boolean;
  login: (token: string, user: User) => void;
  /** Rejects when the server could not end the session: the user is still signed in. */
  logout: () => Promise<void>;
}

const AuthContext = createContext<AuthContextValue>({
  user: null,
  token: null,
  isAuthenticated: false,
  isLoading: true,
  login: () => {},
  logout: async () => {},
});

export function useAuth() {
  return useContext(AuthContext);
}

export function AuthProvider({ children }: { children: ReactNode }) {
  const [user, setUser] = useState<User | null>(null);
  // Seed from localStorage at init so the synchronous read isn't a setState
  // inside the mount effect (react-hooks/set-state-in-effect).
  const [token, setToken] = useState<string | null>(() =>
    typeof window !== 'undefined' ? localStorage.getItem('auth_token') : null
  );
  const [isLoading, setIsLoading] = useState(true);
  const router = useRouter();
  const queryClient = useQueryClient();
  const userId = useRef<string | null>(null);
  /** What was read for one account is never shown to the next one in this tab. */
  const become = useCallback((next: User | null) => {
    if (userId.current !== (next?.id ?? null)) queryClient.clear();
    userId.current = next?.id ?? null;
    setUser(next);
  }, [queryClient]);

  const clearSession = useCallback(() => {
    setToken(null);
    api.setToken(null);
    become(null);
    localStorage.removeItem('assistant-user');
  }, [become]);

  const logout = useCallback(async () => {
    // The next account on this browser must not get this one's pushes.
    await forgetSubscription().catch(err => console.warn('push subscription not removed', err));
    // Only the server can end the session: scripts cannot remove its cookie.
    await api.post('/auth/logout');
    // Drafts kept in this browser belong to the account leaving.
    clearNoteDrafts();
    clearChatDrafts();
    forgetWorkspace();
    forgetUnsentLines();
    clearSession();
    router.push('/login');
  }, [clearSession, router]);

  // Listen for auth:expired events from API client. On the sign-in page itself
  // a 401 is a wrong password or a TOTP prompt, and navigating would drop the
  // page's `returnTo`; on another public page (an invite) it is a visitor not
  // signed in yet; anywhere else, sign in again and come back here.
  useEffect(() => {
    const handleExpired = () => {
      clearSession();
      const { pathname, search } = window.location;
      if (isPublicPath(pathname)) return;
      router.push(loginPathReturningTo(pathname + search));
    };
    window.addEventListener('auth:expired', handleExpired);
    return () => window.removeEventListener('auth:expired', handleExpired);
  }, [clearSession, router]);

  const login = useCallback((newToken: string, newUser: User) => {
    if (newToken) {
      setToken(newToken);
      api.setToken(newToken);
    }
    become(newUser);
    localStorage.setItem('assistant-user', JSON.stringify(newUser));
  }, [become]);

  // Validate token on mount
  useEffect(() => {
    const existingToken = localStorage.getItem('auth_token');
    if (existingToken) {
      api.setToken(existingToken);
    }

    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;
    // A busy backend has not invalidated the login. Keep the loading gate
    // closed and retry after its cooldown, without discarding credentials.
    const validate = async () => {
      try {
        const data = await api.get<User>('/auth/me');
        if (cancelled) return;
        become({ id: data.id, username: data.username, isAdmin: data.isAdmin, installModels: data.installModels });
        setIsLoading(false);
      } catch (error) {
        if (cancelled) return;
        if (error instanceof ApiError && error.status === 429) {
          retryTimer = setTimeout(() => { void validate(); }, Math.max(1000, error.retryAfterMs) + Math.random() * 1000);
          return;
        }
        api.setToken(null);
        setToken(null);
        localStorage.removeItem('auth_token');
        localStorage.removeItem('assistant-user');
        setIsLoading(false);
      }
    };
    void validate();
    return () => { cancelled = true; clearTimeout(retryTimer); };
  }, [become]);

  return (
    <AuthContext.Provider value={{ user, token, isAuthenticated: !!user, isLoading, login, logout }}>
      {children}
    </AuthContext.Provider>
  );
}
