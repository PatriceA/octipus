'use client';

import { Check, Cpu, Download } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { LocalEngineConnection, engines, type AddModel, type Engine } from './local-engine-connection';
import { api } from '@/lib/api';
import { useGateway, useGatewayMessages } from '@/lib/gateway-context';

// API response shapes for the hwfit recommender (mirrors src/capabilities/hwfit).
interface DetectedGpu {
  id: string;
  unifiedMemory?: boolean;
  sharedMemoryMB?: number;
  budgetMB?: number;
  vendor: string;
  name: string;
  vramMB: number;
  freeMB?: number | null;
}
interface HardwareProfile {
  gpus: DetectedGpu[];
  totalVramMB: number;
  ramMB: number;
  availableRamMB?: number | null;

  unified?: boolean;
  selectedGpu?: string;
  cpu: { cores: number; arch: string };
  platform: string;
  source: string[];
}
interface SizedModel {
  id: string;
  family: string;
  quant: string;
  topics: string[];
  contextWindow: number;
  vramMB: number;
  sizeSource: 'live' | 'hint';
  notes?: string;
}
type FitTier = 'fits' | 'overspill' | 'too-big';
interface ScoredModel {
  entry: SizedModel;
  fits: boolean;
  fitTier: FitTier;
  fitMargin: number;
  recommended: boolean;
  note?: string;
  promptTier?: 'full' | 'lite' | 'router';
  promptTierNote?: string;
}
interface RecommendResponse {
  hardware?: HardwareProfile;
  scored?: ScoredModel[];
  error?: string;
}
interface InstallJob {
  id: string;
  modelId: string;
  status: 'pulling' | 'registering' | 'done' | 'error';
  percent: number;
  statusText: string;
  modelName?: string;
  error?: string;
}

const fmtGB = (mb: number) => (mb >= 1024 ? `${(mb / 1024).toFixed(1)} GiB` : `${mb} MiB`);

export interface RecommendedModelsPanelProps {
  /** Called after a model is successfully installed + bound, to refresh the list. */
  onInstalled: () => void;
  onAdd: AddModel;
}

export function RecommendedModelsPanel({ onInstalled, onAdd }: RecommendedModelsPanelProps) {
  const [engine, setEngine] = useState<Engine>('ollama');
  const [connecting, setConnecting] = useState(false);
  const [topic, setTopic] = useState('');
  const [scanning, setScanning] = useState(false);
  const [hardware, setHardware] = useState<HardwareProfile | null>(null);
  const [scored, setScored] = useState<ScoredModel[]>([]);
  const [error, setError] = useState('');
  const [showAll, setShowAll] = useState(false);
  // Collapse the scan results so the installed-models list below stays reachable.
  const [collapsed, setCollapsed] = useState(false);
  // modelId → live install job (progress / outcome).
  const [jobs, setJobs] = useState<Record<string, InstallJob>>({});
  // Per-model handlers for pushed install progress (`model.install_progress`
  // on the tab's gateway connection).
  const gateway = useGateway();
  const jobHandlersRef = useRef<Map<string, (job: InstallJob) => void>>(new Map());
  /** modelId → job id of the installs following pushed progress. */
  const openJobsRef = useRef<Map<string, string>>(new Map());

  useEffect(() => {
    const handlers = jobHandlersRef.current;
    const open = openJobsRef.current;
    return () => { handlers.clear(); open.clear(); };
  }, []);

  // `model.install_progress` is not replayed: an install that finished (or
  // failed) while the gateway was down would otherwise stay at its last
  // percent. On every reconnect, read each open job's state once.
  useEffect(() => gateway.onStatus((status) => {
    if (status !== 'connected') return;
    for (const [modelId, jobId] of openJobsRef.current) {
      api.get<InstallJob>(`/models/install/${jobId}`)
        .then((job) => jobHandlersRef.current.get(modelId)?.(job))
        .catch((err: unknown) => console.error('Install progress could not be read after reconnecting', err));
    }
  }), [gateway]);

  useGatewayMessages((message) => {
    if (message.type !== 'event' || message.event.type !== 'model.install_progress') return;
    const job = (message.event.payload as { job?: InstallJob } | null)?.job;
    if (job) jobHandlersRef.current.get(job.modelId)?.(job);
  });

  const scan = async (gpu?: string) => {
    setScanning(true);
    setHardware(null);
    setScored([]);
    setShowAll(false);
    setTopic('');
    setError('');
    try {
      const res = await api.post<RecommendResponse>(`/models/recommend?engine=${engine}${gpu ? `&gpu=${encodeURIComponent(gpu)}` : ''}`);
      if (res.error) {
        setError(res.error);
        return;
      }
      setHardware(res.hardware ?? null);
      setScored(res.scored ?? []);
      setCollapsed(false);
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setScanning(false);
    }
  };

  const install = async (entry: SizedModel) => {
    try {
      const res = await api.post<{ jobId?: string; error?: string }>('/models/install', {
        id: entry.id,
        bindTopics: entry.topics,
      });
      if (res.error || !res.jobId) {
        setJobs((j) => ({ ...j, [entry.id]: errorJob(entry.id, res.error ?? 'Install failed to start') }));
        return;
      }
      setJobs((j) => ({ ...j, [entry.id]: { id: res.jobId!, modelId: entry.id, status: 'pulling', percent: 0, statusText: 'starting' } }));

      // Prefer pushed progress over the gateway; fall back to polling only
      // while it is not connected.
      const finish = () => { jobHandlersRef.current.delete(entry.id); openJobsRef.current.delete(entry.id); };
      jobHandlersRef.current.set(entry.id, (job) => {
        setJobs((j) => ({ ...j, [entry.id]: job }));
        if (job.status === 'done') { onInstalled(); finish(); }
        else if (job.status === 'error') { finish(); }
      });
      openJobsRef.current.set(entry.id, res.jobId);
      const wsOk = gateway.getStatus() === 'connected';
      if (!wsOk) {
        finish();
        pollJob(res.jobId, entry.id);
      } else {
        // One sync GET to catch an install that already finished before the
        // handler was registered (e.g. an already-cached model pulls in ~ms —
        // its `done` push would otherwise land before our listener was live).
        try {
          const current = await api.get<InstallJob>(`/models/install/${res.jobId}`);
          jobHandlersRef.current.get(entry.id)?.(current);
        } catch { /* the gateway will deliver it */ }
      }
    } catch (err) {
      setJobs((j) => ({ ...j, [entry.id]: errorJob(entry.id, (err as Error).message) }));
    }
  };

  // Fallback only: poll install progress until the job finishes when the
  // gateway is not connected.
  const pollJob = (jobId: string, modelId: string) => {
    const deadline = Date.now() + 35 * 60_000; // stop polling after ~35 min
    const tick = async () => {
      if (Date.now() > deadline) {
        setJobs((j) => ({ ...j, [modelId]: errorJob(modelId, 'Install timed out — check the server.') }));
        return;
      }
      try {
        const job = await api.get<InstallJob>(`/models/install/${jobId}`);
        setJobs((j) => ({ ...j, [modelId]: job }));
        if (job.status === 'done') {
          onInstalled();
          return;
        }
        if (job.status === 'error') return;
      } catch {
        // transient; keep polling
      }
      setTimeout(tick, 1000);
    };
    setJobs((j) => ({ ...j, [modelId]: { id: jobId, modelId, status: 'pulling', percent: 0, statusText: 'starting' } }));
    setTimeout(tick, 600);
  };

  const filtered = scored.filter(row => !topic || row.entry.topics.includes(topic));
  const picks = filtered.filter(row => row.recommended && row.fitTier !== 'too-big');
  const visible = showAll ? filtered : picks;
  const selected = hardware?.gpus.find(gpu => gpu.id === hardware.selectedGpu);
  const hasGpu = hardware && hardware.gpus.length > 0 && !hardware.unified;
  const topics = [...new Set(scored.flatMap(row => row.entry.topics))].sort();
  const running = Object.values(jobs).some(job => ['pulling', 'registering'].includes(job.status));

  return (
    <section aria-label="Local models" className="rounded-xl border border-outline-variant/50 bg-surface-container-low p-4 space-y-3">
      <div className="flex items-center justify-between gap-3 flex-wrap">
        <h2 className="font-semibold flex items-center gap-2"><Cpu className="size-5 text-primary" /> Local models</h2>
        <div className="flex gap-2 flex-wrap">
          <select aria-label="Local engine" value={engine} disabled={scanning || connecting || running}
            className="text-sm rounded-lg bg-surface-container-high px-3 py-2"
            onChange={event => {
              setEngine(event.target.value as Engine);
              setHardware(null); setScored([]); setError('');
            }}>
            {Object.entries(engines).map(([id, label]) => <option key={id} value={id}>{label}</option>)}
          </select>
          <button onClick={() => scan(hardware?.selectedGpu)} disabled={scanning || running}
            className="px-4 py-2 text-sm font-medium bg-primary text-on-primary rounded-full disabled:opacity-50">
            {scanning ? 'Scanning…' : hardware ? 'Re-scan' : 'Scan hardware'}
          </button>
        </div>
      </div>
      <p className="text-sm text-on-surface-variant">
        Check the Octipus server’s memory for {engines[engine]} models.
        {engine === 'ollama' ? ' Checks download sizes with the Ollama registry.' : ' Uses offline estimates. Start the engine separately.'}
      </p>
      {engine !== 'ollama' && <LocalEngineConnection key={engine} engine={engine} onAdd={onAdd} busy={connecting} onBusy={setConnecting} />}
      {error && <p role="alert" className="text-error text-sm">{error}</p>}
      {hardware && <>
        <div className="flex flex-wrap gap-2 justify-between text-sm">
          <span>{hardware.platform} · {hardware.cpu.arch} · {hardware.cpu.cores} CPU threads · {hardware.ramMB ? fmtGB(hardware.ramMB) + ' OS-visible RAM' : 'RAM unknown'}
            {hardware.availableRamMB != null && ` (${fmtGB(hardware.availableRamMB)} available)`}</span>
          <button aria-expanded={!collapsed} className="text-primary underline" onClick={() => setCollapsed(!collapsed)}>
            {collapsed ? 'Show results' : 'Hide results'}
          </button>
        </div>
        {!collapsed && <div className="space-y-3 text-sm">
          {hardware.gpus.length > 1 && <label className="block">
            Estimate for
            <select className="my-1 block max-w-full bg-surface-container-high p-2 rounded-lg"
              value={hardware.selectedGpu} disabled={scanning || running}
              onChange={event => void scan(event.target.value)}>
              {hardware.gpus.map(g => <option key={g.id} value={g.id}>
                {g.name} · {g.unifiedMemory ? 'unified' : 'separate VRAM'}
              </option>)}
            </select>
            <span className="text-on-surface-variant">Changing this estimate doesn’t switch the engine’s GPU.</span>
          </label>}
          {!hardware.gpus.length && <p>No GPU visible to Octipus. Check device access if you expected one.</p>}
          {selected && <div className="space-y-1">
            <p className="font-medium">{selected.name} · {selected.unifiedMemory ? 'Unified memory' : 'Separate graphics memory'}</p>
            <p>{fmtGB(selected.vramMB)} {selected.vendor === 'apple' ? 'shared GPU allowance' : selected.unifiedMemory ? 'reserved for graphics' : 'VRAM'}
              {selected.freeMB != null && ` (${fmtGB(selected.freeMB)} free)`}
              {selected.unifiedMemory && !!selected.sharedMemoryMB && ` · up to ${fmtGB(selected.sharedMemoryMB)} of system RAM accessible to the GPU`}
            </p>
            {selected.unifiedMemory && selected.vendor !== 'apple' && engine === 'ollama' &&
              <p>Ollama can use the shared pool beyond the graphics reservation. Crossing the reservation alone doesn’t imply slower memory.</p>}
            {selected.unifiedMemory && selected.vendor !== 'apple' && engine === 'llama.cpp' &&
              <p>Estimates use the graphics reservation. Larger models may use system RAM depending on the backend and offload settings.</p>}
            {!!selected.budgetMB && <p>Estimated GPU budget for {engines[engine]} · {fmtGB(selected.budgetMB)}</p>}
          </div>}
          <p className="text-on-surface-variant">Estimates include room for short conversations. Longer context and parallel requests need more memory.
            {engine === 'vllm' && ' Assumes one dedicated GPU and BF16 weights. The sample command reserves 85% of GPU memory. Check GPU support and free space before starting.'}</p>
          <div className="flex justify-between gap-2 flex-wrap">
            <label>Task <select className="bg-surface-container-high rounded-lg p-2" value={topic}
              onChange={event => { setTopic(event.target.value); setShowAll(false); }}>
              <option value="">All tasks</option>
              {topics.map(name => <option key={name}>{name}</option>)}
            </select></label>
            {filtered.length > picks.length && <button className="text-primary underline" onClick={() => setShowAll(!showAll)}>
              {showAll ? 'Top picks only' : `Compare all ${filtered.length} models`}
            </button>}
          </div>
          {!picks.length && <p role="status">{engine === 'vllm' && !hasGpu
            ? 'These vLLM suggestions require a dedicated GPU. Try llama.cpp or Ollama for CPU or Apple Silicon.'
            : 'No suggested model fits the detected memory. Free memory and scan again or try another engine.'}</p>}
          {visible.map(row => <ModelRow key={row.entry.id} row={row} engine={engine}
            job={jobs[row.entry.id]} onInstall={() => install(row.entry)} />)}
        </div>}
      </>}
    </section>
  );
}

function ModelRow({ row, engine, job, onInstall }: {
  row: ScoredModel; engine: Engine; job?: InstallJob; onInstall: () => void;
}) {
  const { entry, recommended, fitTier } = row;
  const tooBig = fitTier === 'too-big';
  const [copyStatus, setCopyStatus] = useState('');
  const parser = entry.id.includes('Qwen3.5-') ? 'qwen3_coder' : 'hermes';
  const launch = engine === 'vllm'
    ? `vllm serve ${entry.id} --host 127.0.0.1 --port 8000 --max-model-len 4096 --gpu-memory-utilization 0.85 --enable-auto-tool-choice --tool-call-parser ${parser}${entry.id.includes('Qwen3') ? ' --reasoning-parser qwen3' : ''}`
    : `llama-server -hf ${entry.id}:${entry.quant} --host 127.0.0.1 --port 8080 --jinja -c 4096`;
  return (
    <div className="p-3 bg-surface rounded-lg space-y-2">
      <div className="flex justify-between gap-2 flex-wrap items-center">
        <div className="min-w-0">
          <span className="font-semibold [overflow-wrap:anywhere]">{entry.id}</span>
          {recommended && !tooBig && <span className="ml-2 text-xs text-primary">Top pick</span>}
          <p className="text-xs text-on-surface-variant mt-1">
            {entry.topics.join(' · ')} · {entry.quant} · about {fmtGB(entry.vramMB)} · {' '}
            {tooBig ? 'Above budget' : fitTier === 'overspill' ? 'May need system RAM' : 'Fits estimated budget'}
          </p>
        </div>
        {engine === 'ollama' && !tooBig && (job?.status === 'done'
          ? <span role="status"><Check className="inline size-4" /> Installed</span>
          : job && job.status !== 'error'
            ? <span role="status">{job.status} {job.percent}%</span>
            : <button className="border border-outline-variant rounded-full px-3 py-2" onClick={() => {
              if (window.confirm(`Download ${entry.id} with Ollama and make it primary for ${entry.topics.join(', ')}? This replaces current primary assignments for those tasks.`)) onInstall();
            }}><Download className="inline size-4" /> Install</button>)}
      </div>
      {job?.error && <p role="alert" className="text-error">{job.error}</p>}
      {row.note && <p>{row.note}</p>}
      <details>
        <summary className="text-primary cursor-pointer">{engine === 'ollama' ? 'Model details' : `Run with ${engines[engine]}`}</summary>
        {engine !== 'ollama' && <>
          <p className="my-2">With {engines[engine]} installed on the Octipus server, run this in a terminal to download the model from Hugging Face and start it. Then choose Connect above.</p>
          <code className="block p-2 rounded-lg bg-surface-container-high [overflow-wrap:anywhere]">{launch}</code>
          <button className="text-primary underline py-2 mr-2" onClick={async () => {
            try {
              await navigator.clipboard.writeText(launch);
              setCopyStatus('Copied.');
            } catch {
              setCopyStatus('Select and copy the command above.');
            }
          }}>Copy command</button>
          <span role="status">{copyStatus}</span>
        </>}
        {entry.notes && <p className="mt-1">{entry.notes}</p>}
        {engine === 'ollama' && <p>Weight size from {entry.sizeSource === 'live' ? 'the registry' : 'an offline estimate'}. Install sets this model as primary for {entry.topics.join(', ')}.</p>}
        {engine === 'ollama' && row.promptTierNote && <p>As default, {row.promptTierNote}.</p>}
      </details>
    </div>
  );
}

function errorJob(modelId: string, message: string): InstallJob {
  return { id: '', modelId, status: 'error', percent: 0, statusText: 'error', error: message };
}
