import { execFile } from 'node:child_process';
import type { Stats } from 'node:fs';
import { readFile, stat } from 'node:fs/promises';
import { homedir } from 'node:os';
import { basename, extname, resolve } from 'node:path';
import type { ChatAttachment } from '@/shared/chat-attachments';
const MAX_BYTES = 10 * 1024 * 1024;
/** The images a terminal may draw. */
const MIME: Record<string, string> = { '.png': 'image/png', '.jpg': 'image/jpeg', '.jpeg': 'image/jpeg', '.gif': 'image/gif', '.webp': 'image/webp' };

export function attachmentFrom(bytes: Buffer, name: string, mimeType: string): ChatAttachment {
  if (!bytes.length) throw new Error('it is empty.');
  if (bytes.length > MAX_BYTES) throw new Error('it is larger than 10 MiB.');
  return { name, mimeType, data: bytes.toString('base64') };
}

/** What a shell makes of a word: a terminal quotes or escapes the path of a file dropped on it that way. */
const shellWord = (word: string): string =>
  word.replace(/'([^']*)'|"((?:\\.|[^"\\])*)"|\\(.)/g, (_all, single?: string, double?: string, escaped?: string) =>
    single ?? double?.replace(/\\(["\\$`])/g, '$1') ?? escaped ?? '');

/** The file at a path as it was typed, plain or in quotes, or as a terminal types a dropped one. */
async function find(path: string, cwd: string): Promise<{ target: string; info: Stats }> {
  const typed = path.trim();
  const readings = [typed.replace(/^(["'])(.*)\1$/, '$2')];
  // A backslash separates folders there.
  if (process.platform !== 'win32') readings.push(shellWord(typed));
  let missing: unknown;
  for (const reading of readings) {
    const target = resolve(cwd, reading.replace(/^~(?=[/\\])/, homedir()));
    try {
      return { target, info: await stat(target) };
    } catch (error) {
      // The path as typed is the one to name when neither is there.
      missing ??= error;
    }
  }
  throw missing;
}

/** Any file of this machine. The server looks at its content; the type here only says what the terminal may draw. */
export async function readAttachment(path: string, cwd = process.cwd()): Promise<ChatAttachment> {
  const { target, info } = await find(path, cwd);
  if (!info.isFile()) throw new Error('it is not a file.');
  // Before reading it.
  if (info.size > MAX_BYTES) throw new Error('it is larger than 10 MiB.');
  return attachmentFrom(await readFile(target), basename(target), MIME[extname(target).toLowerCase()] ?? 'application/octet-stream');
}

export async function readClipboardImage(): Promise<ChatAttachment> {
  const run = (binary: string, args: string[]) => new Promise<Buffer>((resolveBuffer, reject) => {
    execFile(binary, args, { encoding: 'buffer', maxBuffer: 15 * 1024 * 1024, timeout: 5000, windowsHide: true },
      (error, stdout) => error ? reject(new Error('No clipboard image available. Use /attach <path>, or install a clipboard image helper for your desktop.')) : resolveBuffer(stdout));
  });
  let bytes: Buffer;
  if (process.platform === 'win32') {
    const output = await run('powershell.exe', ['-NoProfile', '-STA', '-Command',
      'Add-Type -AssemblyName System.Windows.Forms; $image = [System.Windows.Forms.Clipboard]::GetImage(); if ($null -eq $image) { exit 1 }; $stream = New-Object System.IO.MemoryStream; try { $image.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png); [Console]::Write([Convert]::ToBase64String($stream.ToArray())) } finally { $image.Dispose(); $stream.Dispose() }']);
    bytes = Buffer.from(output.toString().trim(), 'base64');
  } else if (process.platform === 'darwin') {
    bytes = await run('pngpaste', ['-']);
  } else {
    try { bytes = await run('wl-paste', ['--type', 'image/png']); }
    catch { bytes = await run('xclip', ['-selection', 'clipboard', '-t', 'image/png', '-o']); }
  }
  return attachmentFrom(bytes, 'clipboard.png', 'image/png');
}
