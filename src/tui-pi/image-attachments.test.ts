import { mkdtemp, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test } from 'vitest';
import { imageAttachment, readImageFile } from './image-attachments';

// The Rust gateway decodes and stores the attachment; the
// client's part is a JSON-safe `{ name, mimeType, data: base64 }` of the bytes.
test('local TUI image survives gateway serialization', async () => {
  const root = await mkdtemp(join(tmpdir(), 'octi-tui-image-'));
  const bytes = Buffer.from([137, 80, 78, 71, 0, 9]);
  await writeFile(join(root, 'my image.png'), bytes);
  const wire = JSON.parse(JSON.stringify(await readImageFile('"my image.png"', root)));
  expect(wire.name).toBe('my image.png');
  expect(wire.mimeType).toBe('image/png');
  expect(Buffer.from(wire.data, 'base64')).toEqual(bytes);
});
test('empty images are rejected', () => {
  expect(() => imageAttachment(Buffer.alloc(0), 'image.png', 'image/png')).toThrow('contain data');
});
