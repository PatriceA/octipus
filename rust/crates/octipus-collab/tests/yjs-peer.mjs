// Cross-language wire peer. Only stdin/stdout JSON; no server or timer lifecycle.
import * as Y from 'yjs';
import { readFileSync } from 'node:fs';

const encode = (bytes) => Buffer.from(bytes).toString('base64');
const decode = (value) => new Uint8Array(Buffer.from(value, 'base64'));
function state(doc) {
  return {
    body: doc.getText('body').toString(),
    state: encode(Y.encodeStateAsUpdate(doc)),
    vector: encode(Y.encodeStateVector(doc)),
  };
}

try {
  const request = JSON.parse(process.argv[2] ?? readFileSync(0, 'utf8'));
  const docs = [];
  const doc = (id) => {
    const value = new Y.Doc();
    value.clientID = id;
    docs.push(value);
    return value;
  };
  try {
    let result;
    if (request.op === 'fixtures') {
      const seed = doc(41);
      seed.getText('body').insert(0, 'alpha 🦀\nβeta\n');
      const left = doc(42);
      const right = doc(43);
      Y.applyUpdate(left, Y.encodeStateAsUpdate(seed));
      Y.applyUpdate(right, Y.encodeStateAsUpdate(seed));
      const firstVector = Y.encodeStateVector(left);
      left.getText('body').insert(0, 'left ');
      const first = Y.encodeStateAsUpdate(left, firstVector);
      const secondVector = Y.encodeStateVector(left);
      left.getText('body').insert(5, '🐙 ');
      const second = Y.encodeStateAsUpdate(left, secondVector);
      const rightVector = Y.encodeStateVector(right);
      right.getText('body').insert(right.getText('body').length, 'right\n');
      const concurrent = Y.encodeStateAsUpdate(right, rightVector);
      Y.applyUpdate(right, first);
      Y.applyUpdate(right, second);
      result = { seed: state(seed), first: encode(first), second: encode(second),
        concurrent: encode(concurrent), merged: state(right) };
    } else if (request.op === 'merge') {
      const { merge3, textEdits } = await import('../../../../src/core/docs/text-merge.ts');
      result = request.cases.map(({ base, current, next }) => {
        const merged = merge3(base, current, next);
        return { merged: merged.ok ? merged.text : null, edits: textEdits(current, next) };
      });
    } else if (request.op === 'admission') {
      const { textOnlyUpdateProblem } = await import('../../../../src/core/docs/hub.ts');
      const cases = [];
      const record = (name, action) => {
        const value = doc(200 + cases.length);
        action(value);
        const update = Y.encodeStateAsUpdate(value);
        cases.push({ name, update: encode(update), problem: textOnlyUpdateProblem(update) });
      };
      record('text', (value) => value.getText('body').insert(0, 'hello 🐙\n'));
      record('other root', (value) => value.getText('other').insert(0, 'x'));
      record('body map', (value) => value.getMap('body').set('key', 'secret'));
      record('deleted map', (value) => { value.getMap('body').set('key', 'secret'); value.getMap('body').delete('key'); });
      record('embed', (value) => value.getText('body').insertEmbed(0, { image: 'x' }));
      record('format', (value) => value.getText('body').insert(0, 'bold', { bold: true }));
      record('nested', (value) => value.getArray('body').insert(0, [new Y.Map()]));
      record('CR', (value) => value.getText('body').insert(0, 'a\rb'));
      record('deleted text', (value) => { value.getText('body').insert(0, 'abc'); value.getText('body').delete(0, 3); });
      result = cases;
    } else if (request.op === 'edit') {
      const value = doc(99);
      Y.applyUpdate(value, decode(request.state));
      const vector = Y.encodeStateVector(value);
      const text = value.getText('body');
      const index = text.toString().indexOf('🦀');
      if (index < 0) throw new Error('test input must contain crab');
      text.delete(index, 2);
      text.insert(index, '🐙');
      result = { ...state(value), delta: encode(Y.encodeStateAsUpdate(value, vector)) };
    } else if (request.op === 'apply') {
      const value = doc(100);
      Y.applyUpdate(value, decode(request.state));
      Y.applyUpdate(value, decode(request.update));
      result = state(value);
    } else {
      throw new Error('unknown peer operation');
    }
    process.stdout.write(JSON.stringify(result));
  } finally {
    for (const value of docs) value.destroy();
  }
} catch (error) {
  console.error(error);
  process.exitCode = 1;
}
