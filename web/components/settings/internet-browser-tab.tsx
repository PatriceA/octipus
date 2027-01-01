'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import Link from 'next/link';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';

type CapabilityCheck = {
  toolId: string;
  available: boolean;
  degraded: boolean;
  reason: string | null;
  checkedAt: string | null;
};

const capabilitiesQuery = {
  queryKey: ['installation-capabilities'] as const,
  queryFn: () => api.get<CapabilityCheck[]>('/capabilities'),
  retry: false,
};

const checkLabels = [
  { id: 'websearch', label: 'Web search' },
  { id: 'browser', label: 'Server browser' },
];

function capabilityStatus(check: CapabilityCheck | undefined) {
  if (!check) return 'No result';
  if (check.toolId === 'websearch' && (check.reason?.includes('Live check skipped') || check.reason?.includes('Run capability checks'))) return 'Untested';
  if (!check.available) return 'Unavailable';
  return check.degraded ? 'Degraded' : 'Available';
}

function InternetChecks() {
  const client = useQueryClient();
  const checks = useQuery(capabilitiesQuery);
  const probe = useMutation({
    mutationFn: async () => {
      await api.post('/capabilities/probe');
      return client.fetchQuery({ ...capabilitiesQuery, staleTime: 0 });
    },
  });

  return (
    <section aria-labelledby="internet-checks" className="space-y-3 rounded-xl border border-outline-variant bg-surface-container-low p-4">
      <h2 id="internet-checks">Installation checks</h2>
      <p className="text-sm text-on-surface-variant" id="internet-check-description">
        Running checks refreshes installation capabilities. The web search check sends the sample query
        “Rust programming language documentation” to the configured search service or Mwmbl.
      </p>
      <button
        type="button"
        aria-describedby="internet-check-description"
        disabled={probe.isPending || checks.isFetching}
        onClick={() => probe.mutate()}
        className="border border-outline-variant px-3 py-2 text-sm font-medium text-primary hover:bg-surface-container-high disabled:opacity-60"
      >
        Run capability checks
      </button>
      <div role="status" className="text-sm text-on-surface-variant">
        {probe.isPending ? 'Running capability checks…'
          : probe.isSuccess ? 'Capability checks updated.'
          : checks.isPending && 'Loading saved checks…'}
      </div>
      {(probe.error || checks.error) && <p role="alert" className="text-sm text-error">
        {probe.error ? 'Could not refresh capability checks.' : 'Could not load saved capability checks.'}
        {' '}{(probe.error ?? checks.error)?.message}
      </p>}
      {!checks.isPending && <dl className="divide-y divide-outline-variant">
        {checkLabels.map(({ id, label }) => {
          const check = checks.data?.find(row => row.toolId === id);
          return <div key={id} className="space-y-1 py-3 last:pb-0">
            <dt className="text-sm font-medium">{label}</dt>
            <dd className="space-y-1 text-sm text-on-surface-variant">
              <p>{capabilityStatus(check)}</p>
              {check?.reason && <p className="break-words">{check.reason}</p>}
              {check?.checkedAt && <p className="text-xs">Checked <time dateTime={check.checkedAt}>
                {new Date(check.checkedAt).toLocaleString()}
              </time></p>}
            </dd>
          </div>;
        })}
      </dl>}
    </section>
  );
}

export function InternetBrowserTab({ isAdmin }: { isAdmin: boolean }) {
  return (
    <div className="space-y-5">
      <PageHeader title="Internet & browser" />
      {isAdmin && <InternetChecks />}
      <section aria-labelledby="web-access" className="space-y-2">
        <h2 id="web-access">Search and read public pages</h2>
        <p className="text-sm text-on-surface-variant">
          Octipus can search the web and read public pages directly over HTTP on both native and Docker installations.
          This works without a browser. By default, search uses Mwmbl.
        </p>
        <p>
          Public PDF links up to 4 MiB can be read through the first 50 pages if they contain text.
          For PDFs, direct installations need Poppler’s <code>pdftotext</code>. The Docker image includes it.
        </p>
        <p className="text-sm text-on-surface-variant">
          To prefer a SearXNG instance, set <code>SEARXNG_URL</code> in the server environment and restart Octipus.
          The instance must allow JSON search results and be reachable from the server.
          You can also configure Brave Search with <code>OCTIPUS_BRAVE_SEARCH_KEY</code>.
          When the primary service fails, queries may go to another provider, including Google or DuckDuckGo.
          Set <code>OCTIPUS_SEARCH_FALLBACK=off</code> to restrict searches to the primary provider.
        </p>
      </section>
      <section aria-labelledby="server-browser" className="space-y-2">
        <h2 id="server-browser">JavaScript pages and browser automation</h2>
        <p className="text-sm text-on-surface-variant">
          Reading pages that need JavaScript, interacting with pages, and taking screenshots require Chrome or Chromium on the server.
        </p>
        <dl className="space-y-2 text-sm text-on-surface-variant">
          <div>
            <dt className="font-medium text-on-surface">Native installation</dt>
            <dd>Install Chrome or Chromium on the machine running Octipus. Set <code>OCTIPUS_CHROMIUM_PATH</code> to the executable if Octipus cannot find it, then restart Octipus.</dd>
          </div>
          <div>
            <dt className="font-medium text-on-surface">Docker installation</dt>
            <dd>The Octipus Docker image includes Chromium for the server browser.</dd>
          </div>
        </dl>
      </section>
      <section aria-labelledby="personal-browser" className="space-y-2">
        <h2 id="personal-browser">Personal browser sessions</h2>
        <p className="text-sm text-on-surface-variant">
          Use the optional Octipus browser extension when Octipus needs to work in tabs where you are already signed in.
          The extension runs in your desktop browser and connects to your Octipus server.
        </p>
        <ol className="list-decimal space-y-1 pl-5 text-sm text-on-surface-variant">
          <li>In Chrome or Chromium, open the extensions page and turn on Developer mode.</li>
          <li>Choose <strong>Load unpacked</strong> and select the <code>browser-extension</code> folder from Octipus.</li>
          <li>In the extension, enter your Octipus backend address and a personal access token, then select <strong>Connect</strong>. The extension badge shows <strong>ON</strong> when connected.</li>
        </ol>
        <div className="flex flex-wrap gap-x-4 gap-y-2 text-sm">
          <Link href="/settings?tab=api-tokens" className="text-primary underline underline-offset-2">Manage API tokens</Link>
          <a href="https://github.com/PatriceA/octipus/blob/main/docs/BROWSER-EXTENSION.md#setup" className="text-primary underline underline-offset-2">Browser extension setup guide</a>
        </div>
      </section>
    </div>
  );
}
