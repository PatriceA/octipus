//! Per-model provider settings, ported from `src/shared/provider-settings.ts`
//! (`providerControls`, `supportsClaudeStructuredOutput`) and
//! `src/models/provider-options.ts` (`strictSchema`, `usesPromptCacheOptions`,
//! `applyProviderSettings`).
//!
//! The settings live in `model_config.metadata.providerSettings`; the registry
//! reads the row, this module turns its settings into request fields.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{CachePolicy, Request, is_anthropic_family, prompt_cache_key};

/// `ProviderSettings`, read from the row's JSON with JavaScript truthiness:
/// an empty string or a zero budget counts as unset, as Node's `&&` tests do.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProviderSettings {
    pub reasoning_effort: Option<String>,
    pub thinking_budget: Option<f64>,
    pub strict_tools: bool,
    pub cache_policy: Option<CachePolicy>,
    pub cached_content: Option<String>,
}

impl ProviderSettings {
    /// `metadata.providerSettings` of a row (`None` when absent or not an object).
    #[must_use]
    pub fn from_metadata(metadata: &Value) -> Option<Self> {
        let s = metadata.get("providerSettings")?.as_object()?;
        let text = |k: &str| {
            s.get(k)
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        Some(Self {
            reasoning_effort: text("reasoningEffort"),
            thinking_budget: s
                .get("thinkingBudget")
                .and_then(Value::as_f64)
                .filter(|b| *b != 0.0 && !b.is_nan()),
            strict_tools: s.get("strictTools").and_then(Value::as_bool) == Some(true),
            cache_policy: s
                .get("cachePolicy")
                .and_then(Value::as_str)
                .and_then(cache_policy),
            cached_content: text("cachedContent"),
        })
    }
}

fn cache_policy(s: &str) -> Option<CachePolicy> {
    Some(match s {
        "default" => CachePolicy::Default,
        "off" => CachePolicy::Off,
        "session" => CachePolicy::Session,
        _ => return None,
    })
}

/// `ProviderControls`: which settings a provider/model pair takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // Node's shape
pub struct ProviderControls {
    pub reasoning: bool,
    pub thinking_budget: bool,
    pub strict_tools: bool,
    pub cache_policy: bool,
    pub cached_content: bool,
}

fn re(pattern: &str) -> Regex {
    // Startup: constant patterns.
    #[allow(clippy::expect_used)]
    Regex::new(pattern).expect("constant regex")
}

static OPENAI_REASONING: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|/)(?:gpt-[5-9]|o[1-9])"));
static GEMINI_REASONING: LazyLock<Regex> = LazyLock::new(|| re(r"gemini-(?:2\.5|[3-9])"));
static GROK_REASONING: LazyLock<Regex> = LazyLock::new(|| re(r"grok-(?:3-mini|[4-9])"));
static CLAUDE_REASONING: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:opus|sonnet)-4-[6-9]|(?:opus|sonnet|fable|mythos)-[5-9]"));
static CLAUDE_BUDGET: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:opus|sonnet|haiku)-4-[0-6]|claude-3[.-]7"));
static CLAUDE_STRUCTURED: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?:opus|sonnet|haiku)-4-[5-9]|(?:opus|sonnet|haiku|fable|mythos)-[5-9]"));
static CACHE_OPTIONS: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:^|/)gpt-(?:5\.(?:[6-9]|\d{2,})|[6-9])(?:\D|$)"));

/// `supportsClaudeStructuredOutput`.
#[must_use]
pub fn supports_claude_structured_output(model: &str) -> bool {
    CLAUDE_STRUCTURED.is_match(model)
}

/// `providerControls(provider, model, anthropicNative)`.
#[must_use]
pub fn provider_controls(provider: &str, model: &str, anthropic_native: bool) -> ProviderControls {
    ProviderControls {
        reasoning: (matches!(provider, "openai" | "openrouter")
            && OPENAI_REASONING.is_match(model))
            || (provider == "gemini" && GEMINI_REASONING.is_match(model))
            || (provider == "grok"
                && GROK_REASONING.is_match(model)
                && !model.contains("non-reasoning"))
            || (provider == "anthropic" && CLAUDE_REASONING.is_match(model)),
        thinking_budget: provider == "anthropic" && CLAUDE_BUDGET.is_match(model),
        strict_tools: matches!(provider, "openai" | "openrouter")
            || (provider == "anthropic"
                && anthropic_native
                && supports_claude_structured_output(model)),
        cache_policy: matches!(
            provider,
            "openai"
                | "mistral"
                | "grok"
                | "openrouter"
                | "litellm"
                | "custom-openai"
                | "custom-anthropic"
        ) || (provider == "anthropic" && anthropic_native),
        cached_content: provider == "gemini",
    }
}

/// `usesPromptCacheOptions`: GPT-5.6 onward set the cache lifetime with
/// `prompt_cache_options.ttl`.
#[must_use]
pub fn uses_prompt_cache_options(model: &str) -> bool {
    CACHE_OPTIONS.is_match(model)
}

const STRICT_TYPES: [&str; 7] = [
    "object", "array", "string", "integer", "number", "boolean", "null",
];
const STRICT_KEYS: [&str; 9] = [
    "type",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "enum",
    "description",
    "anyOf",
    "title",
];

/// `strictSchema`: opt a schema into strict mode only when doing so keeps its
/// meaning (every property required, no extra keys, nested schemas strict).
#[must_use]
pub fn strict_schema(schema: &Value) -> bool {
    let Some(s) = schema.as_object() else {
        return false;
    };
    // `!schema.type`: a falsy value (null, "", false, 0) counts as absent.
    let falsy = |k: &str| s.get(k).is_none_or(|v| !crate::js::truthy(v));
    if falsy("type") && falsy("enum") && falsy("anyOf") {
        return false;
    }
    let types: Vec<&Value> = match s.get("type") {
        None => Vec::new(),
        Some(Value::Array(a)) => a.iter().collect(),
        Some(t) => vec![t],
    };
    if s.contains_key("type")
        && (types.is_empty()
            || types
                .iter()
                .any(|t| t.as_str().is_none_or(|t| !STRICT_TYPES.contains(&t))))
    {
        return false;
    }
    let has_type = |name: &str| types.iter().any(|t| t.as_str() == Some(name));
    if let Some(e) = s.get("enum") {
        let ok = e
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(|v| !v.is_object() && !v.is_array()));
        if !ok {
            return false;
        }
    }
    if s.keys().any(|k| !STRICT_KEYS.contains(&k.as_str())) {
        return false;
    }
    if has_type("object") || s.contains_key("properties") {
        let Some(props) = s.get("properties").and_then(Value::as_object) else {
            return false;
        };
        if s.get("additionalProperties") != Some(&Value::Bool(false)) {
            return false;
        }
        let Some(required) = s.get("required").and_then(Value::as_array) else {
            return false;
        };
        if props
            .keys()
            .any(|k| !required.iter().any(|r| r.as_str() == Some(k)))
            || required
                .iter()
                .any(|r| r.as_str().is_none_or(|r| !props.contains_key(r)))
        {
            return false;
        }
        if !props.values().all(strict_schema) {
            return false;
        }
    }
    if has_type("array") && falsy("items") {
        return false;
    }
    if let Some(items) = s.get("items")
        && (!has_type("array") || !strict_schema(items))
    {
        return false;
    }
    if let Some(any) = s.get("anyOf") {
        let ok = any
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(strict_schema));
        if !ok {
            return false;
        }
    }
    true
}

/// `applyProviderSettings(options, provider, settings)`: the request with the
/// row's settings applied. `anthropic_native` is
/// `anthropicNativeMessagesEnabled(ANTHROPIC_NATIVE_MESSAGES)`.
///
/// # Errors
/// Node's messages for a setting the provider/model does not take.
pub fn apply_provider_settings(
    req: &Request,
    provider: &str,
    settings: Option<&ProviderSettings>,
    anthropic_native: bool,
) -> Result<Request, String> {
    let mut extra = req.extra_body.clone();
    let controls = provider_controls(
        provider,
        &req.model,
        provider != "anthropic" || anthropic_native,
    );
    let default = ProviderSettings::default();
    let s = settings.unwrap_or(&default);
    if s.reasoning_effort.is_some() && !controls.reasoning {
        return Err(
            "Reasoning effort is not supported by this provider/model configuration".into(),
        );
    }
    if let Some(effort) = &s.reasoning_effort {
        if provider == "anthropic" {
            extra.insert("thinking".into(), json!({ "type": "adaptive" }));
            let mut config = match extra.get("output_config") {
                Some(Value::Object(o)) => o.clone(),
                _ => Map::new(),
            };
            config.insert("effort".into(), json!(effort));
            extra.insert("output_config".into(), Value::Object(config));
        }
        if matches!(provider, "openai" | "grok" | "openrouter" | "gemini") {
            extra.insert("reasoning_effort".into(), json!(effort));
        }
    }
    if provider == "gemini"
        && let Some(cached) = &s.cached_content
    {
        let mut body = match extra.get("extra_body") {
            Some(Value::Object(o)) => o.clone(),
            _ => Map::new(),
        };
        let mut google = match body.get("google") {
            Some(Value::Object(o)) => o.clone(),
            _ => Map::new(),
        };
        google.insert("cached_content".into(), json!(cached));
        body.insert("google".into(), Value::Object(google));
        extra.insert("extra_body".into(), Value::Object(body));
    }
    if provider == "anthropic"
        && let Some(budget) = s.thinking_budget
        && s.reasoning_effort.is_none()
    {
        if !controls.thinking_budget {
            return Err("Manual thinking budgets are not supported by this Claude model".into());
        }
        if budget >= f64::from(req.max_tokens.unwrap_or(4096)) {
            return Err("Thinking budget must be smaller than max output tokens".into());
        }
        extra.insert(
            "thinking".into(),
            json!({ "type": "enabled", "budget_tokens": crate::js::number(budget) }),
        );
    }
    let policy = req.cache_policy.or(s.cache_policy);
    let sends_key = if provider == "openai" {
        policy != Some(CachePolicy::Off)
    } else {
        matches!(provider, "litellm" | "custom-openai")
            && policy == Some(CachePolicy::Session)
            && !is_anthropic_family(&req.model)
    };
    if sends_key && !extra.contains_key("prompt_cache_key") {
        let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        if let Some(key) = prompt_cache_key(
            &req.model,
            req.session_id.as_deref(),
            req.user_id.as_deref(),
            req.cache_scope.as_deref(),
            &names,
        ) {
            extra.insert("prompt_cache_key".into(), json!(key));
        }
    }
    if provider == "openai"
        && policy == Some(CachePolicy::Session)
        && !extra.contains_key("prompt_cache_retention")
        && !extra.contains_key("prompt_cache_options")
    {
        if uses_prompt_cache_options(&req.model) {
            extra.insert("prompt_cache_options".into(), json!({ "ttl": "12h" }));
        } else {
            extra.insert("prompt_cache_retention".into(), json!("24h"));
        }
    }
    let mut out = req.clone();
    out.extra_body = extra;
    out.cache_policy = policy;
    if s.strict_tools && controls.strict_tools {
        for t in &mut out.tools {
            if strict_schema(&t.parameters) {
                t.strict = true;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_schema_rules() {
        let ok = json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"], "additionalProperties": false });
        assert!(strict_schema(&ok));
        let optional = json!({ "type": "object", "properties": { "a": { "type": "string" } }, "required": [], "additionalProperties": false });
        assert!(!strict_schema(&optional));
        assert!(!strict_schema(
            &json!({ "type": "string", "format": "uri" })
        ));
        assert!(!strict_schema(&json!({ "type": "array" })));
        assert!(strict_schema(&json!({ "enum": ["a", 1, null] })));
        assert!(!strict_schema(&json!({})));
    }

    #[test]
    fn thinking_budget_must_fit() {
        let req = Request {
            model: "claude-sonnet-4-5".into(),
            max_tokens: Some(1000),
            ..Request::default()
        };
        let s = ProviderSettings {
            thinking_budget: Some(2000.0),
            ..ProviderSettings::default()
        };
        assert_eq!(
            apply_provider_settings(&req, "anthropic", Some(&s), true).unwrap_err(),
            "Thinking budget must be smaller than max output tokens"
        );
    }

    #[test]
    fn cache_options_from_gpt_5_6() {
        assert!(uses_prompt_cache_options("gpt-5.6"));
        assert!(uses_prompt_cache_options("openai/GPT-6"));
        assert!(!uses_prompt_cache_options("gpt-5.5"));
    }
}
