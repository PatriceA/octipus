//! `octipus-mcp practice-server --data <file>`: a small MCP server to try the
//! connections of a shared project with (docs/PROJECT-CONNECTIONS.md). It
//! keeps invented entries about plants in one JSON file, so nothing real can
//! be read or changed. Every call that arrives is a line of `<file>.log`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};

use crate::tools::{error, pretty, text};

/// What an entry holds next to its `id`.
const FIELDS: [&str; 4] = ["plant", "place", "last_watered", "note"];

/// Changes an entry and then never answers, to show an unclear change.
const SLOW: &str = "slow_update";

pub struct Practice {
    file: PathBuf,
    /// One change of the file at a time.
    changing: Mutex<()>,
}

fn samples() -> Value {
    json!([
        {"id": "1", "plant": "Monstera", "place": "Living room", "last_watered": "2026-12-20", "note": "New leaf in November"},
        {"id": "2", "plant": "Basil", "place": "Kitchen", "last_watered": "2026-12-26", "note": "Needs water every day"},
        {"id": "3", "plant": "Cactus", "place": "Office", "last_watered": "2026-11-30", "note": "Almost no water in winter"},
    ])
}

impl Practice {
    /// Opens `file`; one that does not exist starts with three plants.
    pub fn open(file: &Path) -> Result<Self, String> {
        let server = Self {
            file: file.to_owned(),
            changing: Mutex::default(),
        };
        if !file.exists() {
            server.write(&samples())?;
        }
        server.entries()?;
        Ok(server)
    }

    fn entries(&self) -> Result<Vec<Value>, String> {
        let shown = self.file.display();
        let raw = std::fs::read_to_string(&self.file).map_err(|e| format!("{shown}: {e}"))?;
        match serde_json::from_str(&raw) {
            Ok(Value::Array(entries)) => Ok(entries),
            Ok(_) => Err(format!("{shown} is not a list of entries")),
            Err(e) => Err(format!("{shown}: {e}")),
        }
    }

    /// Replaces the file in one step.
    fn write(&self, entries: &Value) -> Result<(), String> {
        let mut new = self.file.clone().into_os_string();
        new.push(".new");
        std::fs::write(&new, pretty(entries))
            .and_then(|()| std::fs::rename(&new, &self.file))
            .map_err(|e| format!("{}: {e}", self.file.display()))
    }

    /// Notes a call in `<file>.log`, to compare with what Octipus says it sent.
    fn log(&self, tool: &str, args: &JsonObject) -> Result<(), String> {
        use std::io::Write as _;
        let mut path = self.file.clone().into_os_string();
        path.push(".log");
        let line = format!("{}\n", json!({ "tool": tool, "arguments": args }));
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut log| log.write_all(line.as_bytes()))
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// The answer of a tool; `None` for a name that is none.
    fn call(&self, tool: &str, args: &JsonObject) -> Option<Result<Value, String>> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        Some(match tool {
            "list_entries" => self.entries().map(Value::Array),
            "get_entry" => self.with(args, |entries, at| Ok(entries[at].clone())),
            "create_entry" => self.create(args),
            "update_entry" | SLOW => self.with(args, |entries, at| {
                let fields = fields(args)?;
                if let Some(entry) = entries[at].as_object_mut() {
                    entry.extend(fields);
                }
                Ok(entries[at].clone())
            }),
            "delete_entry" => self.with(args, |entries, at| {
                Ok(json!({ "deleted": entries.remove(at) }))
            }),
            _ => return None,
        })
    }

    /// Runs `act` on the entry `args.id` names and stores what it changed.
    fn with(
        &self,
        args: &JsonObject,
        act: impl FnOnce(&mut Vec<Value>, usize) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .ok_or("id is missing")?;
        let before = self.entries()?;
        let at = before
            .iter()
            .position(|e| e["id"] == id)
            .ok_or_else(|| format!("There is no entry with the id {id}"))?;
        let mut entries = before.clone();
        let answer = act(&mut entries, at)?;
        if entries != before {
            self.write(&Value::Array(entries))?;
        }
        Ok(answer)
    }

    fn create(&self, args: &JsonObject) -> Result<Value, String> {
        let mut entries = self.entries()?;
        let highest = entries
            .iter()
            .filter_map(|e| e["id"].as_str()?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let mut entry = Map::from_iter([("id".to_owned(), json!((highest + 1).to_string()))]);
        entry.extend(fields(args)?);
        if !entry.contains_key("plant") {
            return Err("plant is missing".into());
        }
        entries.push(Value::Object(entry.clone()));
        self.write(&Value::Array(entries))?;
        Ok(Value::Object(entry))
    }
}

/// The fields of an entry that `args` sets.
fn fields(args: &JsonObject) -> Result<Map<String, Value>, String> {
    let set: Map<String, Value> = args
        .iter()
        .filter(|(k, _)| FIELDS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    match set.iter().find(|(_, v)| !v.is_string()) {
        Some((k, _)) => Err(format!("{k} must be a text")),
        None => Ok(set),
    }
}

fn tools() -> Vec<Tool> {
    let tool = |name: &'static str, description: &'static str, args: &[&str], required: &[&str]| {
        let properties: Map<String, Value> = args
            .iter()
            .map(|a| ((*a).to_owned(), json!({ "type": "string" })))
            .collect();
        let schema = Map::from_iter([
            ("type".to_owned(), json!("object")),
            ("properties".to_owned(), Value::Object(properties)),
            ("required".to_owned(), json!(required)),
        ]);
        let reads = matches!(name, "list_entries" | "get_entry");
        Tool::new(name, description, schema)
            .with_annotations(ToolAnnotations::new().read_only(reads))
    };
    let [plant, place, watered, note] = FIELDS;
    vec![
        tool("list_entries", "List all plants.", &[], &[]),
        tool("get_entry", "Read one plant by its id.", &["id"], &["id"]),
        tool(
            "create_entry",
            "Add a plant.",
            &[plant, place, watered, note],
            &["plant"],
        ),
        tool(
            "update_entry",
            "Change some fields of a plant.",
            &["id", plant, place, watered, note],
            &["id"],
        ),
        tool(
            SLOW,
            "Change some fields of a plant, but never answer. Only to try what happens then.",
            &["id", plant, place, watered, note],
            &["id"],
        ),
        tool("delete_entry", "Remove a plant.", &["id"], &["id"]),
    ]
}

impl ServerHandler for Practice {
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build());
        info.server_info =
            Implementation::new("octipus-practice-server", env!("CARGO_PKG_VERSION"));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let answer = match self.log(&request.name, &args) {
            Ok(()) => self.call(&request.name, &args),
            Err(message) => Some(Err(message)),
        };
        let result: CallToolResult = match answer {
            // Until the request is cancelled or the server ends.
            Some(Ok(_)) if request.name == SLOW => std::future::pending().await,
            Some(Ok(value)) => text(pretty(&value)),
            Some(Err(message)) => error(message),
            None => {
                return Err(ErrorData::invalid_params(
                    format!("Unknown tool: {}", request.name),
                    None,
                ));
            }
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &Value) -> JsonObject {
        v.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn entries_are_read_and_changed_in_the_file() {
        let dir = std::env::temp_dir().join(format!("octipus-practice-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("plants.json");
        let server = Practice::open(&file).unwrap();
        let call = |tool: &str, v: Value| server.call(tool, &args(&v)).unwrap();
        assert_eq!(call("list_entries", json!({})).unwrap(), samples());
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert_eq!(
            call("get_entry", json!({"id": "2"})).unwrap()["plant"],
            "Basil"
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before,
            "reading writes nothing"
        );
        assert_eq!(
            call("create_entry", json!({"plant": "Fern"})).unwrap()["id"],
            "4"
        );
        call("update_entry", json!({"id": "4", "place": "Hall"})).unwrap();
        call("delete_entry", json!({"id": "1"})).unwrap();
        for (tool, v) in [
            ("get_entry", json!({"id": "1"})),
            ("get_entry", json!({})),
            ("create_entry", json!({"place": "Hall"})),
            ("update_entry", json!({"id": "4", "note": 3})),
        ] {
            call(tool, v).unwrap_err();
        }
        // Another start goes on with the same file.
        let again = Practice::open(&file).unwrap().entries().unwrap();
        assert_eq!(again.len(), 3);
        assert_eq!(
            again[2],
            json!({"id": "4", "plant": "Fern", "place": "Hall"})
        );
        assert!(server.call("nothing", &args(&json!({}))).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_reading_tools_say_so() {
        let reading: Vec<_> = tools()
            .into_iter()
            .filter(|t| {
                t.annotations
                    .as_ref()
                    .is_some_and(|a| a.read_only_hint == Some(true))
            })
            .map(|t| t.name.into_owned())
            .collect();
        assert_eq!(reading, ["list_entries", "get_entry"]);
    }
}
