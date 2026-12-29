//! What a chat model can take as input, ported from
//! `src/models/capability-detect.ts`: Ollama answers per model
//! (`POST /api/show` → `capabilities`); other providers are looked up in a
//! curated per-family table. Detection only ever turns a flag on.
//!
//! The registry's boot pass (`detectCapabilitiesForUndetectedRows`) is DB
//! bound and lives with the registry.

use std::sync::LazyLock;
use std::time::Duration;

use regex::{Regex, RegexBuilder};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DetectedInputs {
    pub image: Option<bool>,
    pub audio: Option<bool>,
    pub tools: Option<bool>,
}

/// A detection; every source Node knows today is authoritative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Detection {
    pub inputs: DetectedInputs,
    pub authoritative: bool,
}

// The patterns are Node's, compiled ASCII-only so `\d` and `\b` mean what they
// mean in a JavaScript regex without the `u` flag.
fn ascii(pattern: &str) -> Regex {
    // Constant patterns, covered by the tests below; a failure is a build bug.
    #[allow(clippy::expect_used)]
    RegexBuilder::new(pattern)
        .unicode(false)
        .build()
        .expect("constant capability pattern")
}

/// Ids that are not chat models (speech, search, embeddings, images, …).
static NOT_CHAT: LazyLock<Regex> = LazyLock::new(|| {
    ascii(
        r"(transcribe|-tts\b|tts-|realtime|-search|embed|whisper|moderation|dall-e|gpt-image|imagen|-image-preview|-image-generation|-live\b|native-audio|captioner)",
    )
});

const IMAGE: DetectedInputs = DetectedInputs {
    image: Some(true),
    audio: None,
    tools: None,
};
const AUDIO: DetectedInputs = DetectedInputs {
    image: None,
    audio: Some(true),
    tools: None,
};
const BOTH: DetectedInputs = DetectedInputs {
    image: Some(true),
    audio: Some(true),
    tools: None,
};

/// Gemini's family pattern has a negative lookahead in Node; the `regex` crate
/// has none, so it is checked after the match (the prefix match is unique).
const GEMINI: usize = 4;
const GEMINI_EXCLUDED_SUFFIX: &str = "-lite-preview-tts";

/// Node's `FAMILY_INPUTS`, in order; first match wins.
static FAMILY_INPUTS: LazyLock<Vec<(Regex, DetectedInputs)>> = LazyLock::new(|| {
    [
        (r"^gpt-4o(-mini)?-audio|^gpt-audio", AUDIO),
        (r"^voxtral-(mini|small)(-\d|-latest|$)", AUDIO),
        (r"^qwen[\d.]*-?omni", BOTH),
        (r"^gemma-?3n", BOTH),
        (r"^gemini-(1\.5|2\.0|2\.5|3)(\.\d)?-(pro|flash)", BOTH),
        (r"^(chatgpt-4o|gpt-4o(-mini)?(-\d|$|-latest)|gpt-4\.1|gpt-4-turbo(-\d|$)|gpt-5(\.\d)?(-mini|-nano)?(-\d|$|-chat|-latest)|o1(-\d|$)|o3(-\d|$|-pro)|o4-mini(-\d|$))", IMAGE),
        (r"^claude-(3-|3\.5-|3\.7-|sonnet-4|opus-4|haiku-4|sonnet-5|opus-5|haiku-5|fable)", IMAGE),
        (r"^(pixtral|mistral-medium-(3|250[5-9]|25[1-9]\d|2[6-9]\d\d|latest)|mistral-small-(3\.[12]|250[3-9]|25[1-9]\d|2[6-9]\d\d|latest)|magistral-(medium|small)-1\.2)", IMAGE),
        (r"(^|[-:])vl([-:.]|$)|qwen[\d.]*-?vl|^qwen3\.[5-9]", IMAGE),
        (r"^gemma-?3[:-]?(4b|12b|27b)|^gemma-?4", IMAGE),
        (r"^(llava|bakllava|minicpm-v|moondream|llama3\.2-vision|llama-?4|granite3\.2-vision|granite-vision)", IMAGE),
        (r"^(glm-4(\.\d+)?v|glm-5(\.\d+)?v|kimi-vl)", IMAGE),
        (r"^grok-(2-vision|4|5)", IMAGE),
        (r"^(deepseek-ocr|glm-ocr|olmocr|nanonets-ocr|dots\.ocr|mistral-ocr)", IMAGE),
    ]
    .into_iter()
    .map(|(p, inputs)| (ascii(p), inputs))
    .collect()
});

static PROVIDER_PREFIX: LazyLock<Regex> = LazyLock::new(|| ascii(r"^[a-z0-9-]+/"));

/// Node's `inferInputsFromFamily`: what the vendor documents for this model's
/// family (id without provider prefix, case-insensitive), or `None`.
#[must_use]
pub fn infer_inputs_from_family(model_id: &str) -> Option<DetectedInputs> {
    let lower = model_id.to_lowercase();
    let id = PROVIDER_PREFIX.replace(&lower, "");
    if NOT_CHAT.is_match(&id) {
        return None;
    }
    FAMILY_INPUTS
        .iter()
        .enumerate()
        .find_map(|(i, (re, inputs))| {
            let m = re.find(&id)?;
            (i != GEMINI || !id[m.end()..].starts_with(GEMINI_EXCLUDED_SUFFIX)).then_some(*inputs)
        })
}

/// Node's `detectOllamaInputs`: Ollama's own answer for one installed model,
/// `Ok(None)` for an Ollama too old to report capabilities.
///
/// # Errors
/// Transport failures, timeouts, non-2xx answers and unreadable bodies.
pub async fn detect_ollama_inputs(
    client: &reqwest::Client,
    endpoint: &str,
    model_id: &str,
    timeout: Duration,
) -> Result<Option<DetectedInputs>, String> {
    let trimmed = endpoint.trim_end_matches('/');
    let base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let res = client
        .post(format!("{base}/api/show"))
        .json(&json!({ "model": model_id }))
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!(
            "Ollama /api/show answered {} for {model_id}",
            res.status().as_u16()
        ));
    }
    let body: Value = res.json().await.map_err(|e| e.to_string())?;
    let Some(caps) = body.get("capabilities").and_then(Value::as_array) else {
        return Ok(None);
    };
    let caps: Vec<&str> = caps.iter().filter_map(Value::as_str).collect();
    Ok(Some(DetectedInputs {
        image: Some(caps.contains(&"vision")),
        audio: Some(caps.contains(&"audio")),
        tools: (!caps.is_empty()).then(|| caps.contains(&"tools")),
    }))
}

/// Node's `detectInputs`: Ollama is asked; other providers by family;
/// `openrouter`, `litellm` and `cli` answer for themselves elsewhere.
pub async fn detect_inputs(
    client: &reqwest::Client,
    provider: &str,
    model_id: &str,
    endpoint: Option<&str>,
    ollama_url: Option<&str>,
) -> Option<Detection> {
    if matches!(provider, "openrouter" | "litellm" | "cli" | "plugin") {
        return None;
    }
    let inputs = if provider == "ollama" {
        let endpoint = endpoint.filter(|e| !e.is_empty()).or(ollama_url)?;
        match detect_ollama_inputs(client, endpoint, model_id, Duration::from_secs(5)).await {
            Ok(inputs) => inputs?,
            Err(err) => {
                // Ollama down or the model not pulled: asked again next boot.
                tracing::debug!(%err, model = model_id, "Ollama capability probe failed; flags left as they are");
                return None;
            }
        }
    } else {
        infer_inputs_from_family(model_id)?
    };
    Some(Detection {
        inputs,
        authoritative: true,
    })
}

/// Node's `upgradeFlags`: the flags detection turns on, never off.
/// Returns `(supports_vision, supports_audio_input)` changes.
#[must_use]
pub fn upgrade_flags(
    supports_vision: bool,
    supports_audio_input: bool,
    detected: Option<DetectedInputs>,
) -> (Option<bool>, Option<bool>) {
    let Some(d) = detected else {
        return (None, None);
    };
    (
        (d.image == Some(true) && !supports_vision).then_some(true),
        (d.audio == Some(true) && !supports_audio_input).then_some(true),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_table() {
        assert_eq!(infer_inputs_from_family("openai/GPT-4o"), Some(IMAGE));
        assert_eq!(
            infer_inputs_from_family("gpt-4o-audio-preview"),
            Some(AUDIO)
        );
        assert_eq!(infer_inputs_from_family("gemini-2.5-flash"), Some(BOTH));
        assert_eq!(
            infer_inputs_from_family("gemini-2.5-flash-lite-preview-tts"),
            None
        );
        assert_eq!(infer_inputs_from_family("gpt-4o-mini-tts"), None);
        assert_eq!(infer_inputs_from_family("llama3.1:8b"), None);
    }

    #[test]
    fn flags_only_turn_on() {
        assert_eq!(upgrade_flags(false, true, Some(BOTH)), (Some(true), None));
        assert_eq!(upgrade_flags(false, false, None), (None, None));
    }
}
