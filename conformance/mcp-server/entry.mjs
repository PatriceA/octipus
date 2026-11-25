/**
 * The MCP server under test for the black-box copy of `mcp-server/test`:
 * `MCP_SERVER_BIN` (the Rust `octipus-mcp`) or, unset, the Node build at
 * `mcp-server/dist/index.js`. Same arguments and environment for both.
 */
import { createServer } from 'node:http';
import { fileURLToPath } from 'node:url';

const NODE_ENTRY = fileURLToPath(new URL('../../mcp-server/dist/index.js', import.meta.url));

export const TARGET = process.env.MCP_SERVER_BIN ? 'rust' : 'node';

/** `{ command, args }` that starts the server under test with `args`. */
export function serverCommand(args = []) {
  const bin = process.env.MCP_SERVER_BIN;
  return bin ? { command: bin, args } : { command: process.execPath, args: [NODE_ENTRY, ...args] };
}

const NODE_BRIDGE_CLIENT = fileURLToPath(new URL('../../mcp-server/dist/agent-bridge-client.js', import.meta.url));

/** `{ command, args }` of the agent bridge's shell fallback (`tools` | `call <name> <json>`). */
export function bridgeClientCommand(args = []) {
  const bin = process.env.MCP_SERVER_BIN;
  return bin ? { command: bin, args: ['agent-bridge-client', ...args] } : { command: process.execPath, args: [NODE_BRIDGE_CLIENT, ...args] };
}

/** A fake backend on a loopback port; closed after the test. */
export async function listen(t, handler) {
  const server = createServer(handler);
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  t.after(() => new Promise(resolve => { server.close(resolve); server.closeAllConnections(); }));
  return `http://127.0.0.1:${server.address().port}`;
}
