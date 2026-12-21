//! `visual`'s completion (`getLiteLLMClient().complete`): an OpenAI-style
//! chat completion through the `LiteLLM` proxy.

use octipus_models::vision::VisionHost;
use octipus_tools::visual::VisualHost;
use serde_json::{Value, json};

use crate::install_host::InstallHost;

impl VisualHost for InstallHost {
    async fn complete(
        &self,
        model: &str,
        messages: Value,
        temperature: f64,
    ) -> Result<Option<String>, String> {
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
            .json(&json!({ "model": model, "messages": messages, "temperature": temperature }))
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
