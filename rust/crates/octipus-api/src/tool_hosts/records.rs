//! The `records` tool group (src/tools/records/index.ts): record types and
//! records through the caller's content scope, each function running the
//! `/api/record-types` or `/api/records` handler as the agent's user so the
//! field validation (`problems`) and scope rules are the routes'. The agent
//! path adds its provenance (`source = 'agent'`) and `externalKey`
//! de-duplication (`createOnce`). Form links are not offered: publishing a
//! form to people outside is the user's call.

use std::sync::Arc;

use axum::Extension;
use axum::extract::{RawQuery, State};
use octipus_tools::permissions::{Level, Permission};
use octipus_tools::session_level::SessionLevels;
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup};
use serde_json::{Map, Value, json};

use super::route::{Front, block, json_body, label, query, schema, str_arg, string_of, value};
use crate::routes::records::{self, NodePath};

const ID: &str = "records";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "read",
        description: "List record types and read records",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "write",
        description: "Define record types and create or change records",
        default_level: Level::Ask,
        dangerous: false,
    },
];

pub(crate) struct Records {
    front: Front,
    levels: Arc<SessionLevels>,
    handlers: Vec<Handler>,
}

impl Records {
    pub(crate) fn new(front: Front, levels: Arc<SessionLevels>) -> Self {
        Self {
            front,
            levels,
            handlers: handlers(),
        }
    }
}

fn handlers() -> Vec<Handler> {
    let h = |name, description, parameters, permission_action| Handler {
        name,
        description,
        parameters,
        permission_action,
    };
    vec![
        h(
            "list_record_types",
            "List the record types defined here, each with its key and fields. Read this before creating a record.",
            schema(&json!({}), &[]),
            "read",
        ),
        h(
            "define_record_type",
            "Define a record type, or change the one with this key. fields is a list of { key, label, type, required?, options?, help? }; type is one of text, textarea, number, money, date, boolean, select, email, phone, url; a select needs options. Keys are lower-case letters, digits and _. Changing a type keeps existing records' data.",
            schema(
                &json!({
                    "key": { "type": "string", "description": "Machine key, e.g. \"invoice\"" },
                    "name": { "type": "string", "description": "Display name, e.g. \"Invoice\"" },
                    "description": { "type": "string", "description": "What records of this type are" },
                    "fields": { "type": "array", "description": "The fields", "items": { "type": "object" } },
                    "titleField": { "type": "string", "description": "Key of the text field a record is titled by; empty string clears it" },
                }),
                &["key", "name", "fields"],
            ),
            "write",
        ),
        h(
            "list_records",
            "List records of a type (by key or id), newest first, optionally matching a text in the title.",
            schema(
                &json!({
                    "type": { "type": "string", "description": "Type key or id" },
                    "query": { "type": "string", "description": "Text to match in the title" },
                    "limit": { "type": "number", "description": "Max records (default 50)" },
                }),
                &["type"],
            ),
            "read",
        ),
        h(
            "get_record",
            "Read one record with its data and the cases it is linked to.",
            schema(
                &json!({ "id": { "type": "string", "description": "Record id" } }),
                &["id"],
            ),
            "read",
        ),
        h(
            "create_record",
            "Create a record of a type. data maps field keys to values: text as strings, number/money as numbers, date as YYYY-MM-DD, boolean as true/false, select as one of its options. With externalKey (its id in the source system), an existing record for that key is returned instead.",
            schema(
                &json!({
                    "type": { "type": "string", "description": "Type key or id" },
                    "data": { "type": "object", "description": "Field values by key" },
                    "externalKey": { "type": "string", "description": "Id of the record in its source system" },
                }),
                &["type", "data"],
            ),
            "write",
        ),
        h(
            "update_record",
            "Change some fields of a record. Fields not in data keep their value; null clears one.",
            schema(
                &json!({
                    "id": { "type": "string", "description": "Record id" },
                    "data": { "type": "object", "description": "Field values to change, by key" },
                }),
                &["id", "data"],
            ),
            "write",
        ),
    ]
}

fn pick(row: &Value, keys: &[&str]) -> Map<String, Value> {
    keys.iter()
        .map(|k| ((*k).to_owned(), row.get(*k).cloned().unwrap_or(Value::Null)))
        .collect()
}

impl Records {
    fn type_summary(&self, t: &Value) -> Value {
        let mut m = pick(
            t,
            &["id", "key", "name", "description", "fields", "titleField"],
        );
        // `visibleProtectionLevel`: the level without raising the session's.
        m.insert(
            "defaultProtectionLevel".into(),
            json!(
                self.levels
                    .read_level("", t["defaultProtectionLevel"].as_i64())
            ),
        );
        Value::Object(m)
    }

    fn record_summary(&self, r: &Value, ctx: &ToolContext) -> Value {
        let mut m = pick(
            r,
            &["id", "typeId", "title", "data", "source", "externalKey"],
        );
        m.insert(
            "protectionLevel".into(),
            json!(
                self.levels
                    .read_level(&ctx.session_id, r["protectionLevel"].as_i64())
            ),
        );
        m.extend(pick(r, &["updatedAt"]));
        Value::Object(m)
    }

    async fn record_type(
        &self,
        p: &crate::pipeline::Principal,
        key: &str,
    ) -> Result<Value, ToolError> {
        value(
            records::get_type(
                State(Arc::clone(&self.front.state)),
                Extension(p.clone()),
                NodePath(vec![key.to_owned()]),
            )
            .await,
        )
    }

    #[allow(clippy::too_many_lines, clippy::many_single_char_names)] // one arm per handler
    async fn run_async(
        &self,
        name: &str,
        args: &Map<String, Value>,
        ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        let p = self.front.principal(ctx).await?;
        let st = || State(Arc::clone(&self.front.state));
        let me = || Extension(p.clone());
        let arg = |k: &str| args.get(k).map_or_else(String::new, string_of);
        match name {
            "list_record_types" => {
                let rows = value(records::list_types(st(), me()).await)?;
                Ok(match rows {
                    Value::Array(rows) => {
                        json!({ "types": rows.iter().map(|t| self.type_summary(t)).collect::<Vec<_>>() })
                    }
                    err => err,
                })
            }
            "define_record_type" => {
                let key = str_arg(args, "key")
                    .map(octipus_models::js::trim)
                    .unwrap_or_default();
                let mut b = Map::new();
                b.insert("key".into(), key.into());
                b.insert(
                    "name".into(),
                    str_arg(args, "name").unwrap_or_default().into(),
                );
                if let Some(d) = str_arg(args, "description") {
                    b.insert(
                        "description".into(),
                        d.chars().take(2000).collect::<String>().into(),
                    );
                }
                b.insert(
                    "fields".into(),
                    args.get("fields").cloned().unwrap_or(Value::Null),
                );
                let existing = if key.is_empty() {
                    Value::Null
                } else {
                    self.record_type(&p, key).await?
                };
                let exists = existing.get("id").is_some();
                if let Some(t) = args.get("titleField") {
                    // `normalizeLabel(…, 50)`: null clears on an update; a create has nothing to clear.
                    match label(Some(t), 50) {
                        Some(l) => {
                            b.insert("titleField".into(), l.into());
                        }
                        None if exists => {
                            b.insert("titleField".into(), Value::Null);
                        }
                        None => {}
                    }
                }
                let (h, bytes) = json_body(b);
                let r = if exists {
                    let id = existing["id"].as_str().unwrap_or_default().to_owned();
                    value(records::update_type(st(), me(), NodePath(vec![id]), h, bytes).await)?
                } else {
                    value(records::create_type(st(), me(), h, bytes).await)?
                };
                if r.get("error").is_some() {
                    return Ok(r);
                }
                Ok(
                    json!({ (if exists { "updated" } else { "created" }): true, "type": self.type_summary(&r) }),
                )
            }
            "list_records" => {
                let t = self.record_type(&p, &arg("type")).await?;
                if t.get("id").is_none() {
                    return Ok(
                        json!({ "error": format!("Record type not found: {}", arg("type")) }),
                    );
                }
                let n = args
                    .get("limit")
                    .and_then(Value::as_f64)
                    .filter(|n| *n != 0.0 && n.is_finite())
                    .unwrap_or(50.0);
                #[allow(clippy::cast_possible_truncation)]
                let n = (n.trunc() as i64).clamp(1, 200);
                let mut q = vec![
                    ("type", t["id"].as_str().unwrap_or_default().to_owned()),
                    ("limit", n.to_string()),
                ];
                if let Some(s) = str_arg(args, "query") {
                    q.push(("q", s.to_owned()));
                }
                let rows = value(records::list_records(st(), me(), RawQuery(query(&q))).await)?;
                Ok(match rows {
                    Value::Array(rows) => {
                        json!({ "type": t["key"], "records": rows.iter().map(|r| self.record_summary(r, ctx)).collect::<Vec<_>>() })
                    }
                    err => err,
                })
            }
            "get_record" => {
                let r = value(records::get_record(st(), me(), NodePath(vec![arg("id")])).await)?;
                if r.get("error").is_some() {
                    return Ok(r);
                }
                let mut rec = self.record_summary(&r, ctx);
                let cases: Vec<Value> = r["cases"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        self.levels.read_level(&ctx.session_id, c["protectionLevel"].as_i64());
                        json!({ "id": c["id"], "title": c["title"], "status": c["status"], "role": c["role"] })
                    })
                    .collect();
                rec["cases"] = cases.into();
                Ok(json!({ "record": rec }))
            }
            "create_record" => {
                let ty = arg("type");
                let key = label(args.get("externalKey"), 300);
                if let Some(key) = &key
                    && let Some(found) = self.front.by_key("records", &p, key).await?
                {
                    let r = value(records::get_record(st(), me(), NodePath(vec![found])).await)?;
                    return Ok(if r.get("error").is_some() {
                        r
                    } else {
                        json!({ "created": false, "record": self.record_summary(&r, ctx) })
                    });
                }
                let mut b = Map::new();
                b.insert("type".into(), ty.into());
                b.insert(
                    "data".into(),
                    args.get("data").cloned().unwrap_or(Value::Null),
                );
                let (h, bytes) = json_body(b);
                let r = value(records::create_record(st(), me(), h, bytes).await)?;
                if r.get("error").is_some() {
                    return Ok(r);
                }
                self.front
                    .stamp(
                        "records",
                        r["id"].as_str().unwrap_or_default(),
                        key.as_deref(),
                        Some(&ctx.session_id),
                    )
                    .await?;
                let mut r = r;
                r["source"] = "agent".into();
                r["externalKey"] = key.map_or(Value::Null, Value::from);
                Ok(json!({ "created": true, "record": self.record_summary(&r, ctx) }))
            }
            "update_record" => {
                let mut b = Map::new();
                b.insert(
                    "data".into(),
                    args.get("data").cloned().unwrap_or(Value::Null),
                );
                let (h, bytes) = json_body(b);
                let r = value(
                    records::update_record(st(), me(), NodePath(vec![arg("id")]), h, bytes).await,
                )?;
                Ok(if r.get("error").is_some() {
                    r
                } else {
                    json!({ "updated": true, "record": self.record_summary(&r, ctx) })
                })
            }
            _ => Ok(json!({ "error": format!("Tool 'records__{name}' not found") })),
        }
    }
}

impl ToolGroup for Records {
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
        block(self.run_async(name, args, ctx))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declares_node_names() {
        let names: Vec<_> = handlers().iter().map(|h| h.name).collect();
        assert_eq!(
            names,
            [
                "list_record_types",
                "define_record_type",
                "list_records",
                "get_record",
                "create_record",
                "update_record"
            ]
        );
    }
}
