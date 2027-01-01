//! Token usage normalisation, ported from `src/models/providers/usage.ts`:
//! one convention for every provider, `input_tokens` is the grand total and
//! the two cache figures are subsets of it.

use serde_json::Value;

/// Token usage of one call (Node's `CompletionResult['usage']`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
    /// USD the provider reported for the call (`openrouter` `cost`).
    pub reported_cost: Option<f64>,
    /// The upstream that served the call, where a gateway names it
    /// (`OpenRouter`'s `provider`).
    pub served_by: Option<String>,
    /// False when the provider sent no usage; zero is otherwise a real count.
    pub available: bool,
}

/// `a ?? b` over object keys: the first key present and not null.
fn first<'a>(raw: Option<&'a Value>, paths: &[&[&str]]) -> Option<&'a Value> {
    paths.iter().find_map(|path| {
        path.iter()
            .try_fold(raw?, |v, key| v.get(key))
            .filter(|v| !v.is_null())
    })
}

/// Node's `count`: a finite non-negative number, else 0.
fn count(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_u64).unwrap_or(0)
}

/// Cache counters folded into the input total (Node's `foldCacheCounters`).
fn fold(raw: Option<&Value>) -> (u64, Option<u64>, u64) {
    let reported = count(first(raw, &[&["prompt_tokens"], &["input_tokens"]]));
    let read_openai = count(first(
        raw,
        &[
            &["prompt_tokens_details", "cached_tokens"],
            &["input_tokens_details", "cached_tokens"],
            &["prompt_cache_hit_tokens"],
        ],
    ));
    let read_anthropic = count(first(raw, &[&["cache_read_input_tokens"]]));
    let write_openai = count(first(
        raw,
        &[
            &["prompt_tokens_details", "cache_write_tokens"],
            &["input_tokens_details", "cache_write_tokens"],
        ],
    ));
    let write_anthropic = count(first(raw, &[&["cache_creation_input_tokens"]]));
    let read = if read_openai > 0 {
        read_openai
    } else {
        read_anthropic
    };
    let write = if write_openai > 0 {
        write_openai
    } else {
        write_anthropic
    };
    let mut input = reported;
    if read_openai == 0 {
        input += read_anthropic;
    }
    if write_openai == 0 {
        input += write_anthropic;
    }
    // A reported zero is a cold cache; only a missing field is unknown.
    let reported_read = [
        &["prompt_tokens_details", "cached_tokens"][..],
        &["input_tokens_details", "cached_tokens"],
        &["prompt_cache_hit_tokens"],
        &["cache_read_input_tokens"],
    ]
    .iter()
    .any(|path| first(raw, &[path]).is_some_and(Value::is_u64));
    (
        input.max(read + write),
        reported_read.then_some(read),
        write,
    )
}

/// Usage of an OpenAI-shaped (or Anthropic-named) `usage` object.
#[must_use]
pub fn normalize(raw: Option<&Value>) -> Usage {
    let (input_tokens, cache_read_tokens, cache_creation_tokens) = fold(raw);
    let output_tokens = count(first(raw, &[&["completion_tokens"], &["output_tokens"]]));
    let total_tokens =
        first(raw, &[&["total_tokens"]]).map_or(input_tokens + output_tokens, |v| count(Some(v)));
    let available = [
        "prompt_tokens",
        "input_tokens",
        "completion_tokens",
        "output_tokens",
        "total_tokens",
    ]
    .iter()
    .any(|k| {
        raw.and_then(|r| r.get(k))
            .and_then(Value::as_f64)
            .is_some_and(|n| n >= 0.0)
    });
    Usage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        reasoning_tokens: count(first(
            raw,
            &[
                &["completion_tokens_details", "reasoning_tokens"],
                &["output_tokens_details", "reasoning_tokens"],
            ],
        )),
        reported_cost: raw
            .and_then(|r| r.get("cost"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0),
        served_by: None,
        available,
    }
}

/// [`normalize`] of a whole OpenAI-shaped answer or event: its `usage`, and
/// the upstream it names.
#[must_use]
pub fn of_answer(data: &Value) -> Usage {
    Usage {
        served_by: data
            .get("provider")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .map(str::to_owned),
        ..normalize(data.get("usage"))
    }
}

/// Anthropic Messages usage (Node's `anthropicAccountingResponse`).
#[must_use]
pub fn anthropic(raw: Option<&Value>) -> Usage {
    let (input_tokens, cache_read_tokens, cache_creation_tokens) = fold(raw);
    let output_tokens = count(first(raw, &[&["output_tokens"]]));
    Usage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens + output_tokens,
        cache_read_tokens,
        cache_creation_tokens,
        reasoning_tokens: count(first(raw, &[&["output_tokens_details", "thinking_tokens"]])),
        reported_cost: None,
        served_by: None,
        available: raw.is_some_and(|r| !r.is_null()),
    }
}

/// Ollama native counters: `prompt_eval_count` / `eval_count`.
#[must_use]
pub fn ollama(data: &Value) -> Usage {
    let input = data.get("prompt_eval_count").and_then(Value::as_u64);
    let output = data.get("eval_count").and_then(Value::as_u64);
    let (i, o) = (input.unwrap_or(0), output.unwrap_or(0));
    Usage {
        input_tokens: i,
        output_tokens: o,
        total_tokens: i + o,
        available: input.is_some() && output.is_some(),
        ..Usage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn zero_usage_is_available_but_missing_or_invalid_counts_are_not() {
        for raw in [
            json!({}),
            json!({"prompt_tokens": -1}),
            json!({"total_tokens": "5"}),
        ] {
            let u = normalize(Some(&raw));
            assert!(!u.available, "{raw}");
            assert_eq!((u.input_tokens, u.output_tokens, u.total_tokens), (0, 0, 0));
        }
        let zero = normalize(Some(&json!({"prompt_tokens": 0, "completion_tokens": 0})));
        assert!(zero.available);
        assert_eq!(zero.total_tokens, 0);
        assert!(!ollama(&json!({"prompt_eval_count": 0})).available);
        assert!(ollama(&json!({"prompt_eval_count": 0, "eval_count": 0})).available);
    }

    #[test]
    fn cache_subsets_bound_input_and_null_fields_use_alternate_names() {
        let u = normalize(Some(&json!({
            "prompt_tokens": null, "input_tokens": 2,
            "completion_tokens": null, "output_tokens": 3,
            "input_tokens_details": {"cached_tokens": 7, "cache_write_tokens": 4},
            "output_tokens_details": {"reasoning_tokens": 2}, "cost": -1
        })));
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.total_tokens),
            (11, 3, 14)
        );
        assert_eq!((u.cache_read_tokens, u.cache_creation_tokens), (Some(7), 4));
        assert_eq!(u.reasoning_tokens, 2);
        assert_eq!(u.reported_cost, None);
    }

    #[test]
    fn the_upstream_is_kept_only_when_the_gateway_names_it() {
        let served = |v: Value| of_answer(&v).served_by;
        let usage = json!({"prompt_tokens": 1});
        assert_eq!(
            served(json!({"provider": "Cloudflare", "usage": usage})).as_deref(),
            Some("Cloudflare")
        );
        assert_eq!(served(json!({"provider": "", "usage": usage})), None);
        assert_eq!(served(json!({"usage": usage})), None);
    }

    #[test]
    fn a_reported_zero_of_cache_reads_is_not_unknown() {
        let read = |v: Value| normalize(Some(&v)).cache_read_tokens;
        let with =
            |n: Value| json!({"prompt_tokens": 9, "prompt_tokens_details": {"cached_tokens": n}});
        assert_eq!(read(with(json!(0))), Some(0));
        assert_eq!(read(with(json!(4))), Some(4));
        assert_eq!(read(with(Value::Null)), None);
        assert_eq!(read(json!({"prompt_tokens": 9})), None);
    }

    #[test]
    fn folds_cache_counters_by_field_convention() {
        // OpenAI: cached tokens are already part of prompt_tokens.
        let u = normalize(Some(
            &json!({"prompt_tokens": 100, "completion_tokens": 25, "total_tokens": 125, "prompt_tokens_details": {"cached_tokens": 40}}),
        ));
        assert_eq!(
            (
                u.input_tokens,
                u.cache_read_tokens,
                u.total_tokens,
                u.available
            ),
            (100, Some(40), 125, true)
        );
        // Anthropic: cache counters are exclusive and get added.
        let u = anthropic(Some(
            &json!({"input_tokens": 10, "output_tokens": 5, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 20}),
        ));
        assert_eq!(
            (
                u.input_tokens,
                u.cache_read_tokens,
                u.cache_creation_tokens,
                u.total_tokens
            ),
            (120, Some(90), 20, 125)
        );
        assert!(!normalize(None).available);
        assert!(!anthropic(None).available);
        assert_eq!(
            normalize(Some(&json!({"cost": 0.002, "prompt_tokens": 1}))).reported_cost,
            Some(0.002)
        );
    }
}
