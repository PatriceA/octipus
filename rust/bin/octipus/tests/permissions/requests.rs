//! A request for every operation, with the ids of the first user's rows where
//! it names something.

use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use super::seed::Ids;

/// The table whose row a path parameter names, by the longest path before it.
const PATHS: &[(&str, &str)] = &[
    ("/__artifacts__/a/", "artifacts.slug"),
    ("/a/", "artifacts.slug"),
    ("/api/admin/approvals/", "agent_approvals"),
    ("/api/admin/group-channels/", "group_channels"),
    ("/api/admin/impersonate/", "users"),
    (
        "/api/admin/notification-destinations/",
        "notification_destinations",
    ),
    ("/api/admin/orgs/", "organizations"),
    ("/api/admin/permission-requests/", "permission_requests"),
    ("/api/admin/quotas/", "users"),
    ("/api/admin/spend-budgets/", "spend_budgets"),
    ("/api/admin/users/", "users"),
    ("/api/agents/", "agents"),
    ("/api/artifacts/", "artifacts"),
    ("/api/auth/api-tokens/", "api_tokens"),
    ("/api/cases/", "cases"),
    ("/api/chat/approvals/", "agent_approvals"),
    ("/api/companion/goals/", "companion_goals"),
    ("/api/companion/instructions/", "companion_instructions"),
    ("/api/companion/suggestions/", "companion_suggestions"),
    ("/api/companion/threads/", "companion_goals"),
    ("/api/contacts/", "contacts"),
    ("/api/context-hooks/", "context_hooks"),
    ("/api/documents/", "documents"),
    ("/api/email/snoozed/", "email_snoozes"),
    ("/api/eval/results/", "eval_runs"),
    ("/api/evaluations/conformance/runs/", "conformance_runs"),
    ("/api/evaluations/eval/runs/", "eval_runs"),
    ("/api/hooks/", "hooks"),
    ("/api/hooks/incoming/", "hooks"),
    ("/api/knowledge/", "embeddings"),
    ("/api/mail/accounts/", "mail_accounts"),
    ("/api/mail/client/messages/", "mail_messages"),
    ("/api/mail/drafts/", "mail_messages"),
    ("/api/mail/messages/", "mail_messages"),
    ("/api/me/group-channels/", "group_channels"),
    ("/api/me/models/", "user_model_bindings"),
    ("/api/me/sessions/", "sessions"),
    ("/api/me/workspaces/", "workspaces"),
    ("/api/memory/", "memories"),
    ("/api/models/", "model_config"),
    ("/api/models/usage/session/", "sessions"),
    ("/api/notes/", "notes"),
    ("/api/notes/proposals/", "note_edit_proposals"),
    ("/api/notifications/", "notifications"),
    ("/api/permission-requests/", "permission_requests"),
    ("/api/pipelines/", "pipelines"),
    ("/api/pipelines/templates/", "pipeline_templates"),
    ("/api/plugin-host/calendar/events/", "plugin_items"),
    ("/api/plugin-host/documents/", "documents"),
    ("/api/plugin-host/mail/drafts/", "plugin_items"),
    ("/api/plugin-host/mail/messages/", "mail_messages"),
    ("/api/record-types/", "record_types"),
    ("/api/records/", "records"),
    ("/api/recurring-tasks/", "hooks"),
    ("/api/remote-spaces/", "remote_spaces"),
    ("/api/runs/", "sessions"),
    ("/api/scan-folders/", "scan_folders"),
    ("/api/sessions/", "sessions"),
    ("/api/skills/", "skills"),
    ("/api/skills/proposals/", "skill_proposals"),
    ("/api/skills/topics/", "skills"),
    ("/api/skills/topics/bulk/", "skills"),
    ("/api/spaces/", "workspaces"),
    ("/api/swarm/nodes/", "swarm_nodes"),
    ("/api/tasks/", "tasks"),
    ("/api/trajectories/", "trajectory_runs"),
    ("/api/vault/", "vault"),
    ("/api/verification/", "sessions"),
    ("/api/workspace/repos/", "workspace_repos"),
];

/// The table of a further path parameter, a query parameter or a body field.
const FIELDS: &[(&str, &str)] = &[
    ("accountId", "mail_accounts"),
    ("agentId", "agents"),
    ("appId", "inline_ui_blocks"),
    ("assigneeUserId", "users"),
    ("blockId", "inline_ui_blocks"),
    ("changeId", "self_changes"),
    ("connectionChangeId", "space_changes"),
    ("connectionId", "space_connections"),
    ("createdByAgentId", "agents"),
    ("entryId", "embeddings"),
    ("guestLinkId", "session_guest_links"),
    ("guestMessageId", "session_guest_messages"),
    ("id", "documents"),
    ("incidentId", "companion_incidents"),
    ("intoId", "tasks"),
    ("inviteId", "workspace_invites"),
    ("itemId", "plan_items"),
    ("lastReadMessageId", "messages"),
    ("linkId", "case_links"),
    ("memberIds", "users"),
    ("messageId", "messages"),
    ("modelId", "model_config"),
    ("monitorId", "monitors"),
    ("noteId", "notes"),
    ("orgId", "organizations"),
    ("organizationId", "organizations"),
    ("parentId", "notes"),
    ("afterMessageId", "messages"),
    ("spaceId", "workspaces"),
    ("remoteSpaceId", "remote_spaces"),
    ("planId", "plan_items"),
    ("presetId", "profiles"),
    ("pullRequestId", "session_pull_requests"),
    ("recipientUserId", "users"),
    ("repoIds", "workspace_repos"),
    ("requestId", "agent_approvals"),
    ("revisionId", "note_revisions"),
    ("roomId", "sessions"),
    ("rootAgentId", "agents"),
    ("rootSessionId", "sessions"),
    ("runId", "trajectory_runs"),
    ("sessionId", "sessions"),
    ("skillId", "skills"),
    ("skillIds", "skills"),
    ("exportId", "artifact_exports"),
    ("sourceName", "artifact_data_sources.name"),
    ("sourceId", "artifact_data_sources"),
    ("stageId", "pipeline_nodes"),
    ("taskId", "tasks"),
    ("taskIds", "tasks"),
    ("threadId", "companion_goals"),
    ("userId", "users"),
    ("versionId", "artifact_versions"),
    ("workspaceId", "workspaces"),
];

/// The table of an argument of an agent's tool: group, start of its name (the
/// longer first), argument. Or `=` and the value of an argument that says
/// what an id means, or without which nothing happens.
const ARGUMENTS: &[(&str, &str, &str, &str)] = &[
    ("artifacts", "", "artifact_id", "artifacts"),
    ("artifacts", "", "export_id", "artifact_exports"),
    ("artifacts", "", "id", "artifacts"),
    ("artifacts", "", "source_id", "artifact_data_sources"),
    ("artifacts", "get_", "slug", "artifacts.slug"),
    ("cases", "get_contact", "id", "contacts"),
    ("cases", "update_contact", "id", "contacts"),
    ("cases", "", "id", "cases"),
    (
        "companion",
        "retire_instruction",
        "id",
        "companion_instructions",
    ),
    ("companion", "", "goalId", "companion_goals"),
    ("companion", "", "id", "companion_goals"),
    ("documents", "", "id", "documents"),
    ("inline-ui", "", "id", "inline_ui_blocks"),
    ("knowledge", "", "entity_id", "notes"),
    ("knowledge", "", "entity_type", "=note"),
    ("knowledge", "", "entry_id", "embeddings"),
    ("knowledge", "", "from_id", "notes"),
    ("knowledge", "", "from_type", "=note"),
    ("knowledge", "", "id", "embeddings"),
    ("knowledge", "", "to_id", "notes"),
    ("knowledge", "", "to_type", "=note"),
    ("mail", "", "account_id", "mail_accounts"),
    ("mail", "", "id", "mail_messages"),
    ("messaging", "", "user_id", "users"),
    ("monitor", "", "id", "monitors"),
    ("notes", "", "id", "notes"),
    ("notes", "", "note_id", "notes"),
    ("plan", "", "id", "plan_items"),
    ("profiles", "", "id", "profiles"),
    ("profiles", "update_profile", "name", "=New name"),
    ("records", "", "id", "records"),
    ("scheduling", "", "id", "hooks"),
    ("task_state", "", "id", "task_state"),
    ("tasks", "", "id", "tasks"),
];

/// The arguments of an agent's tool, and whether one names a thing.
pub fn arguments(group: &str, name: &str, tool: &Value) -> (Value, bool) {
    let mut schema = tool["parameters"].clone();
    let mut names = false;
    for (key, value) in schema["properties"].as_object_mut().into_iter().flatten() {
        let table = ARGUMENTS
            .iter()
            .find(|(g, start, k, _)| *g == group && name.starts_with(start) && k == key);
        if let Some((.., table)) = table {
            value["table"] = json!(table);
        }
        names |=
            table.is_some_and(|t| !t.3.starts_with('=')) || FIELDS.iter().any(|(f, _)| f == key);
    }
    (schema, names)
}

fn field(name: &str, ids: &Ids) -> Option<String> {
    let table = FIELDS.iter().find(|(f, _)| *f == name)?.1;
    ids.get(table).cloned()
}

fn first_parameter(path: &str) -> Option<&'static str> {
    let before = &path[..path.find('{')?];
    PATHS.iter().find(|(p, _)| *p == before).map(|(_, t)| *t)
}

/// Does the path name something that belongs to one user?
pub fn personal(path: &str) -> bool {
    !path.starts_with("/api/admin/") && first_parameter(path).is_some()
}

/// Bodies whose rules are only in the code, or where the made one is refused
/// before the owner is looked at.
fn by_hand(method: &str, path: &str, ids: &Ids) -> Option<Value> {
    let key = "0a0a0a0a-0a0a-4a0a-8a0a-0a0a0a0a0a0a";
    Some(match (method, path) {
        ("PATCH", "/api/companion/goals/{id}") => json!({"expectedRevision": 0, "priority": 2}),
        ("POST", "/api/companion/goals/{id}/adopt") => {
            json!({"expectedRevision": 0, "sessionId": ids["sessions"], "purpose": "x"})
        }
        ("POST", "/api/companion/goals/{id}/messages") => {
            json!({"requestKey": key, "sessionId": ids["sessions"], "message": "x"})
        }
        ("POST", "/api/companion/goals/{id}/sessions") => {
            json!({"requestKey": key, "expectedRevision": 0})
        }
        ("PATCH", "/api/contacts/{id}") => json!({"notes": "x"}),
        ("POST", "/api/cases/{id}/links") => {
            json!({"entityType": "document", "entityId": ids["documents"]})
        }
        ("POST", "/api/cases/{id}/follow-ups") => {
            json!({"title": "x", "remindAt": "2030-01-01T00:00:00.000Z"})
        }
        ("PATCH", "/api/me/workspaces/{id}") => json!({"name": "Team"}),
        ("PATCH", "/api/me/group-channels/{id}") => json!({"mode": "listen"}),
        ("POST", "/api/spaces/{id}/rooms") => json!({"title": "x", "visibility": "space"}),
        ("POST", "/api/spaces/{id}/connections") => {
            json!({"name": "x", "protectionLevel": 1, "endpoint": {"transport": "stdio", "command": "true"}})
        }
        ("POST", "/api/spaces/{id}/changes/{connectionChangeId}/decision") => {
            json!({"decision": "reject", "digest": "0".repeat(64)})
        }
        ("POST", "/api/spaces/{id}/changes/{connectionChangeId}/resolve") => {
            json!({"happened": true})
        }
        ("PUT", "/api/spaces/{id}/connections/{connectionId}/endpoint") => {
            json!({"endpoint": {"transport": "stdio", "command": "true"}})
        }
        ("PUT", "/api/spaces/{id}/connections/{connectionId}/tools") => {
            json!({"name": "x", "mode": "blocked"})
        }
        ("POST", "/api/chat/approvals/{id}/secret") => json!({"value": "x"}),
        ("POST", "/api/companion/suggestions/{id}") => json!({"action": "dismiss"}),
        _ => return None,
    })
}

fn escaped(value: &str) -> String {
    value.replace(' ', "%20")
}

/// Method, path with query, and body.
pub fn request(
    contract: &Value,
    method: &str,
    path: &str,
    ids: &Ids,
) -> (String, String, Option<Value>) {
    let mut out = String::new();
    let mut rest = path;
    let mut first = true;
    while let Some((before, after)) = rest.split_once('{') {
        let (name, after) = after.split_once('}').unwrap();
        out.push_str(before);
        let id = if first {
            first_parameter(path).and_then(|t| ids.get(t).cloned())
        } else {
            field(name, ids)
        };
        let id = id.or_else(|| (name == "index").then(|| "0".into()));
        out.push_str(&escaped(&id.unwrap_or_else(|| "x".into())));
        first = false;
        rest = after;
    }
    out.push_str(rest);
    let operation = &contract["paths"][path][method.to_lowercase()];
    let mut mark = '?';
    for p in operation["parameters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["in"] == "query")
    {
        let name = p["name"].as_str().unwrap();
        let value = field(name, ids).or_else(|| (p["required"] == true).then(|| "x".into()));
        if let Some(value) = value {
            write!(out, "{mark}{name}={}", escaped(&value)).unwrap();
            mark = '&';
        }
    }
    let body = operation["requestBody"]["content"]
        .as_object()
        .and_then(|c| c.values().next())
        .map(|c| example(&c["schema"], "", ids));
    let body = body
        .or_else(|| (method != "GET").then(|| json!({})))
        .map(|b| by_hand(method, path, ids).unwrap_or(b));
    (method.to_owned(), out, body)
}

/// A gateway message of this kind.
pub fn frame(schema: &Value, kind: &str, ids: &Ids) -> Value {
    let mut frame = example(schema, "", ids);
    let own = |table: &str| ids[table].clone();
    match kind {
        "chat.queue.cancel" | "chat.queue.edit" | "chat.queue.promote" => {
            frame["id"] = json!(own("session_followups"));
        }
        "chat.queue.reorder" => frame["ids"] = json!([own("session_followups")]),
        "permission.respond" => frame["requestId"] = json!(own("permission_requests")),
        "subscribe" => {
            frame["patterns"] = json!(["*"]);
        }
        _ => {}
    }
    frame
}

/// One subscription for each thing: a single refusal refuses the whole message.
pub fn subscriptions(ids: &Ids) -> Vec<Value> {
    let one = |(kind, table): (&str, &str)| json!({"type": "subscribe", "resources": [format!("{kind}:{}", ids[table])]});
    [
        ("agent", "agents"),
        ("artifact", "artifacts"),
        ("note", "notes"),
        ("pipeline", "pipelines"),
        ("room", "sessions"),
        ("session", "sessions"),
        ("space", "workspaces"),
        ("workspace", "workspaces"),
    ]
    .map(one)
    .into()
}

/// A small valid value: what is required, and all that names something.
fn example(schema: &Value, name: &str, ids: &Ids) -> Value {
    if let Some(table) = schema["table"].as_str() {
        if let Some(value) = table.strip_prefix('=') {
            return json!(value);
        }
        if let Some(id) = ids.get(table) {
            return json!(id);
        }
    }
    if let Some(v) = schema.get("const") {
        return v.clone();
    }
    if let Some(v) = schema["enum"].as_array().and_then(|e| e.first()) {
        return v.clone();
    }
    for many in ["anyOf", "oneOf"] {
        if let Some(options) = schema[many].as_array() {
            let real = options.iter().find(|o| o["type"] != "null");
            return example(real.unwrap_or(&options[0]), name, ids);
        }
    }
    let number = |key: &str| schema[key].as_u64().and_then(|n| usize::try_from(n).ok());
    match schema["type"].as_str() {
        Some("string") => field(name, ids).map_or_else(
            || match schema["format"].as_str() {
                Some("uuid") => json!(ids["sessions"]),
                Some("email") => json!("x@example.com"),
                Some("uri") => json!("https://example.com/"),
                Some("date-time") => json!("2030-01-01T00:00:00.000Z"),
                Some("date") => json!("2030-01-01"),
                _ => {
                    // What the first user writes carries the mark, so that it shows when it reaches others.
                    let text = ids.get("text").cloned().unwrap_or_else(|| "x".into());
                    let long = number("maxLength").is_none_or(|n| n >= text.len());
                    let free = schema.get("pattern").is_none();
                    json!(if long && free {
                        text
                    } else {
                        "x".repeat(number("minLength").unwrap_or(1).max(1))
                    })
                }
            },
            Value::String,
        ),
        Some("number" | "integer") => schema.get("minimum").cloned().unwrap_or(json!(1)),
        Some("boolean") => json!(true),
        Some("array") => {
            let wanted =
                number("minItems").unwrap_or(0) > 0 || FIELDS.iter().any(|(f, _)| *f == name);
            Value::Array(vec![example(&schema["items"], name, ids); wanted.into()])
        }
        _ => {
            let required: Vec<&str> = schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut out = Map::new();
            for (key, value) in schema["properties"].as_object().into_iter().flatten() {
                let names = value.get("table").is_some() || FIELDS.iter().any(|(f, _)| f == key);
                if required.contains(&key.as_str()) || names {
                    out.insert(key.clone(), example(value, key, ids));
                }
            }
            Value::Object(out)
        }
    }
}
