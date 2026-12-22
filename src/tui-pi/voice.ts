/**
 * Push-to-talk for the TUI: the microphone is recorded and the reply played on
 * this machine; transcription and speech go to the server's speech lanes
 * (`POST /api/voice/transcribe`, `POST /api/voice/speak`), so the install's one
 * voice configuration applies and no engine runs in this process.
 *
 * ponytail: arecord-only capture (Linux/ALSA), aplay/afplay playback; a
 * cross-platform mic needs a capture binary per OS.
 */
import { type ChildProcess, spawn } from 'node:child_process';
import { readFile, rm, stat, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export interface VoiceTarget {
  /** e.g. http://127.0.0.1:3005 */
  baseUrl: string;
  token: string;
}

/** arecord writes a 44-byte WAV header up front; at or under that, nothing was captured. */
const WAV_HEADER_BYTES = 44;

export class VoiceService {
  private recordProc: ChildProcess | null = null;
  private recordPath: string | null = null;
  private recordErr = '';

  constructor(private readonly target: VoiceTarget, private readonly speech: boolean) {}

  /** True while a push-to-talk capture is in progress. */
  get recording(): boolean {
    return this.recordProc !== null;
  }

  /** Start capturing until `stopRecordingAndTranscribe()`. Throws when arecord cannot start. */
  startRecording(): void {
    if (this.recordProc) return; // already recording — ignore double-press
    const path = join(tmpdir(), `voice-ptt-${Date.now()}.wav`);
    const proc = spawn('arecord', ['-f', 'S16_LE', '-r', '16000', '-c', '1', path], { stdio: ['ignore', 'ignore', 'pipe'] });
    this.recordErr = '';
    proc.stderr?.on('data', (chunk: Buffer) => { this.recordErr += chunk.toString(); });
    // A missing binary surfaces on the next stop as "no audio captured" with this reason.
    proc.on('error', (error) => { this.recordErr += error.message; });
    this.recordProc = proc;
    this.recordPath = path;
  }

  /** Stop the capture and transcribe it. arecord finalizes the WAV header on SIGTERM. */
  async stopRecordingAndTranscribe(): Promise<string> {
    const proc = this.recordProc;
    const path = this.recordPath;
    this.recordProc = null;
    this.recordPath = null;
    if (!proc || !path) return '';
    await stopped(proc);
    try {
      const size = await stat(path).then((s) => s.size, () => 0);
      if (size <= WAV_HEADER_BYTES) {
        const detail = this.recordErr.trim().split('\n').pop();
        throw new Error(`no audio captured — check your microphone / ALSA device${detail ? `: ${detail}` : ''}`);
      }
      const audio = (await readFile(path)).toString('base64');
      const res = await this.post('/transcribe', { audio, format: 'wav' });
      const body = (await res.json().catch(() => ({}))) as { text?: string; error?: string };
      if (!res.ok || body.error) throw new Error(body.error || `Transcription failed (${res.status})`);
      return (body.text ?? '').trim();
    } finally {
      await rm(path, { force: true });
    }
  }

  /** Speak text aloud. No-op when the server has no speech lane or the text is blank. */
  async say(text: string): Promise<void> {
    if (!this.speech || !text.trim()) return;
    const res = await this.post('/speak', { text: text.slice(0, 5000), format: 'wav' });
    if (!res.ok) {
      const body = (await res.json().catch(() => ({}))) as { error?: string };
      throw new Error(body.error || `Speech failed (${res.status})`);
    }
    const path = join(tmpdir(), `voice-play-${Date.now()}.wav`);
    await writeFile(path, Buffer.from(await res.arrayBuffer()));
    try {
      await stopped(spawn(process.platform === 'darwin' ? 'afplay' : 'aplay', [path], { stdio: 'ignore' }), false);
    } finally {
      await rm(path, { force: true });
    }
  }

  /** Stop an in-progress capture so quitting mid-record leaves no arecord or temp WAV behind. */
  async dispose(): Promise<void> {
    const proc = this.recordProc;
    const path = this.recordPath;
    this.recordProc = null;
    this.recordPath = null;
    if (proc) await stopped(proc);
    if (path) await rm(path, { force: true });
  }

  private post(path: string, body: unknown): Promise<Response> {
    return fetch(`${this.target.baseUrl}/api/voice${path}`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', Authorization: `Bearer ${this.target.token}` },
      body: JSON.stringify(body),
      signal: AbortSignal.timeout(120_000),
    });
  }
}

/** Resolves once `proc` has exited; sends SIGTERM first unless `kill` is false. */
function stopped(proc: ChildProcess, kill = true): Promise<void> {
  // No pid: the spawn itself failed (e.g. no arecord) and no close event will come.
  if (proc.pid === undefined || proc.exitCode !== null || proc.signalCode !== null) return Promise.resolve();
  return new Promise((resolve) => {
    proc.once('close', () => resolve());
    proc.once('error', () => resolve());
    if (kill) proc.kill('SIGTERM');
  });
}
