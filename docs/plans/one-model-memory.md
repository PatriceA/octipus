# Memory on one chat model

Goal: an owner can save and rediscover knowledge after restarting or switching sessions on a Rust installation with just one tool-capable CLI or API chat model. Embeddings enrich matches. They are optional. An unattended tool-free call is a separate capability.

1. Store owner-quoted facts as text when embeddings are absent. Keep source checks, atomic deduplication, expiry, undo and workspace scoping. Exercise a fresh chat with no auxiliary provider.
2. Search stored notes, lessons and extracted documents by keyword, including older items missing from the title index. Use the same access and content protection boundaries for automatic and explicit lookups.
3. Review meaningful events during attended work and preserve eligible evidence around manual and automatic compaction. Use the main model, defer work when a vendor owns compaction and never run an unrestricted CLI unattended. Keep temporary authorizations and secrets out. Expose status and opt-out.
4. Explain capabilities, saved changes, pending work and undo in the web client. Test fresh, CLI-only, protected and disabled configurations. Update setup and operator documentation.

Each change receives focused tests, independent review, a PR and CI before merge. Validate both that the next session has evidence and that another user, shared workspace or cleared conversation cannot import it.
