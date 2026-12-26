//! MCP Apps (SEP-1865, `io.modelcontextprotocol/ui`): a tool can name a
//! `ui://` page that shows its result. A call of such a tool is kept on the
//! turn's answer, and the web app asks for the page when it shows it.

use std::sync::Arc;

use base64::Engine as _;
use serde_json::{Value, json};

use super::{Bridge, lock};
use crate::{ToolContext, ToolError};

/// The extension this client declares.
pub const UI_EXTENSION: &str = "io.modelcontextprotocol/ui";
/// The only page type the extension has.
pub const UI_MIME: &str = "text/html;profile=mcp-app";
/// A call whose arguments and result are larger is shown without the result.
const MAX_CALL_BYTES: usize = 256 * 1024;
/// The largest page served.
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;

/// The page `tool` names, if any.
#[must_use]
pub fn ui_resource(tool: &Value) -> Option<&str> {
    let meta = &tool["_meta"];
    meta["ui"]["resourceUri"]
        .as_str()
        // The earlier, flat spelling.
        .or_else(|| meta["ui/resourceUri"].as_str())
        .filter(|uri| uri.starts_with("ui://"))
}

/// Whether the server's page may call `tool`.
#[must_use]
pub fn app_visible(tool: &Value) -> bool {
    tool["_meta"]["ui"]["visibility"]
        .as_array()
        .is_none_or(|v| v.iter().any(|who| who == "app"))
}

/// Whether the model may see `tool`: some are for the server's app only.
#[must_use]
pub fn model_visible(tool: &Value) -> bool {
    tool["_meta"]["ui"]["visibility"]
        .as_array()
        .is_none_or(|v| v.iter().any(|who| who == "model"))
}

impl Bridge {
    /// Refuse a page's call of a tool that is not for it, before anyone is
    /// asked to allow it.
    ///
    /// # Errors
    /// The server is not connected, or the tool is not one its app may call.
    pub(super) async fn check_app_tool(
        self: &std::sync::Arc<Self>,
        server_id: &str,
        tool: &str,
    ) -> Result<(), ToolError> {
        self.ensure_connected(server_id).await;
        let connection = self.connection(server_id).ok_or_else(|| {
            ToolError::NotExecuted(format!("MCP server not connected: {server_id}"))
        })?;
        if connection.app_may_call(tool) {
            Ok(())
        } else {
            Err(ToolError::NotExecuted(format!(
                "MCP tool '{tool}' on server '{server_id}' is not one its app may call."
            )))
        }
    }

    /// Keep a finished call of a tool with a page for the turn's answer.
    pub(super) fn record_app(
        &self,
        context: &ToolContext,
        server_id: &str,
        tool: &str,
        arguments: &Value,
        result: &Value,
    ) {
        let Some(connection) = self.connection(server_id) else {
            return;
        };
        let Some(uri) = lock(&connection.catalog)
            .tools
            .iter()
            .find(|t| t["name"] == tool)
            .and_then(|t| ui_resource(t).map(str::to_owned))
        else {
            return;
        };
        let size = arguments.to_string().len() + result.to_string().len();
        let mut app = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "serverId": server_id,
            "tool": tool,
            "resourceUri": uri,
            "agentId": context.agent_id,
        });
        if size <= MAX_CALL_BYTES {
            app["input"] = arguments.clone();
            app["result"] = result.clone();
        }
        octipus_agent::turn_media::add_turn_app(context.run_id.as_deref(), app);
    }

    /// The HTML of the page `uri` of `server_id`.
    ///
    /// # Errors
    /// The server not connected, hidden or not the caller's, or a resource
    /// that is not an MCP App page.
    pub async fn app_page(
        self: &Arc<Self>,
        server_id: &str,
        uri: &str,
        context: &ToolContext,
    ) -> Result<String, ToolError> {
        let failed = |m: &str| ToolError::Failed(m.to_owned());
        if !uri.starts_with("ui://") {
            return Err(failed("Not an app page"));
        }
        self.when_initially_connected().await;
        let connection = self.resource_connection(server_id, context).await?;
        let result = connection
            .request("resources/read", Some(json!({ "uri": uri })))
            .await
            .map_err(ToolError::Failed)?;
        let entry = result["contents"]
            .as_array()
            .and_then(|c| c.iter().find(|c| c["uri"] == uri))
            .ok_or_else(|| failed("The server did not return the app page"))?;
        if entry["mimeType"] != UI_MIME {
            return Err(failed("The resource is not an MCP App page"));
        }
        let page = match (entry["text"].as_str(), entry["blob"].as_str()) {
            (Some(text), _) => text.to_owned(),
            (None, Some(blob)) => base64::engine::general_purpose::STANDARD
                .decode(blob)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .ok_or_else(|| failed("The app page is not readable text"))?,
            (None, None) => return Err(failed("The app page is empty")),
        };
        if page.len() > MAX_PAGE_BYTES {
            return Err(failed("The app page is too large to show"));
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_name_their_page_and_who_sees_them() {
        let tool = json!({"_meta": {"ui": {"resourceUri": "ui://a/b"}}});
        assert_eq!(ui_resource(&tool), Some("ui://a/b"));
        assert!(model_visible(&tool));
        let flat = json!({"_meta": {"ui/resourceUri": "ui://a/c"}});
        assert_eq!(ui_resource(&flat), Some("ui://a/c"));
        // Only `ui://` pages; a plain tool has none.
        let web = json!({"_meta": {"ui": {"resourceUri": "https://a/b"}}});
        assert_eq!(ui_resource(&web), None);
        assert_eq!(ui_resource(&json!({"name": "x"})), None);
        assert!(!model_visible(
            &json!({"_meta": {"ui": {"visibility": ["app"]}}})
        ));
        assert!(model_visible(
            &json!({"_meta": {"ui": {"visibility": ["model"]}}})
        ));
    }
}
