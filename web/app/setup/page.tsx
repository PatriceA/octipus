'use client';

import { useQuery } from '@tanstack/react-query';
import { Navigate } from 'react-router-dom';
import { EntryPanel } from '@/components/ui/entry-panel';
import { getApiUrl } from '@/lib/api';

async function fetchSetupStatus(signal: AbortSignal): Promise<boolean> {
  const response = await fetch(`${getApiUrl()}/settings/setup-status`, { cache: 'no-store', signal });
  if (!response.ok) throw new Error(`The setup status request returned HTTP ${response.status}.`);
  const status = (await response.json()) as { setupComplete?: unknown } | null;
  if (typeof status?.setupComplete !== 'boolean') throw new Error('The server did not return a setup status.');
  return status.setupComplete;
}

/** Public status page for the host setup run by the operator. */
export default function SetupRedirectPage() {
  const { data: complete, isPending, isFetching, isError, refetch } = useQuery({
    queryKey: ['host-setup-status', getApiUrl()],
    queryFn: ({ signal }) => fetchSetupStatus(signal),
    staleTime: 0,
    networkMode: 'always',
    retry: false,
  });

  if (!isError && complete) return <Navigate to="/" replace />;

  const title = isPending ? 'Checking host setup' : isError ? 'Host setup status unavailable' : 'Host setup is incomplete';
  return <EntryPanel title={title}>
    <div className="space-y-3 text-center text-sm text-on-surface-variant">
      {isPending ? <p role="status">Checking whether the Octipus server is set up…</p>
        : isError ? <p role="alert">Octipus could not check the server. Check your connection or contact the person who runs this installation, then try again.</p>
          : <p>The person who runs this installation needs to run <code className="rounded-md bg-surface-container-high px-1.5 py-0.5 font-mono text-on-surface">octi setup</code> on the host. Check again once setup finishes.</p>}
      {!isPending && <button type="button" disabled={isFetching} onClick={() => void refetch()}
        className="rounded-full bg-primary px-4 py-2 font-semibold text-on-primary hover:bg-primary-dim disabled:opacity-50">
        {isFetching ? 'Checking…' : 'Check again'}
      </button>}
    </div>
  </EntryPanel>;
}
