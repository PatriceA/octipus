# octipus-collab

Rust live-note state for the atomic gateway cutover owned by plan item
`1bcb2442`. This crate does not register public routes and does not start a
second document hub alongside Node.

## Host contract

`DocumentHub<H>` owns CRDT histories, epochs, peers, cursor ownership, merge
bases and deadlines. Its `Host` implementation supplies:

- authoritative space-note loading and note-specific membership, including guest
  scope and audience; personal notes must not be loaded;
- membership version changes, gateway delivery, `doc:<noteId>` resources and
  presence notifications;
- a conditional body write and corresponding revision committed atomically, or
  `None` on a digest conflict;
- link/tag/search reindexing and optional live to-do tick forwarding.

Host callbacks execute inside the per-note lock. Implement them directly over
repositories/indexers; do not re-enter the same note through the hub or a route
handler.

Connection ids and user ids come from the authenticated gateway, never from a
peer's supplied identity. The hub checks ownership before applying peer frames.
The API adapter must authorize external writers before invoking
`apply_external`, `append` or `append_with`.

Every closed-note writer must use `write_closed` and re-read its row inside the
callback. `None` means a document opened meanwhile: retry through the live
writer path. Closed writes, first join, external writes and persistence share
the same note lock. Do not re-enter the same note from a closed-write callback.

## Lifecycle

The gateway owner calls `maintain()` often enough to service the configured
debounce/index deadlines. It also removes disconnected peers with
`connection_closed()`, propagates membership/archive changes and calls
`flush_all()` before shutdown. Handle and log every returned error. Failed
saves retain dirty text and authors; a conditional-write conflict rebuilds the
document under a new epoch.

There are no spawned workers, background timers, Docker containers or subprocesses
in the production crate. Tests use an explicitly terminated Node Yjs oracle.
The low-level `Document::apply_update` accepts already admitted updates;
untrusted peer frames must go through `DocumentHub::update`.

## Wire and policy

The root text is `body`, using Yjs v1 updates and UTF-16 offsets. Newline
normalization, text-only admission, byte/state caps, cursor identity stamping,
two cursor ids per connection, logical clocks, guest visibility, rate limits and
warm reconnects follow the Node hub. Merge/splice behavior is compared directly
with Node, including repeated text, word conflicts and supplementary characters.

Yrs stores clocks in u32. Values outside that range are explicitly refused
before its decoder runs; JavaScript-safe client identifiers retain their full
53 bits. This limit must remain an explicit deviation at gateway cutover.

The gateway/SQL host adapter and native route flip remain with the gateway
integration owner. They must pass the HTTP/WS conformance scenarios before
the registry changes.

## Checks

From `rust/`:

```sh
cargo test -p octipus-collab
cargo clippy -p octipus-collab --all-targets --all-features -- -D warnings
```

Live oracle tests require repository test dependencies and Node/tsx. The recorded
Yjs v1 fixture also verifies basic decoding without Node. These tools are not
backend runtime dependencies.
