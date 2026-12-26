'use client';

/**
 * The apps a tool call of an answer came with (MCP Apps). The page is the
 * server's: it runs in `buildAppHostDocument`'s frames. A link or a suggested
 * message waits for a click in this card; a call of its server's tools goes
 * through the backend's permission check, which asks as it does for an agent.
 */
import { AppWindow, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { appAnswer, appStep, buildAppHostDocument, type McpAppCall, type McpAppStep } from '../../../src/shared/mcp-apps';
import { useInlineUiHost } from '@/components/chat/inline-ui/context';
import { api } from '@/lib/api';
import { randomUuid } from '@/lib/random-id';
import { useFrameFocusGuard } from '@/lib/frame-focus-guard';
import { useTheme } from '@/lib/theme';

const HEIGHT = { min: 80, start: 320, max: 800 };
/** Cards opened on this page stay open when the reply is swapped for its stored row. */
const opened = new Set<string>();

type State = { kind: 'closed' | 'loading' } | { kind: 'running'; doc: string; channel: string } | { kind: 'stopped'; why: string };

const STOPPED: Record<string, string> = {
  navigation: 'It tried to leave its page.',
  flood: 'It sent too many messages.',
};

function McpAppCard({ app, sessionId, live }: { app: McpAppCall; sessionId: string; live: boolean }) {
  const host = useInlineUiHost();
  const { dark } = useTheme();
  const [open, setOpen] = useState(() => live || opened.has(app.id));
  const [state, setState] = useState<State>({ kind: open ? 'loading' : 'closed' });
  const [height, setHeight] = useState(HEIGHT.start);
  const [ask, setAsk] = useState<McpAppStep['ask']>(undefined);
  const frame = useRef<HTMLIFrameElement | null>(null);
  const asking = useRef(false);
  const [calling, setCalling] = useState<string | null>(null);
  const busy = useRef(false);
  const title = `${app.serverId} · ${app.tool}`;

  useEffect(() => {
    if (!open) return;
    opened.add(app.id);
    let stale = false;
    api.get<{ html: string }>(`/sessions/${sessionId}/apps/${app.id}`).then(({ html }) => {
      if (stale) return;
      const channel = randomUuid();
      setState({ kind: 'running', channel, doc: buildAppHostDocument({ channel, title, html }) });
    }).catch((error: unknown) => {
      if (!stale) setState({ kind: 'stopped', why: error instanceof Error ? error.message : 'It could not be loaded.' });
    });
    return () => { stale = true; };
  }, [open, app.id, sessionId, title]);

  const stop = (why: string) => { setAsk(undefined); asking.current = false; setState({ kind: 'stopped', why }); };
  const channel = state.kind === 'running' ? state.channel : null;
  useFrameFocusGuard(!!channel, frame, () => stop('It tried to take the keyboard focus.'), channel);

  const post = (message: object) => {
    // The host frame has an opaque origin, so no origin can be named.
    // nosemgrep: javascript.browser.security.wildcard-postmessage-configuration.wildcard-postmessage-configuration -- target is our own sandboxed host frame
    frame.current?.contentWindow?.postMessage({ v: 1, ch: channel, type: 'rpc', message }, '*');
  };
  // One at a time: a page cannot stack up approval prompts.
  const call = async ({ id, method, params }: NonNullable<McpAppStep['call']>) => {
    const refused = host?.impersonating ? 'Not while acting as another user.' : busy.current ? 'Another call is running.' : null;
    if (refused) { post(appAnswer(id, false, refused)); return; }
    busy.current = true;
    setCalling(method === 'tools/call' ? String(params.name) : String(params.uri));
    try {
      const { result } = await api.post<{ result: unknown }>(`/sessions/${sessionId}/apps/${app.id}/call`, { method, params });
      post({ jsonrpc: '2.0', id, result });
    } catch (error) {
      post(appAnswer(id, false, error instanceof Error ? error.message : 'The call failed.'));
    } finally {
      busy.current = false;
      setCalling(null);
    }
  };
  const onFrame = useRef<(data: Record<string, unknown>) => void>(() => {});
  useEffect(() => {
    onFrame.current = (data) => {
      if (data.type === 'stopped') { stop(STOPPED[String(data.reason)] ?? 'It was stopped.'); return; }
      if (data.type !== 'rpc') return;
      const step = appStep(data.message, {
        call: app,
        theme: dark ? 'dark' : 'light',
        locale: navigator.language,
        timeZone: Intl.DateTimeFormat().resolvedOptions().timeZone,
      });
      step.send.forEach(post);
      if (step.height !== undefined) setHeight(Math.min(HEIGHT.max, Math.max(HEIGHT.min, step.height)));
      if (step.call) void call(step.call);
      if (!step.ask) return;
      // One question at a time, and no suggestions while an admin acts as the user.
      if (asking.current) post(appAnswer(step.ask.id, false, 'Another request is waiting.'));
      else if ('message' in step.ask && !host?.appendToComposer) post(appAnswer(step.ask.id, false));
      else { asking.current = true; setAsk(step.ask); }
    };
  });
  useEffect(() => {
    if (!channel) return;
    const listener = (event: MessageEvent) => {
      if (!frame.current || event.source !== frame.current.contentWindow) return;
      const data = event.data as Record<string, unknown> | null;
      if (data && data.v === 1 && data.src === 'octi-app-host' && data.ch === channel) onFrame.current(data);
    };
    window.addEventListener('message', listener);
    return () => window.removeEventListener('message', listener);
  }, [channel]);

  const answer = (ok: boolean) => {
    if (!ask) return;
    if (ok && 'link' in ask) window.open(ask.link, '_blank', 'noopener,noreferrer');
    if (ok && 'message' in ask) host?.appendToComposer?.(ask.message);
    post(appAnswer(ask.id, ok));
    asking.current = false;
    setAsk(undefined);
  };

  return (
    <section className="rounded-lg border border-outline-variant overflow-hidden text-sm" data-testid="mcp-app">
      <header className="flex items-center gap-2 px-3 py-1.5">
        <AppWindow className="h-4 w-4" aria-hidden />
        <span className="flex-1 truncate">App from {app.serverId}: {app.tool}</span>
        {!open && <button type="button" className="text-primary underline" onClick={() => { setOpen(true); setState({ kind: 'loading' }); }}>Show</button>}
        {open && <button type="button" aria-label="Close app" onClick={() => { opened.delete(app.id); setOpen(false); setAsk(undefined); asking.current = false; setState({ kind: 'closed' }); }}><X className="h-4 w-4" /></button>}
      </header>
      {state.kind === 'loading' && <p role="status" className="px-3 py-2">Loading…</p>}
      {state.kind === 'stopped' && <p role="alert" className="px-3 py-2">{state.why}</p>}
      {state.kind === 'running' && (
        <iframe
          ref={frame}
          title={title}
          sandbox="allow-scripts allow-forms"
          referrerPolicy="no-referrer"
          srcDoc={state.doc}
          data-testid="mcp-app-frame"
          style={{ width: '100%', height: `${height}px`, border: 0, display: 'block' }}
        />
      )}
      {calling && <p role="status" className="border-t border-outline-variant px-3 py-1.5">Calling {calling}…</p>}
      {ask && (
        <div className="border-t border-outline-variant px-3 py-2 space-y-2" role="group" aria-label="The app asks">
          <p>{'link' in ask ? 'The app wants to open this address:' : 'The app suggests this message:'}</p>
          <p className="whitespace-pre-wrap break-all max-h-32 overflow-auto">{'link' in ask ? ask.link : ask.message}</p>
          <div className="flex gap-3">
            <button type="button" className="text-primary underline" onClick={() => answer(true)}>{'link' in ask ? 'Open' : 'Add to my message'}</button>
            <button type="button" className="underline" onClick={() => answer(false)}>Dismiss</button>
          </div>
        </div>
      )}
    </section>
  );
}

export function McpApps({ apps, sessionId, live }: { apps: McpAppCall[]; sessionId: string; live: boolean }) {
  return <div className="w-full space-y-2">{apps.map((app) => <McpAppCard key={app.id} app={app} sessionId={sessionId} live={live} />)}</div>;
}
