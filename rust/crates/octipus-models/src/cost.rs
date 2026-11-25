//! Cost estimation and the `cost_log` row, ported from `src/models/pricing.ts`,
//! `billable-tokens.ts` and `CostTracker.logUsageWithCost` /
//! `CostTracker.pricingModel` (`cost-tracker.ts`).
//!
//! The SQL that loads candidate `model_config` rows and inserts the row lives
//! with the repositories; this module is the pure part between them, so the
//! row it builds can be compared value for value with the one Node inserts.

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::Usage;

/// The `model_config` columns pricing reads.
#[derive(Debug, Clone, PartialEq)]
pub struct PricingModel {
    pub name: String,
    pub provider: String,
    /// USD per million tokens (`real NOT NULL DEFAULT 0`).
    pub cost_per_input_token: f64,
    pub cost_per_output_token: f64,
    /// The row's `metadata` JSON; `metadata.pricing` holds `free`,
    /// `cacheRead`, `cacheWrite` and `source`.
    pub metadata: Value,
}

impl PricingModel {
    fn pricing(&self) -> Option<&Value> {
        self.metadata.get("pricing")
    }
}

/// JavaScript truthiness.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// `typeof v === 'number' && Number.isFinite(v) && v >= 0`.
fn finite_rate(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite() && *f >= 0.0)
}

fn finite(v: f64) -> bool {
    v.is_finite() && v >= 0.0
}

/// Node's `estimateCost`: USD, or `None` when a needed rate is unknown. A
/// missing rate stays unknown; zero default rates are not evidence of a free
/// model.
#[must_use]
pub fn estimate_cost(
    model: Option<&PricingModel>,
    input: f64,
    output: f64,
    read: f64,
    write: f64,
) -> Option<f64> {
    let model = model?;
    let pricing = model.pricing();
    if ![input, output, read, write].into_iter().all(finite) || read + write > input {
        return None;
    }
    if truthy(pricing.and_then(|p| p.get("free"))) {
        return Some(0.0);
    }
    let (input_rate, output_rate) = (model.cost_per_input_token, model.cost_per_output_token);
    if !finite(input_rate) || !finite(output_rate) {
        return None;
    }
    let fresh = input - read - write;
    if (fresh > 0.0 && input_rate <= 0.0) || (output > 0.0 && output_rate <= 0.0) {
        return None;
    }
    let cache_read = finite_rate(pricing.and_then(|p| p.get("cacheRead")));
    let cache_write = finite_rate(pricing.and_then(|p| p.get("cacheWrite")));
    if (read > 0.0 && cache_read.is_none()) || (write > 0.0 && cache_write.is_none()) {
        return None;
    }
    // ponytail: a non-numeric rate with zero tokens counts as 0 here; Node
    // multiplies `0 * rate`, which is NaN only for a non-numeric string rate
    // (never written by Octipus). Same order of operations as Node.
    Some(
        (fresh * input_rate
            + output * output_rate
            + read * cache_read.unwrap_or(0.0)
            + write * cache_write.unwrap_or(0.0))
            / 1_000_000.0,
    )
}

/// Node's `billableTokens`: uncached input plus output, the token-budget proxy.
#[must_use]
pub fn billable_tokens(usage: &Usage) -> u64 {
    usage
        .input_tokens
        .saturating_sub(usage.cache_read_tokens.unwrap_or(0))
        + usage.output_tokens
}

/// Node's `pricingModel` choice among the rows its query returned: the row
/// named exactly `name` (unless looking up by model id), else the only row.
/// `None` with several rows: an ambiguous model id prices as unknown.
///
/// The query: rows whose `name = $name` or (`model_id = $name` and install
/// owned), or with `lookup_by_model_id` only the latter; filtered by provider
/// when one is given. The extension-model fallback stays with the registry.
#[must_use]
pub fn pick_pricing_model(
    rows: Vec<PricingModel>,
    name: &str,
    lookup_by_model_id: bool,
) -> Option<PricingModel> {
    if !lookup_by_model_id && let Some(i) = rows.iter().position(|r| r.name == name) {
        return rows.into_iter().nth(i);
    }
    if rows.len() == 1 {
        return rows.into_iter().next();
    }
    None
}

/// Who pays for a call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Funding {
    #[default]
    Own,
    Sponsor,
    Install,
}

/// The optional arguments of `logUsageWithCost`.
#[derive(Debug, Clone, Default)]
pub struct UsageOptions {
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub request_type: Option<String>,
    pub metadata: Option<Map<String, Value>>,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    /// Any JSON value: Node keeps only a finite, non-negative number.
    pub reported_cost: Option<Value>,
    pub usage_available: Option<bool>,
    pub workspace_id: Option<String>,
    pub funding: Option<Funding>,
}

/// The `cost_log` row values `logUsageWithCost` inserts (without `id` and
/// `createdAt`, which the database defaults).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostEntry {
    pub user_id: String,
    pub model_name: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_cost: f64,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub request_type: Option<String>,
    pub workspace_id: Option<String>,
    pub funding: Funding,
    pub metadata: Map<String, Value>,
}

fn opt_number(v: Option<f64>) -> Value {
    v.map_or(Value::Null, crate::js::number)
}

/// Node's `logUsageWithCost` row, given the pricing row `pick_pricing_model`
/// chose.
#[must_use]
#[allow(clippy::cast_precision_loss)] // token counts are far below 2^53
pub fn cost_entry(
    user_id: &str,
    model_name: &str,
    input_tokens: u64,
    output_tokens: u64,
    pricing_model: Option<&PricingModel>,
    options: UsageOptions,
) -> CostEntry {
    let cached = options.cached_input_tokens.unwrap_or(0);
    let creation = options.cache_creation_tokens.unwrap_or(0);
    let (input, output) = (input_tokens as f64, output_tokens as f64);
    let usage_known = options.usage_available != Some(false);
    let pricing = pricing_model.and_then(PricingModel::pricing);

    let estimated = if truthy(pricing.and_then(|p| p.get("free"))) {
        Some(0.0)
    } else if usage_known {
        estimate_cost(pricing_model, input, output, cached as f64, creation as f64)
    } else {
        None
    };
    let uncached = if usage_known {
        estimate_cost(pricing_model, input, output, 0.0, 0.0)
    } else {
        None
    };
    let reported = options
        .reported_cost
        .as_ref()
        .and_then(Value::as_f64)
        .filter(|f| finite(*f));
    let cost_source = match (reported, estimated) {
        (Some(_), _) => "reported",
        (None, Some(_)) => "estimated",
        (None, None) => "unknown",
    };

    let mut metadata = options.metadata.unwrap_or_default();
    metadata.insert("costSource".into(), cost_source.into());
    // `reportedCost: undefined` is dropped by JSON, keeping no stale value.
    match reported {
        Some(r) => metadata.insert("reportedCost".into(), crate::js::number(r)),
        None => metadata.remove("reportedCost"),
    };
    metadata.insert(
        "reportedCostSource".into(),
        if reported.is_some() {
            json!("provider response")
        } else {
            Value::Null
        },
    );
    metadata.insert(
        "pricingSource".into(),
        pricing_model.map_or(Value::Null, |_| {
            match pricing.and_then(|p| p.get("source")) {
                Some(s) if !s.is_null() => s.clone(),
                _ => json!("model configuration"),
            }
        }),
    );
    metadata.insert(
        "pricingSnapshot".into(),
        pricing_model.map_or(Value::Null, |m| {
            let mut snap = Map::new();
            snap.insert("input".into(), crate::js::number(m.cost_per_input_token));
            snap.insert("output".into(), crate::js::number(m.cost_per_output_token));
            // `{ input, output, ...pricing }`: spreading a non-object adds nothing
            // (a string would spread its characters; Octipus never writes one).
            if let Some(Value::Object(p)) = pricing {
                for (k, v) in p {
                    snap.insert(k.clone(), v.clone());
                }
            }
            Value::Object(snap)
        }),
    );
    metadata.insert(
        "estimatedCacheSavings".into(),
        opt_number(uncached.zip(estimated).map(|(u, e)| u - e)),
    );
    metadata.insert("estimatedCost".into(), opt_number(estimated));
    metadata.insert(
        "usageAvailable".into(),
        options.usage_available.unwrap_or(true).into(),
    );

    CostEntry {
        user_id: user_id.to_owned(),
        model_name: model_name.to_owned(),
        input_tokens,
        output_tokens,
        cached_input_tokens: cached,
        cache_creation_tokens: creation,
        // Unknown cost keeps a zero numeric contribution for legacy SQL.
        total_cost: reported.or(estimated).unwrap_or(0.0),
        session_id: options.session_id,
        agent_id: options.agent_id,
        request_type: options.request_type,
        workspace_id: options.workspace_id,
        funding: options.funding.unwrap_or_default(),
        metadata,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(input: f64, output: f64, pricing: &Value) -> PricingModel {
        PricingModel {
            name: "m".into(),
            provider: "openai".into(),
            cost_per_input_token: input,
            cost_per_output_token: output,
            metadata: json!({ "pricing": pricing.clone() }),
        }
    }

    #[test]
    fn estimate_cost_rules() {
        let m = model(2.0, 8.0, &json!({ "cacheRead": 0.5 }));
        assert_eq!(
            estimate_cost(Some(&m), 1000.0, 100.0, 400.0, 0.0),
            Some(0.002_2)
        );
        assert_eq!(
            estimate_cost(Some(&m), 1000.0, 100.0, 0.0, 1.0),
            None,
            "no write rate"
        );
        assert_eq!(
            estimate_cost(Some(&m), 10.0, 0.0, 11.0, 0.0),
            None,
            "subset larger"
        );
        assert_eq!(estimate_cost(None, 1.0, 1.0, 0.0, 0.0), None);
        let zero = model(0.0, 0.0, &json!({}));
        assert_eq!(
            estimate_cost(Some(&zero), 1.0, 0.0, 0.0, 0.0),
            None,
            "zero is unknown"
        );
        assert_eq!(estimate_cost(Some(&zero), 0.0, 0.0, 0.0, 0.0), Some(0.0));
        let free = model(0.0, 0.0, &json!({ "free": 1 }));
        assert_eq!(estimate_cost(Some(&free), 5.0, 5.0, 0.0, 0.0), Some(0.0));
    }

    #[test]
    fn pick_prefers_exact_name_and_rejects_ambiguity() {
        let mut a = model(1.0, 1.0, &json!({}));
        a.name = "a".into();
        let mut b = a.clone();
        b.name = "b".into();
        assert_eq!(
            pick_pricing_model(vec![a.clone(), b.clone()], "b", false),
            Some(b.clone())
        );
        assert_eq!(
            pick_pricing_model(vec![a.clone(), b.clone()], "b", true),
            None
        );
        assert_eq!(pick_pricing_model(vec![a.clone()], "x", true), Some(a));
        assert_eq!(pick_pricing_model(vec![], "x", false), None);
    }

    #[test]
    fn billable_excludes_cache_reads() {
        let u = Usage {
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: Some(150),
            ..Usage::default()
        };
        assert_eq!(billable_tokens(&u), 10);
    }
}
