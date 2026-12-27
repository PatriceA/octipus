import { mkdir, mkdtemp, rm, truncate, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, expect, test } from 'vitest';
import { attachmentFrom, readAttachment } from './attachments';

// The Rust gateway decodes and stores the attachment; the
// client's part is a JSON-safe `{ name, mimeType, data: base64 }` of the bytes.
let root: string;
beforeEach(async () => { root = await mkdtemp(join(tmpdir(), 'octi-tui-attach-')); });
afterEach(() => rm(root, { recursive: true }));

test('local TUI image survives gateway serialization', async () => {
  const bytes = Buffer.from([137, 80, 78, 71, 0, 9]);
  await writeFile(join(root, 'my image.png'), bytes);
  const wire = JSON.parse(JSON.stringify(await readAttachment('"my image.png"', root)));
  expect(wire.name).toBe('my image.png');
  expect(wire.mimeType).toBe('image/png');
  expect(Buffer.from(wire.data, 'base64')).toEqual(bytes);
});
test('any other file is taken as it is', async () => {
  await writeFile(join(root, 'report.pdf'), '%PDF-1.7');
  await writeFile(join(root, 'Makefile'), 'all:');
  expect(await readAttachment('report.pdf', root)).toEqual({ name: 'report.pdf', mimeType: 'application/octet-stream', data: Buffer.from('%PDF-1.7').toString('base64') });
  expect((await readAttachment(join(root, 'Makefile'))).name).toBe('Makefile');
});
test.skipIf(process.platform === 'win32')('a path a terminal escaped when the file was dropped on it is found', async () => {
  await writeFile(join(root, "it's (1).pdf"), 'x');
  expect((await readAttachment("it\\'s\\ \\(1\\).pdf", root)).name).toBe("it's (1).pdf");
  expect((await readAttachment("'it'\\''s (1).pdf'", root)).name).toBe("it's (1).pdf");
  expect((await readAttachment('"it\'s (1).pdf"', root)).name).toBe("it's (1).pdf");
  await writeFile(join(root, 'back\\slash.txt'), 'y');
  expect((await readAttachment('back\\slash.txt', root)).name).toBe('back\\slash.txt');
  await expect(readAttachment('no\\ file.pdf', root)).rejects.toThrow('no\\ file.pdf');
});
test('empty files, folders and files over the limit are refused', async () => {
  expect(() => attachmentFrom(Buffer.alloc(0), 'image.png', 'image/png')).toThrow('empty');
  await mkdir(join(root, 'folder'));
  await expect(readAttachment('folder', root)).rejects.toThrow('not a file');
  await writeFile(join(root, 'big.zip'), '');
  await truncate(join(root, 'big.zip'), 10 * 1024 * 1024 + 1);
  await expect(readAttachment('big.zip', root)).rejects.toThrow('larger than 10 MiB');
});
