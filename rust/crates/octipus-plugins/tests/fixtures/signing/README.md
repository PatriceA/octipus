Golden fixtures for `tests/signing_golden.rs`, made with the Node CLI
(`octi plugin …`, `scripts/plugin.ts`) unless noted. Test keys only; the
passphrase of `enc.key` and `rust-enc.key` is in `passphrase.txt`.

- `plain.key`/`.pub`: `keygen plain` (unencrypted).
- `enc.key`/`.pub`: `keygen enc --passphrase-file -`.
- `pkg/octipus-plugin.sig`: `sign pkg --key plain.key`.
- `index.json.sig`: `sign-index index.json --key enc.key --passphrase-file -`.
- `expected-hash.json`, `expected-permissions.json`: `hash pkg --json`, `permissions pkg --json`.
- `keys.json.sig`: `sign-keys keys.json --key enc.key --passphrase-file -` (`keys.json`
  lists `plain.pub` as its signing key).
- `rust-enc.key`/`.pub`: Rust `octipus plugin keygen rust-enc --passphrase-file -`.
- `rust-key-index.json.sig`: Node `sign-index rust-key-index.json --key rust-enc.key --passphrase-file -`
  (Node reads a Rust-encrypted key).
