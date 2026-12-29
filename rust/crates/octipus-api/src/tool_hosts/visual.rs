//! `visual`'s completion (`getLiteLLMClient().complete`): an OpenAI-style
//! chat completion through the `LiteLLM` proxy.

use octipus_models::content::Content;
use octipus_models::image_lane::ModelRow;
use octipus_models::vision::VisionHost;
use octipus_tools::ToolContext;
use octipus_tools::visual::VisualHost;
use serde_json::{Value, json};

use crate::install_host::InstallHost;

impl VisualHost for InstallHost {
    async fn complete(
        &self,
        row: &ModelRow,
        ctx: &ToolContext,
        messages: Value,
        temperature: f64,
    ) -> Result<Option<String>, String> {
        self.may_leave_via_proxy(row, &Content::of_session(&ctx.session_id))
            .await?;
        let proxy = self.litellm();
        let key = proxy
            .api_key
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| "sk-litellm".into());
        let res = reqwest::Client::builder()
            .timeout(proxy.timeout)
            .build()
            .map_err(|e| e.to_string())?
            .post(format!(
                "{}/chat/completions",
                proxy.url.trim_end_matches('/')
            ))
            .bearer_auth(key)
            .json(
                &json!({ "model": row.model_id, "messages": messages, "temperature": temperature }),
            )
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = res.status();
        let body: Value = res.json().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            let message = body["error"]["message"]
                .as_str()
                .unwrap_or("request failed");
            return Err(format!("HTTP {}: {message}", status.as_u16()));
        }
        Ok(body["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_owned))
    }
}
