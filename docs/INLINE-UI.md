# Interactive answers in saved sessions

Use this guide to understand which interactive answers the Rust backend can serve. Saved sessions can contain interactive blocks created before the upgrade. The native root agent does not offer or create new interactive blocks during chat.

## Open or save a stored block

Open the original chat in the web client. If the saved reply displays an interactive card, use its save action to promote it to an artifact. Its availability follows the session’s access permissions.

| Method and path | Use |
|---|---|
| `GET /api/sessions/{id}/inline-ui/{blockId}` | Read a stored interactive answer in a session you can access. |
| `POST /api/sessions/{id}/inline-ui/{blockId}/promote` | Promote a stored block to an artifact. |

For example, use the session ID and block ID from an existing reply to look up that block through the GET route. See the [API contract](../contract/openapi.json) for the response schema.

The [session handlers](../rust/crates/octipus-api/src/routes/sessions/answers.rs) implement stored-block reads and promotion. The [web components](../web/components/chat/inline-ui/) render interactive answers. The [inline UI tool](../rust/crates/octipus-api/src/tool_hosts/inline_ui.rs) requires an offer from the root agent to retrieve source for use in a new answer.

**Last updated 2026-12-21.** Checked routes and offer behavior in the Rust source. Live UI behavior was untested.
