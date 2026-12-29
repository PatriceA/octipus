//! What is meant to be so, each with its reason. An entry nothing needs any
//! more fails the test, so the lists stay true.

const RUNS: &str = "an admin sees and steers every user's personal pipelines and runs";
const REVIEW: &str = "an admin reviews what the install learns and shares";

/// People who reach a thing that is not theirs: person, operation, why.
pub const MEANT: &[(&str, &str, &str)] = &[
    ("admin", "DELETE /api/pipelines/templates/{id}", RUNS),
    ("admin", "DELETE /api/pipelines/{id}/plan/{itemId}", RUNS),
    ("admin", "GET /api/evaluations/eval/runs/{id}", REVIEW),
    ("admin", "GET /api/pipelines/{id}", RUNS),
    ("admin", "GET /api/pipelines/{id}/checkpoints", RUNS),
    ("admin", "GET /api/pipelines/{id}/plan", RUNS),
    ("admin", "GET /api/skills/{id}/export", REVIEW),
    ("admin", "GET /api/swarm/nodes/{id}", RUNS),
    ("admin", "PATCH /api/pipelines/{id}/plan/{itemId}", RUNS),
    ("admin", "PATCH /api/pipelines/{id}/settings", RUNS),
    ("admin", "POST /api/pipelines/{id}/stop", RUNS),
    (
        "bob+carol+guest+nobody",
        "PATCH /api/spaces/{id}/rooms/{roomId}/me",
        "Carol keeps her own read marker in a room she reads",
    ),
];

/// Answers without a session, and why.
pub const PUBLIC: &[(&str, &str)] = &[
    ("GET /health", "for monitoring"),
    ("GET /api/health", "for monitoring"),
    (
        "GET /api/auth/registration",
        "the sign-in page asks whether accounts are open",
    ),
    (
        "POST /api/auth/passkey/auth/options",
        "whoever wants to sign in asks for a challenge",
    ),
    (
        "POST /api/auth/passkey/register/options",
        "the answer says that nobody is signed in",
    ),
    ("POST /api/auth/passkey/register/verify", "the same"),
    (
        "GET /api/settings/setup-status",
        "the first page asks whether to set up",
    ),
    (
        "GET /a/{slug}",
        "the page that asks a viewer to open an artifact, without its content",
    ),
    ("GET /__artifacts__/a/{slug}", "the same page"),
    (
        "POST /api/channels/whatsapp/webhook",
        "the provider always gets OK; an unsigned message is dropped",
    ),
    (
        "POST /api/voice/webhook/{provider}",
        "no phone provider is set up here, so the call is hung up",
    ),
    ("POST /api/voice/webhook/{provider}/status", "the same"),
    (
        "GET /api/guest/session",
        "a guest link's token, sent in a header, is the credential; without one there is no link",
    ),
    ("POST /api/guest/messages", "the same"),
];

/// Where the owner is refused like everybody else, so that a refusal proves
/// nothing here: the start of the operation or of its path, and why.
pub const UNPROVEN: &[(&str, &str)] = &[
    (
        "artifacts/remove_artifact_",
        "names a part of an artifact, which this one lacks",
    ),
    (
        "artifacts_toolbox/",
        "names a widget, the same for everybody",
    ),
    (
        "cases/create_contact",
        "the owner has no such organization either",
    ),
    ("cases/find_contacts", "none has the name asked for"),
    (
        "cases/unlink_from_case",
        "names the thing at the other end of a link",
    ),
    (
        "cases/update_contact",
        "the owner has no such organization either",
    ),
    ("companion/advance_incident", "needs one of two arguments"),
    ("companion/report", "only the Companion's own turn reports"),
    (
        "email-processor/",
        "needs a connected mailbox, the caller's own",
    ),
    ("knowledge/read_knowledge", "needs an embedding model"),
    ("knowledge/traverse_knowledge", "the note has no links"),
    ("mail/list_mail", "none is in the folder asked for"),
    ("monitor/", "needs the chat that set it"),
    ("notes/suggest_links", "needs an embedding model"),
    ("task_state/", "needs the chat of the task"),
    ("/api/plugin-packages/", "no plugin is installed here"),
    ("/api/plugins/", "no plugin is installed here"),
    ("/api/plugin-ui/", "no plugin is installed here"),
    (
        "/api/plugin-host/",
        "only a plugin's own run gets in, by its proxy",
    ),
    ("/api/email/", "needs a connected mailbox, the caller's own"),
    (
        "/api/calendar/events/",
        "needs a connected calendar, the caller's own",
    ),
    ("/api/mail/", "needs a real mail server"),
    ("/api/auth/oauth/", "needs a sign-in provider"),
    ("/api/scim/", "needs the organization's token"),
    ("/api/saml/", "needs a sign-in provider"),
    (
        "/api/forms/{token}",
        "the token is the key; only its hash is stored",
    ),
    (
        "/api/invites/{token}",
        "the token is the key; only its hash is stored",
    ),
    ("/api/media/public/{token}", "the token is the key"),
    (
        "/api/feeds/calendar/{file}",
        "the file name is the key; only its hash is stored",
    ),
    ("/api/webhooks/{path}", "the sender signs"),
    ("/api/hooks/incoming/{hookId}", "the sender signs"),
    ("/api/voice/webhook/", "the provider signs"),
    ("/voice/media/", "the provider signs"),
    ("/a/{slug}/data/", "the viewer's token is the key"),
    (
        "/__artifacts__/a/{slug}/data/",
        "the viewer's token is the key",
    ),
    (
        "/api/auth/channel-bindings/",
        "names a chat account, looked up under the caller",
    ),
    (
        "/api/devices/",
        "names a device, looked up under the caller",
    ),
    ("/api/persona/", "names a part of the caller's own persona"),
    (
        "/api/tools/permissions/",
        "names a tool, looked up under the caller",
    ),
    (
        "/api/hooks/suggestions/",
        "names a suggestion, the same for everybody",
    ),
    ("/api/models/", "the install's models"),
    (
        "/api/me/models/",
        "names a private model, looked up under the caller",
    ),
    ("/api/settings/", "admins only"),
    ("/api/backups/", "admins only"),
    ("/api/admin/federation/", "admins only"),
    (
        "/api/chat/approvals/",
        "waits in memory for a running agent",
    ),
    ("/api/sessions/{id}/apps/", "needs a running app"),
    ("/api/sessions/{id}/attachments", "takes files, not JSON"),
    ("/api/workspace/repos/{id}", "needs the repository on disk"),
    ("/api/remote-spaces/", "needs another install"),
    ("/api/protection/", "names a kind of thing first"),
    (
        "DELETE /api/knowledge/{id}",
        "the entry belongs to a document, which goes as a whole",
    ),
    (
        "DELETE /api/cases/{id}/links/",
        "the owner's own change replaced the link",
    ),
    (
        "DELETE /api/record-types/{id}/form-links/",
        "the owner's own change replaced the link",
    ),
    (
        "DELETE /api/tasks/{id}/notes/",
        "the owner's own change replaced the link",
    ),
    (
        "DELETE /api/me/group-channels/{id}/bind",
        "the owner's own change removed the channel",
    ),
    ("DELETE /api/agents/{id}", "nothing runs"),
    ("POST /api/agents/{id}/", "nothing runs"),
    (
        "DELETE /api/hooks/{id}",
        "gone with the scheduled task before it",
    ),
    ("DELETE /api/pipelines/", "the admin removed it before"),
    (
        "POST /api/skills/proposals/",
        "the owner approved it before",
    ),
    (
        "PUT /api/companion/goals/{id}/authorization",
        "needs a repository on disk",
    ),
    (
        "PUT /api/vault/{id}/api-connection",
        "needs a whole connection",
    ),
];
