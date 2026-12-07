// One-time PGlite export bridge for `octipus db import-pglite` (plan item 4g,
// decision D1). A PGlite data directory is a wasm32 Postgres cluster that a
// native server cannot open, so the Rust binary dumps it with the bundled
// `pg_dump`, talking the wire protocol to the PGlite of the Node install being
// upgraded. This script is that endpoint: it opens the directory given as
// argv[2] (a copy; the original stays untouched) and serves it on a loopback
// port, printed as `PORT <n>` on stdout. Any local user can reach that port, so
// a client must send the per-run password from OCTIPUS_PGLITE_BRIDGE_PASSWORD
// (cleartext password auth, loopback only) before any query reaches PGlite.
//
// Run with the old install as cwd (`node --input-type=module -e`), so the bare
// imports resolve to its node_modules. It is the only Node code the upgrade
// needs; the Rust backend never runs it otherwise.
import { timingSafeEqual } from 'node:crypto';
import { createServer } from 'node:net';
import { PGlite } from '@electric-sql/pglite';
import { vector } from '@electric-sql/pglite-pgvector';

const password = Buffer.from(process.env.OCTIPUS_PGLITE_BRIDGE_PASSWORD ?? '', 'utf8');
if (password.length === 0) {
  process.stderr.write('pglite bridge: OCTIPUS_PGLITE_BRIDGE_PASSWORD is not set\n');
  process.exit(1);
}
delete process.env.OCTIPUS_PGLITE_BRIDGE_PASSWORD;
const dataDir = process.argv[process.argv.length - 1];
const db = await PGlite.create({ dataDir, extensions: { vector } });

// Untyped first messages: SSL/GSS negotiation and the startup packet.
const SSL_REQUEST = 80877103;
const GSS_REQUEST = 80877104;

function msg(type, body) {
  const out = Buffer.alloc(5 + body.length);
  out.write(type, 0, 'latin1');
  out.writeInt32BE(4 + body.length, 1);
  body.copy(out, 5);
  return out;
}
const int32 = (n) => { const b = Buffer.alloc(4); b.writeInt32BE(n); return b; };
const cstr = (s) => Buffer.from(`${s}\0`, 'utf8');

const AUTH_CLEARTEXT = 3;
const authFailed = msg('E', Buffer.concat([
  cstr('SFATAL'), cstr('VFATAL'), cstr('C28P01'), cstr('Mpassword authentication failed'), Buffer.from([0]),
]));
// `p` message body: the password as a C string.
function passwordOk(body) {
  const given = body.subarray(0, body.length - 1);
  return body[body.length - 1] === 0 && given.length === password.length && timingSafeEqual(given, password);
}

// PGlite has no startup handshake of its own: answer it like a server whose
// password check just succeeded.
function startupReply() {
  const params = [['server_version', '18'], ['server_encoding', 'UTF8'], ['client_encoding', 'UTF8'],
    ['DateStyle', 'ISO, MDY'], ['integer_datetimes', 'on'], ['standard_conforming_strings', 'on'], ['TimeZone', 'UTC']];
  return Buffer.concat([
    msg('R', int32(0)),
    ...params.map(([k, v]) => msg('S', Buffer.concat([cstr(k), cstr(v)]))),
    msg('K', Buffer.concat([int32(process.pid), int32(0)])),
    msg('Z', Buffer.from('I')),
  ]);
}

const server = createServer((sock) => {
  let buf = Buffer.alloc(0);
  // 'startup' -> 'auth' (password requested) -> 'ready'
  let state = 'startup';
  let chain = Promise.resolve();
  sock.on('data', (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    for (;;) {
      if (state === 'startup') {
        if (buf.length < 8) return;
        const len = buf.readInt32BE(0);
        if (len < 8 || len > 10000) { sock.destroy(); return; }
        if (buf.length < len) return;
        const code = buf.readInt32BE(4);
        buf = buf.subarray(len);
        if (code === SSL_REQUEST || code === GSS_REQUEST) { sock.write('N'); continue; }
        state = 'auth';
        sock.write(msg('R', int32(AUTH_CLEARTEXT)));
        continue;
      }
      if (buf.length < 5) return;
      const len = buf.readInt32BE(1);
      if (len < 4 || (state === 'auth' && len > 1028)) { sock.destroy(); return; }
      if (buf.length < 1 + len) return;
      const one = buf.subarray(0, 1 + len);
      buf = buf.subarray(1 + len);
      if (state === 'auth') {
        // Only a correct password message gets past here; anything else ends the connection.
        if (one[0] !== 0x70 || !passwordOk(one.subarray(5))) { sock.end(authFailed); buf = Buffer.alloc(0); state = 'closed'; return; }
        state = 'ready';
        sock.write(startupReply());
        continue;
      }
      if (state !== 'ready') return;
      if (one[0] === 0x58) { chain = chain.then(() => sock.end()); return; } // Terminate, after pending replies
      // Messages run strictly in order; a reply goes out as soon as PGlite produced it.
      chain = chain.then(() => db.execProtocolRaw(one).then((out) => { if (out.length) sock.write(out); }))
        .catch((err) => { process.stderr.write(`pglite bridge: ${err?.message ?? err}\n`); sock.destroy(); });
    }
  });
  sock.on('error', () => {});
});

server.listen(0, '127.0.0.1', () => process.stdout.write(`PORT ${server.address().port}\n`));
const stop = () => { server.close(); db.close().finally(() => process.exit(0)); };
process.on('SIGTERM', stop);
process.on('SIGINT', stop);
