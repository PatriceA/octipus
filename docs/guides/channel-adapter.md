# Building a channel adapter

Use this guide to add an external messaging channel to the Rust backend. Start with the [channel registry](../../rust/crates/octipus-api/src/routes/channels/registry.rs), which defines the internal `Channel` trait and the `Outbound` message shape. The trait lives inside `octipus-api`. Adding an adapter requires a change to that crate.

## Connect the platform

1. Add the adapter alongside the [existing channel implementations](../../rust/crates/octipus-api/src/routes/channels/). Implement `kind`, `name`, `connected`, and `webhook`. Implement `send` for outbound replies and add media, typing, or shutdown behavior when the platform needs it.
2. Wire startup into the [channel lifecycle](../../rust/crates/octipus-api/src/routes/channels.rs). It starts configured external adapters and registers them with `registry::register`. For a polling example, follow the [Telegram adapter](../../rust/crates/octipus-api/src/routes/channels/telegram.rs) and its call to `tokio::spawn(t.poll())`. For a webhook example, follow the [WhatsApp adapter](../../rust/crates/octipus-api/src/routes/channels/whatsapp.rs) and its GET verification and POST delivery routes.
3. For an incoming one-to-one message, map the verified platform event to `Inbound` and call `inbound::route`. The [inbound handler](../../rust/crates/octipus-api/src/routes/channels/inbound.rs) resolves the linked user and session and dispatches the message. Keep platform-specific parsing in the adapter.
4. Send replies through the adapter's `send` method and return the platform message ID. Use the existing [delivery module](../../rust/crates/octipus-api/src/routes/channels/delivery.rs) for callers that require durable delivery and retry behavior.

## Verify the adapter

Follow the Telegram module's tests for an adapter-level example. Test platform event parsing and outbound formatting with a local stub. Use the [channel PostgreSQL tests](../../rust/crates/octipus-api/src/routes/channels/tests_pg.rs) as a reference for behavior that depends on account linking or persisted delivery state.

From `rust/`, run the existing Telegram adapter tests with:

```bash
cargo test -p octipus-api --lib routes::channels::telegram::tests
```

**Last updated:** 2026-12-21. Checked the channel trait, startup path, inbound handler, and test module against the Rust source. Tests were not run.
