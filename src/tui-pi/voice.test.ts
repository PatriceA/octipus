import { chmodSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, expect, test, vi } from 'vitest';
import { VoiceService } from './voice';

const target = { baseUrl: 'http://backend.test', token: 'tok' };

afterEach(() => { vi.unstubAllGlobals(); vi.unstubAllEnvs(); });

test.skipIf(process.platform === 'win32')('push-to-talk records here and transcribes through /api/voice/transcribe', async () => {
  // A stand-in arecord: writes a WAV-sized file to its last argument and waits for SIGTERM.
  const bin = mkdtempSync(join(tmpdir(), 'octi-voice-bin-'));
  writeFileSync(join(bin, 'arecord'), '#!/bin/sh\nfor last; do :; done\nhead -c 100 /dev/zero > "$last"\ntrap "exit 0" TERM\nwhile :; do sleep 0.05; done\n');
  chmodSync(join(bin, 'arecord'), 0o755);
  vi.stubEnv('PATH', `${bin}:${process.env.PATH}`);
  const calls: Array<{ url: string; auth: string | null; body: { audio: string; format: string } }> = [];
  vi.stubGlobal('fetch', async (url: string, init: RequestInit) => {
    calls.push({ url, auth: new Headers(init.headers).get('authorization'), body: JSON.parse(String(init.body)) });
    return Response.json({ text: '  hello there ' });
  });

  const voice = new VoiceService(target, false);
  voice.startRecording();
  expect(voice.recording).toBe(true);
  await new Promise((done) => setTimeout(done, 300));
  expect(await voice.stopRecordingAndTranscribe()).toBe('hello there');
  expect(voice.recording).toBe(false);
  expect(calls).toHaveLength(1);
  expect(calls[0].url).toBe('http://backend.test/api/voice/transcribe');
  expect(calls[0].auth).toBe('Bearer tok');
  expect(calls[0].body.format).toBe('wav');
  expect(Buffer.from(calls[0].body.audio, 'base64')).toHaveLength(100);
});

test('without a speech lane, say() sends nothing; stopping an idle capture is a no-op', async () => {
  const fetch = vi.fn();
  vi.stubGlobal('fetch', fetch);
  const voice = new VoiceService(target, false);
  await voice.say('hi');
  expect(await voice.stopRecordingAndTranscribe()).toBe('');
  await voice.dispose();
  expect(fetch).not.toHaveBeenCalled();
});
