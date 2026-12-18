//! The `inline-ui` tool group (src/tools/inline-ui/index.ts). Its `render`
//! action is the kill switch the root runner checks; `source` returns an
//! earlier `octi-ui` block of the conversation.
//!
//! `source` runs only when the turn offered interactive answers
//! (`context.root && metadata.inlineUiOffered`). No native turn sets
//! `inlineUiOffered` (the Rust root runner offers no `octi-ui` blocks), so
//! every call is refused as Node refuses one in a conversation without them.

use octipus_tools::permissions::{Level, Permission};
use octipus_tools::{Handler, ToolContext, ToolError, ToolGroup, parameter_schema};
use serde_json::{Map, Value, json};

const ID: &str = "inline-ui";

const PERMISSIONS: &[Permission] = &[
    Permission {
        action: "render",
        description: "Show interactive answers (sandboxed HTML/CSS/JS) in replies in the web app",
        default_level: Level::Allow,
        dangerous: false,
    },
    Permission {
        action: "read",
        description: "Read the source of an interactive answer in this conversation",
        default_level: Level::Allow,
        dangerous: false,
    },
];

pub(crate) struct InlineUi {
    handlers: Vec<Handler>,
}

impl InlineUi {
    pub(crate) fn new() -> Self {
        Self {
            handlers: vec![Handler {
                name: "source",
                description: "Return the source of an earlier interactive answer of this conversation (shown in replies as [[octi-ui:<id>|<title>]]), ready to edit and write again as a new ```octi-ui block: a view's JSON (kind \"view\") or an HTML block's markup (kind \"html\").",
                parameters: parameter_schema(&[(
                    "id",
                    "string",
                    "The id from the [[octi-ui:<id>|…]] marker",
                    true,
                    None,
                )]),
                permission_action: "read",
            }],
        }
    }
}

impl ToolGroup for InlineUi {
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
        _args: &Map<String, Value>,
        _ctx: &ToolContext,
    ) -> Result<Value, ToolError> {
        match name {
            // ponytail: `inlineUiOffered` is never set natively; port the
            // block read (`getInSession`, `viewToAuthored`) with the offer.
            "source" => Err(ToolError::NotExecuted(
                "Interactive answers are not available in this conversation.".into(),
            )),
            _ => Ok(json!({ "error": format!("Tool '{ID}__{name}' not found") })),
        }
    }
}
