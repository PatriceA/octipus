'use client';

import { useState } from 'react';
import { LOCAL_DATA_POLICY } from '../../../src/shared/local-hosting';
import { api } from '@/lib/api';

export const engines = { ollama: 'Ollama', 'llama.cpp': 'llama.cpp', vllm: 'vLLM' };
export type Engine = keyof typeof engines;
export type AddModel = (model: Record<string, unknown>) => Promise<void>;

const field = 'rounded-lg bg-surface-container-high px-3 py-2 w-full min-w-0';

export function LocalEngineConnection({ engine, onAdd, busy, onBusy }: {
  engine: Exclude<Engine, 'ollama'>;
  onAdd: AddModel;
  busy: boolean;
  onBusy: (busy: boolean) => void;
}) {
  const [port, setPort] = useState(engine === 'vllm' ? '8000' : '8080');
  const [ids, setIds] = useState<string[]>([]);
  const [model, setModel] = useState('');
  const [trusted, setTrusted] = useState(false);
  const [protectedEngine, setProtectedEngine] = useState(false);
  const [error, setError] = useState('');
  const [message, setMessage] = useState('');
  const endpoint = 'http://127.0.0.1:' + port;

  async function connect(discover: boolean) {
    setMessage('');
    setError('');
    if (Number(port) < 1024 || Number(port) > 65535) {
      setError('Use a server port from 1024 to 65535.');
      return;
    }
    onBusy(true);
    try {
      if (discover) {
        setIds([]);
        setModel('');
        const reply = await api.post<{ models: string[]; healthy: boolean }>('/models/discover', { endpoint: endpoint + '/v1' });
        if (!reply.healthy) throw new Error('Model listing unavailable. Check the port or enter the ID manually if a key is required.');
        const names = reply.models;
        if (!names.length) throw new Error('No models found. Load a model in the engine first.');
        setIds(names);
        setModel(names[0]);
        setMessage(`Found ${names.length} ${names.length === 1 ? 'model' : 'models'}. Check the model ID before adding.`);
        return;
      }
      const config = {
        provider: 'custom-openai', endpoint, modelId: model.trim(),
        apiKeyRef: protectedEngine ? 'custom_api_key' : undefined,
        metadata: { customProvider: { auth: { type: 'bearer' } }, dataPolicy: LOCAL_DATA_POLICY },
      };
      const result = await api.post<{success: boolean}>('/models/test', config);
      if (!result.success) throw new Error('No successful chat response. Check the port, model ID and key, then try again.');
      await onAdd({ ...config, name: engines[engine] + ' · ' + model.trim(), contextWindow: 4096, maxTokens: 1024 });
      setMessage(`Added ${model.trim()}. Choose it in Topic assignments to use it for a task.`);
      setModel('');
    } catch (e) {
      setError((e as Error).message);
    } finally {
      onBusy(false);
    }
  }

  return (
    <details className="text-sm">
      <summary className="cursor-pointer font-medium text-primary">Connect a running {engines[engine]} model</summary>
      <form className="space-y-3 mt-3" onSubmit={event => {
        event.preventDefault();
        const discover = (event.nativeEvent as SubmitEvent).submitter?.id === 'find-local';
        if (!busy && (discover || (model.trim() && trusted))) void connect(discover);
      }}>
        <p>Use a trusted engine on the Octipus server. Models added here count as local for protected work. Only connect an engine that keeps requests on this machine.</p>
        <fieldset disabled={busy} className="flex flex-wrap gap-2 items-end">
          <label className="w-28">Server port<input className={field} required type="text" inputMode="numeric" pattern="[1-9][0-9]{3,4}" title="Port from 1024 to 65535"
            value={port} onChange={event => {
              setPort(event.target.value); setIds([]); setModel(''); setError(''); setMessage(''); setProtectedEngine(false); setTrusted(false);
            }} /></label>
          <button id="find-local" className="px-3 py-2 rounded-lg border border-outline-variant">Find models</button>
          <label className="flex-1 min-w-40">Model ID
            <input className={field} value={model} placeholder="Find or enter a model ID"
              onChange={event => { setModel(event.target.value); setMessage(''); setError(''); }} list="engine-model-ids" />
            <datalist id="engine-model-ids">{ids.map(id => <option key={id} value={id} />)}</datalist>
          </label>
          <button disabled={!model.trim() || !trusted} className="px-3 py-2 bg-primary text-on-primary rounded-lg disabled:opacity-50">Test and add</button>
        </fieldset>
        <label className="flex items-center gap-2">
          <input type="checkbox" disabled={busy} checked={protectedEngine} onChange={event => setProtectedEngine(event.target.checked)} />
          Use the shared Custom Provider key from Secrets for chat on {endpoint}
        </label>
        <label className="flex items-center gap-2">
          <input type="checkbox" disabled={busy} checked={trusted} onChange={event => setTrusted(event.target.checked)} />
          I trust this server to process protected work locally.
        </label>
        {protectedEngine && <p>Model discovery sends no key. Enter the ID manually if listing requires authentication.</p>}
        {busy && <p role="status">Connecting…</p>}
        {message && <p role="status">{message}</p>}
        {error && <p role="alert" className="text-error">{error}</p>}
      </form>
    </details>
  );
}
