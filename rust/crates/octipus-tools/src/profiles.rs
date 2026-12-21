//! The `profiles` tool group (`src/tools/profiles/index.ts` over
//! `src/db/repositories/profile-repository.ts`): people, organisations and
//! pets the user knows, with key/value facts.
//!
//! Deliberate fixes over Node (docs/plans/octipus-known-issues.md):
//! - #23: every by-id call (`get_profile` by id, `update_profile`,
//!   `add_fact`, `remove_fact`, `delete_profile`) is scoped to the caller's
//!   own profiles; Node reads and writes any user's profile by id.
//! - #10: an id that is not a uuid answers `Profile not found.` and a
//!   database failure answers a plain message; Node throws Drizzle's
//!   `Failed query: …` with the SQL and its parameters.

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::permissions::{Level, Permission};
use crate::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema, truthy};

const ID: &str = "profiles";

const PERMISSIONS: &[Permission] = &[Permission {
    action: "manage",
    description: "Manage people profiles and facts",
    default_level: Level::Allow,
    dangerous: false,
}];

/// One row as Drizzle hands it to the handler (timestamps as `Date` JSON).
const ROW: &str = r#"json_build_object(
    'id', id, 'name', name, 'relationship', relationship, 'category', category,
    'facts', facts, 'isUserProfile', is_user_profile,
    'createdAt', to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'),
    'updatedAt', to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"'))::text"#;

const NOT_FOUND: &str = "Profile not found.";

/// The `profiles` group on a database pool. Handlers run on the blocking
/// pool (see `middleware::run_handler`) and block on the runtime there.
pub struct Profiles {
    db: PgPool,
    handlers: Vec<Handler>,
}

impl Profiles {
    #[must_use]
    pub fn new(db: PgPool) -> Self {
        Self {
            db,
            handlers: handlers(),
        }
    }
}

#[allow(clippy::too_many_lines)] // one declaration per handler
fn handlers() -> Vec<Handler> {
    let h = |name, description, params: &[(&str, &str, &str, bool, Option<Value>)]| Handler {
        name,
        description,
        parameters: parameter_schema(params),
        permission_action: "manage",
    };
    vec![
        h(
            "list_profiles",
            "List all profiles (people, organizations, pets) for the current user.",
            &[],
        ),
        h(
            "get_profile",
            "Get a profile by ID or name. Provide either id or name.",
            &[
                ("id", "string", "Profile ID (UUID)", false, None),
                ("name", "string", "Profile name (fuzzy search)", false, None),
            ],
        ),
        h(
            "create_profile",
            "Create a new profile for a person, organization, or pet.",
            &[
                ("name", "string", "Name of the person/entity", true, None),
                (
                    "relationship",
                    "string",
                    "Relationship to user (self, mother, father, friend, colleague, boss, partner, sibling, etc.)",
                    false,
                    None,
                ),
                (
                    "category",
                    "string",
                    "Category: person, organization, or pet",
                    false,
                    Some(json!("person")),
                ),
                (
                    "is_user_profile",
                    "boolean",
                    "Set to true if this is the user's own profile",
                    false,
                    Some(json!(false)),
                ),
            ],
        ),
        h(
            "update_profile",
            "Update profile fields (name, relationship, category).",
            &[
                ("id", "string", "Profile ID", true, None),
                ("name", "string", "New name", false, None),
                ("relationship", "string", "New relationship", false, None),
                ("category", "string", "New category", false, None),
            ],
        ),
        h(
            "add_fact",
            "Add or update a fact on the profile of someone the USER KNOWS (a colleague, a family member, a contact). \
             If the key already exists, it is replaced. For a fact about the USER THEMSELVES, prefer `remember_this` \
             when you have it — that writes to long-term memory, which is re-read on every future turn, whereas a \
             profile fact about the user is only surfaced for people-related queries.",
            &[
                ("id", "string", "Profile ID", true, None),
                (
                    "key",
                    "string",
                    "Fact key (e.g., location, birthday, likes, email, phone, job, hobby)",
                    true,
                    None,
                ),
                ("value", "string", "Fact value", true, None),
                (
                    "source",
                    "string",
                    "How this fact was learned (e.g., \"user told us\", \"learned from conversation\")",
                    false,
                    Some(json!("user told us")),
                ),
            ],
        ),
        h(
            "remove_fact",
            "Remove a fact from a profile by its key.",
            &[
                ("id", "string", "Profile ID", true, None),
                ("key", "string", "Fact key to remove", true, None),
            ],
        ),
        h(
            "delete_profile",
            "Delete a profile permanently.",
            &[("id", "string", "Profile ID to delete", true, None)],
        ),
        h(
            "search_profiles",
            "Search profiles by name or fact values. Use this to find people by any attribute.",
            &[(
                "query",
                "string",
                "Search query (matches name and fact values)",
                true,
                None,
            )],
        ),
    ]
}

/// `USER_ID_RE` of src/security/principal.ts.
pub(crate) fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// `requireRealUserId`.
fn require_user(ctx: &ToolContext) -> Result<&str, ToolError> {
    if is_uuid(&ctx.user_id) {
        Ok(&ctx.user_id)
    } else {
        Err(ToolError::Failed(format!(
            "Expected a user id (uuid), got {}",
            Value::from(ctx.user_id.as_str())
        )))
    }
}

/// JavaScript's `String(v)` for the argument types a model sends.
// ponytail: objects/arrays stringify as JSON, not "[object Object]"; add when a caller sends them.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => octipus_models::js::stringify(other),
    }
}

/// A truthy argument as text (`if (args.x) …`), else `None`.
fn truthy_text(args: &Map<String, Value>, key: &str) -> Option<String> {
    truthy(args.get(key)).then(|| js_string(&args[key]))
}

fn db_failure(e: &sqlx::Error) -> ToolError {
    tracing::warn!(error = %e, "profiles: query failed");
    ToolError::Failed("Profile query failed.".into())
}

fn parse(row: &str) -> Result<Value, ToolError> {
    serde_json::from_str(row).map_err(|e| ToolError::Failed(e.to_string()))
}

fn facts(p: &Value) -> &[Value] {
    p["facts"].as_array().map_or(&[], Vec::as_slice)
}

/// The fact's `keys` that it has (`JSON.stringify` drops `undefined`).
fn pick(fact: &Value, keys: &[&str]) -> Value {
    let mut out = Map::new();
    for k in keys {
        if let Some(v) = fact.get(*k) {
            out.insert((*k).into(), v.clone());
        }
    }
    Value::Object(out)
}

/// `formatProfile`.
fn format_profile(p: &Value) -> Value {
    let facts: Vec<Value> = facts(p)
        .iter()
        .map(|f| pick(f, &["key", "value", "source", "learnedAt"]))
        .collect();
    json!({
        "id": p["id"], "name": p["name"], "relationship": p["relationship"],
        "category": p["category"], "isUserProfile": p["isUserProfile"], "facts": facts,
        "createdAt": p["createdAt"], "updatedAt": p["updatedAt"],
    })
}

impl Profiles {
    async fn rows(&self, sql: &str, binds: &[&str]) -> Result<Vec<Value>, ToolError> {
        let sql = format!("SELECT {ROW} FROM profiles WHERE {sql}");
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for b in binds {
            q = q.bind(*b);
        }
        let rows = q.fetch_all(&self.db).await.map_err(|e| db_failure(&e))?;
        rows.iter().map(|r| parse(r)).collect()
    }

    /// `findById`, scoped to the caller (#23); a non-uuid id finds nothing (#10).
    async fn find(&self, user: &str, id: &str) -> Result<Option<Value>, ToolError> {
        if !is_uuid(id) {
            return Ok(None);
        }
        Ok(self
            .rows("id = $1::uuid AND user_id = $2::uuid LIMIT 1", &[id, user])
            .await?
            .into_iter()
            .next())
    }

    /// An `UPDATE … RETURNING` of the caller's profile `id`.
    async fn update(
        &self,
        user: &str,
        id: &str,
        set: &str,
        binds: &[&str],
    ) -> Result<Option<Value>, ToolError> {
        if !is_uuid(id) {
            return Ok(None);
        }
        let n = binds.len();
        let sql = format!(
            "UPDATE profiles SET {set}, updated_at = now() WHERE id = ${}::uuid AND user_id = ${}::uuid RETURNING {ROW}",
            n + 1,
            n + 2
        );
        let mut q = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for b in binds {
            q = q.bind(*b);
        }
        let row = q
            .bind(id)
            .bind(user)
            .fetch_optional(&self.db)
            .await
            .map_err(|e| db_failure(&e))?;
        row.as_deref().map(parse).transpose()
    }

    async fn set_facts(&self, user: &str, id: &str, facts: Vec<Value>) -> Result<Value, ToolError> {
        let facts = Value::Array(facts).to_string();
        Ok(
            match self
                .update(user, id, "facts = $1::jsonb", &[&facts])
                .await?
            {
                Some(p) => json!({ "updated": true, "profile": format_profile(&p) }),
                None => json!({ "error": NOT_FOUND }),
            },
        )
    }

    /// `resolveAttendeeLinks`: bind the name's ghost edges in the user's
    /// personal scope to the new profile.
    async fn resolve_attendee_links(
        &self,
        user: &str,
        profile_id: &str,
        name: &str,
    ) -> Result<u64, sqlx::Error> {
        let slug = octipus_rag::slugify(name);
        if slug.is_empty() {
            return Ok(0);
        }
        let done = sqlx::query(
            "UPDATE knowledge_links SET to_type = 'profile', to_id = $1::uuid,
                confidence = CASE WHEN origin = 'wikilink' THEN NULL ELSE confidence END,
                updated_at = now()
             WHERE user_id = $2::uuid
               AND (workspace_id IS NULL OR EXISTS (SELECT 1 FROM workspaces pw WHERE pw.id = workspace_id AND pw.kind = 'personal'))
               AND to_ref = $3
               AND (to_id IS NULL OR (confidence IS NOT NULL AND origin = 'wikilink'))
               AND link_type <> 'tagged'",
        )
        .bind(profile_id)
        .bind(user)
        .bind(slug)
        .execute(&self.db)
        .await?;
        Ok(done.rows_affected())
    }

    #[allow(clippy::too_many_lines)] // one arm per handler, as Node's registerTools
    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let arg = |k: &str| args.get(k).map(js_string).unwrap_or_default();
        match name {
            "list_profiles" => {
                let user = require_user(ctx)?;
                let list = self
                    .rows("user_id = $1::uuid ORDER BY updated_at DESC", &[user])
                    .await?;
                if list.is_empty() {
                    return Ok(
                        json!({ "profiles": [], "message": "No profiles found. Use create_profile to add people you know." }),
                    );
                }
                let profiles: Vec<Value> = list
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p["id"], "name": p["name"], "relationship": p["relationship"],
                            "category": p["category"], "isUserProfile": p["isUserProfile"],
                            "factCount": facts(p).len(), "updatedAt": p["updatedAt"],
                        })
                    })
                    .collect();
                Ok(json!({ "profiles": profiles }))
            }
            "get_profile" => {
                let user = require_user(ctx)?;
                if let Some(id) = truthy_text(args, "id") {
                    return Ok(match self.find(user, &id).await? {
                        Some(p) => format_profile(&p),
                        None => json!({ "error": NOT_FOUND }),
                    });
                }
                if let Some(name) = truthy_text(args, "name") {
                    let pattern = format!("%{name}%");
                    let matches = self
                        .rows("user_id = $1::uuid AND name ILIKE $2", &[user, &pattern])
                        .await?;
                    return Ok(match matches.as_slice() {
                        [] => json!({ "error": format!("No profile found matching \"{name}\".") }),
                        [one] => format_profile(one),
                        many => json!({
                            "message": format!("Found {} profiles matching \"{name}\". Be more specific or use the ID.", many.len()),
                            "profiles": many.iter().map(|p| json!({ "id": p["id"], "name": p["name"], "relationship": p["relationship"] })).collect::<Vec<_>>(),
                        }),
                    });
                }
                Ok(json!({ "error": "Provide either id or name." }))
            }
            "create_profile" => {
                let user = require_user(ctx)?;
                // ponytail: a truthy non-boolean counts as true; Node hands it to Postgres' boolean parser.
                let is_user = truthy(args.get("is_user_profile"));
                if is_user {
                    let existing = self
                        .rows(
                            "user_id = $1::uuid AND is_user_profile = true LIMIT 1",
                            &[user],
                        )
                        .await?;
                    if let Some(e) = existing.first() {
                        return Ok(json!({ "error": format!(
                            "User profile already exists: \"{}\" (ID: {}). Use update_profile instead.",
                            e["name"].as_str().unwrap_or_default(),
                            e["id"].as_str().unwrap_or_default()
                        ) }));
                    }
                }
                let relationship = truthy_text(args, "relationship")
                    .or_else(|| is_user.then(|| "self".to_owned()));
                let category = truthy_text(args, "category").unwrap_or_else(|| "person".into());
                let row: String = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "INSERT INTO profiles (name, relationship, category, user_id, is_user_profile)
                     VALUES ($1, $2, $3, $4::uuid, $5) RETURNING {ROW}"
                )))
                .bind(arg("name"))
                .bind(relationship)
                .bind(category)
                .bind(user)
                .bind(is_user)
                .fetch_one(&self.db)
                .await
                .map_err(|e| db_failure(&e))?;
                let profile = parse(&row)?;
                let id = profile["id"].as_str().unwrap_or_default();
                let name = profile["name"].as_str().unwrap_or_default();
                // The profile is real either way: a failed backfill is a log line.
                let linked = self
                    .resolve_attendee_links(user, id, name)
                    .await
                    .unwrap_or_else(|e| {
                        tracing::warn!(error = %e, user, profile = id, "profiles: could not bind past meeting links for the new profile");
                        0
                    });
                let mut out = json!({ "created": true, "profile": format_profile(&profile) });
                if linked > 0 {
                    out["linkedMeetings"] = json!(linked);
                }
                Ok(out)
            }
            "update_profile" => {
                let mut set = Vec::new();
                let mut binds = Vec::new();
                for (key, column) in [
                    ("name", "name"),
                    ("relationship", "relationship"),
                    ("category", "category"),
                ] {
                    if let Some(v) = truthy_text(args, key) {
                        binds.push(v);
                        set.push(format!("{column} = ${}", binds.len()));
                    }
                }
                if set.is_empty() {
                    return Ok(
                        json!({ "error": "No fields to update. Provide name, relationship, or category." }),
                    );
                }
                let user = require_user(ctx)?;
                let binds: Vec<&str> = binds.iter().map(String::as_str).collect();
                Ok(
                    match self
                        .update(user, &arg("id"), &set.join(", "), &binds)
                        .await?
                    {
                        Some(p) => json!({ "updated": true, "profile": format_profile(&p) }),
                        None => json!({ "error": NOT_FOUND }),
                    },
                )
            }
            "add_fact" => {
                let user = require_user(ctx)?;
                let id = arg("id");
                let Some(profile) = self.find(user, &id).await? else {
                    return Ok(json!({ "error": NOT_FOUND }));
                };
                let key = &args["key"];
                let source = if truthy(args.get("source")) {
                    args["source"].clone()
                } else {
                    json!("user told us")
                };
                let learned_at = chrono::Utc::now()
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string();
                // Replace a fact of the same key, else append.
                let mut list: Vec<Value> = facts(&profile)
                    .iter()
                    .filter(|f| f.get("key") != Some(key))
                    .cloned()
                    .collect();
                list.push(json!({ "key": key, "value": args["value"], "source": source, "learnedAt": learned_at }));
                self.set_facts(user, &id, list).await
            }
            "remove_fact" => {
                let user = require_user(ctx)?;
                let id = arg("id");
                let Some(profile) = self.find(user, &id).await? else {
                    return Ok(json!({ "error": NOT_FOUND }));
                };
                let key = &args["key"];
                let list = facts(&profile)
                    .iter()
                    .filter(|f| f.get("key") != Some(key))
                    .cloned()
                    .collect();
                self.set_facts(user, &id, list).await
            }
            "delete_profile" => {
                let user = require_user(ctx)?;
                let id = arg("id");
                let deleted = is_uuid(&id)
                    && sqlx::query(
                        "DELETE FROM profiles WHERE id = $1::uuid AND user_id = $2::uuid",
                    )
                    .bind(&id)
                    .bind(user)
                    .execute(&self.db)
                    .await
                    .map_err(|e| db_failure(&e))?
                    .rows_affected()
                        > 0;
                Ok(if deleted {
                    json!({ "deleted": true, "message": "Profile deleted." })
                } else {
                    json!({ "error": NOT_FOUND })
                })
            }
            "search_profiles" => {
                let user = require_user(ctx)?;
                let pattern = format!("%{}%", arg("query"));
                let found = self
                    .rows(
                        "user_id = $1::uuid AND (name ILIKE $2 OR relationship ILIKE $2 OR category ILIKE $2 OR facts::text ILIKE $2) ORDER BY updated_at DESC",
                        &[user, &pattern],
                    )
                    .await?;
                if found.is_empty() {
                    return Ok(
                        json!({ "profiles": [], "message": "No profiles found matching the query." }),
                    );
                }
                let profiles: Vec<Value> = found
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p["id"], "name": p["name"], "relationship": p["relationship"],
                            "category": p["category"],
                            "facts": facts(p).iter().map(|f| pick(f, &["key", "value"])).collect::<Vec<_>>(),
                        })
                    })
                    .collect();
                Ok(json!({ "profiles": profiles }))
            }
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}

impl ToolGroup for Profiles {
    fn id(&self) -> &'static str {
        ID
    }

    fn handlers(&self) -> &[Handler] {
        &self.handlers
    }

    fn permissions(&self) -> &[Permission] {
        PERMISSIONS
    }

    fn run(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        tokio::runtime::Handle::try_current()
            .map_err(|e| ToolError::Failed(e.to_string()))?
            .block_on(self.run_async(name, args, ctx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_check_is_node_user_id_re() {
        assert!(is_uuid("11111111-1111-4111-8111-11111111111A"));
        assert!(!is_uuid("11111111111141118111111111111111"));
        assert!(!is_uuid("e975a9be"));
        assert!(!is_uuid("11111111-1111-4111-8111-11111111111g"));
    }

    #[test]
    fn format_profile_keeps_only_stored_fact_keys() {
        let p = json!({ "id": "i", "name": "n", "relationship": null, "category": "person",
            "isUserProfile": false, "facts": [{ "key": "k", "value": "v" }], "createdAt": "c", "updatedAt": "u" });
        assert_eq!(
            format_profile(&p)["facts"],
            json!([{ "key": "k", "value": "v" }])
        );
        assert_eq!(facts(&json!({ "facts": null })).len(), 0);
    }

    #[test]
    fn uuid_rejects_boundary_lengths_whitespace_and_unicode() {
        let valid = "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA";
        assert!(is_uuid(valid));
        for invalid in [
            String::new(),
            valid[..35].to_owned(),
            format!("{valid}0"),
            format!(" {valid}"),
            format!("{valid}\n"),
            valid.replacen('-', "a", 1),
            valid.replacen('A', "é", 1),
        ] {
            assert!(!is_uuid(&invalid), "accepted {invalid:?}");
        }
    }

    #[test]
    fn fact_projection_preserves_nulls_and_drops_internal_fields() {
        let profile = json!({ "facts": [{ "key": "city", "value": null,
            "source": null, "learnedAt": "2020-01-01T00:00:00.000Z", "internal": "hidden" }] });
        assert_eq!(
            format_profile(&profile)["facts"],
            json!([{
                "key": "city", "value": null, "source": null,
                "learnedAt": "2020-01-01T00:00:00.000Z"
            }])
        );
        for value in [
            Value::Null,
            json!({}),
            json!({ "facts": {} }),
            json!({ "facts": "invalid" }),
        ] {
            assert_eq!(format_profile(&value)["facts"], json!([]));
        }
    }
}
