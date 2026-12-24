import { useState } from 'react';
import Link from 'next/link';
import { Loader2, X } from 'lucide-react';
import { api } from '@/lib/api';
import { promptHref } from '@/lib/prompt-link';
import { Portal } from '@/components/ui/portal';
import type { MCPServerSummary } from '../../../src/shared/mcp-config';
import list from '../../../src/shared/mcp-catalog.json';

export interface CatalogEntry {
  id: string; name: string; category: string; url: string; docs: string; about: string; note?: string; prompts: string[];
  /** `client`: sign-in with a client ID made at the vendor; `token`: a fixed token instead of a sign-in. */
  signIn: 'oauth' | 'client' | 'token' | 'optional' | 'none';
}

const CATALOG = list as CatalogEntry[];
const SIGN_IN: Record<CatalogEntry['signIn'], string> = {
  oauth: 'Sign in', client: 'Sign in with your own client ID', token: 'Access token', optional: 'Works without a sign-in', none: 'No sign-in',
};

/** First questions for a server that comes from the catalog. */
export function CatalogPrompts({ server }: { server: MCPServerSummary }) {
  const prompts = CATALOG.find(entry => entry.url === server.sseUrl)?.prompts;
  if (!prompts) return null;
  return <p className="px-4 pt-3 ml-8 text-xs text-on-surface-variant">Try: {prompts.map((prompt, i) => <span key={prompt}>
    {i > 0 && ' · '}<Link href={promptHref(prompt)} className="text-primary hover:underline">{prompt}</Link>
  </span>)}</p>;
}

export function McpCatalog({ servers, onClose, onAdded }: { servers: MCPServerSummary[]; onClose: () => void; onAdded: () => void }) {
  const [search, setSearch] = useState('');
  const [busy, setBusy] = useState('');
  const [error, setError] = useState('');
  const [tokenFor, setTokenFor] = useState('');
  const [token, setToken] = useState('');
  const words = search.toLowerCase().split(/\s+/).filter(Boolean);
  const found = CATALOG.filter(e => words.every(w => `${e.name} ${e.category} ${e.about}`.toLowerCase().includes(w)));

  async function add(entry: CatalogEntry) {
    if (entry.signIn === 'token' && tokenFor !== entry.id) { setTokenFor(entry.id); setToken(''); return; }
    setBusy(entry.id);
    setError('');
    try {
      await api.post('/mcp/servers', {
        name: entry.name, transport: 'streamable-http', sseUrl: entry.url, isEnabled: true, description: entry.about,
        ...(entry.signIn === 'token' && { headers: { Authorization: `Bearer ${token.trim()}` } }),
      });
      setTokenFor('');
      onAdded();
    } catch (err) {
      setError(`${entry.name}: ${err instanceof Error ? err.message : 'could not be added'}`);
    }
    setBusy('');
  }

  return <Portal><div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4">
    <div role="dialog" aria-modal="true" aria-labelledby="mcp-catalog-title" className="flex w-full max-w-3xl max-h-[90vh] flex-col rounded-xl bg-surface p-6">
      <div className="flex items-center justify-between">
        <h2 id="mcp-catalog-title" className="text-lg font-semibold">Hosted MCP servers</h2>
        <button aria-label="Close catalog" onClick={onClose} className="p-1 cursor-pointer"><X className="w-5 h-5" /></button>
      </div>
      <p className="mt-1 text-sm text-on-surface-variant">Run by the vendors themselves. What agents read and write there goes to the vendor. After adding one, choose Sign in on its card.</p>
      <input type="search" aria-label="Search the catalog" placeholder="Search" value={search} onChange={e => setSearch(e.target.value)}
        className="mt-4 w-full rounded border border-outline-variant bg-surface-container px-3 py-2" />
      {error && <p role="alert" className="mt-3 text-sm text-error">{error}</p>}
      <div className="mt-4 space-y-5 overflow-auto">
        {!found.length && <p className="text-sm text-on-surface-variant">Nothing found. Any other server can be added with Add Server.</p>}
        {[...new Set(found.map(e => e.category))].map(category => <section key={category} aria-label={category}>
          <h3 className="mb-2 text-sm font-medium text-on-surface-variant">{category}</h3>
          <ul className="grid gap-2 sm:grid-cols-2">{found.filter(e => e.category === category).map(entry => {
            const added = servers.some(s => s.sseUrl === entry.url);
            return <li key={entry.id} className="flex flex-col rounded-lg border border-outline-variant p-3 text-sm">
              <div className="flex items-start justify-between gap-2">
                <div className="min-w-0"><p className="font-medium">{entry.name}</p><p className="text-on-surface-variant">{entry.about}</p></div>
                {added ? <span className="shrink-0 py-1 text-on-surface-variant">Added</span>
                  : tokenFor !== entry.id && <button aria-label={`Add ${entry.name}`} disabled={!!busy} onClick={() => void add(entry)} className="shrink-0 rounded-lg px-2 py-1 text-primary hover:bg-primary-container/60 cursor-pointer disabled:opacity-50">
                    {busy === entry.id ? <Loader2 className="w-4 h-4 animate-spin" /> : 'Add'}
                  </button>}
              </div>
              {tokenFor === entry.id && !added && <form className="mt-2 flex gap-2" onSubmit={event => { event.preventDefault(); void add(entry); }}>
                <input type="password" autoComplete="new-password" required autoFocus aria-label={`Access token for ${entry.name}`} placeholder="Access token" value={token} onChange={e => setToken(e.target.value)}
                  className="min-w-0 flex-1 rounded border border-outline-variant bg-surface-container px-2 py-1" />
                <button type="submit" disabled={!!busy} className="rounded bg-primary px-3 py-1 text-on-primary disabled:opacity-50">Add</button>
              </form>}
              {entry.note && <p className="mt-2 text-xs text-on-surface-variant break-words">{entry.note}</p>}
              <p className="mt-2 text-xs text-on-surface-variant">{SIGN_IN[entry.signIn]} · <a href={entry.docs} target="_blank" rel="noopener noreferrer" className="text-primary hover:underline">Documentation</a></p>
            </li>;
          })}</ul>
        </section>)}
      </div>
    </div>
  </div></Portal>;
}
