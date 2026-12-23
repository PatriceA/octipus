//! Match the complete field. Only a change detector needs the complete value
//! on a later check, so it must never accept a lossy baseline.
use chrono::{DateTime, Utc};
use octipus_models::js::{stringify, utf16_len};
use serde_json::{Value, json};

use crate::monitor_events::condition_matches;

const LIMIT: usize = 16_000;
const FAILURE_THRESHOLD: u64 = 3;

pub(super) fn evaluate(
    condition: &Value,
    selected: &Value,
    previous: Option<&Value>,
) -> Result<(Value, bool), String> {
    let matched = condition_matches(condition, Some(selected), previous);
    Ok((snapshot(condition, selected)?, matched))
}

pub(super) fn snapshot(condition: &Value, selected: &Value) -> Result<Value, String> {
    let encoded = stringify(selected);
    if utf16_len(&encoded) <= LIMIT {
        if !encoded.contains(r"\u0000") {
            return Ok(selected.clone());
        }
        let safe: Value = serde_json::from_str(&octipus_agent::text::storable_json(selected))
            .map_err(|error| error.to_string())?;
        if condition["operator"] == "changed" && &safe != selected {
            return Err("Cannot store an exact changed baseline containing a NUL character".into());
        }
        return Ok(safe);
    }
    if condition["operator"] == "changed" {
        return Err("Observed value too large for changed (16,000 UTF-16 units). Use a smaller source or a condition that does not require an exact baseline.".into());
    }
    // A JSON string can expand to six units per scalar when escaped. Keep
    // both the preview and its metadata inside the serialized value budget.
    let text = selected.as_str().unwrap_or(&encoded);
    let hit = condition["value"]
        .as_str()
        .filter(|_| condition["operator"] == "contains" && selected.is_string())
        .and_then(|needle| text.find(needle));
    let start = text.floor_char_boundary(hit.unwrap_or(0).saturating_sub(512));
    let excerpt: String = text[start..].chars().take(2_500).collect();
    Ok(
        json!({"truncated": true, "preview": octipus_agent::text::storable(&excerpt), "offsetBytes": start}),
    )
}

pub(super) struct Reading {
    pub previous: Value,
    pub observation: Option<Value>,
    pub error: Option<String>,
}

/// The lease-guarded previous JSON carries the streak across restarts without
/// replacing the last good baseline. Compare the full diagnostic, not its prefix.
pub(super) fn record(
    previous: Option<&Value>,
    outcome: Result<(Value, bool), String>,
    now: DateTime<Utc>,
) -> Reading {
    match outcome {
        Ok((value, matched)) => Reading {
            previous: json!({"value": value}),
            observation: matched.then(|| crate::monitors::observation("matched", now, &value)),
            error: None,
        },
        Err(message) => {
            let fingerprint = octipus_security::crypto::sha256_hex(message.as_bytes());
            let mut state = previous
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({}));
            let count = if state["failure"]["fingerprint"] == fingerprint {
                state["failure"]["count"]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_add(1)
            } else {
                1
            };
            state["failure"] = json!({"fingerprint": fingerprint, "count": count});
            let error = crate::monitors::short_error(&message);
            Reading {
                previous: state,
                observation: (count >= FAILURE_THRESHOLD).then(|| {
                    crate::monitors::observation(
                        "probe_error",
                        now,
                        &json!({"error": error, "consecutiveFailures": count}),
                    )
                }),
                error: Some(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_file_matches_before_clipping_and_preserves_the_hit() {
        let condition = json!({"operator": "contains", "value": "guard_faults"});
        let value = json!(format!(
            "{}guard_faults{}",
            "x".repeat(172_000),
            "🔥".repeat(500)
        ));
        let (preview, matched) = evaluate(&condition, &value, None).unwrap();
        assert!(matched);
        assert!(
            preview["preview"]
                .as_str()
                .unwrap()
                .contains("guard_faults")
        );
        assert!(utf16_len(&stringify(&preview)) <= LIMIT);
        assert_eq!(preview, snapshot(&condition, &value).unwrap());
        for operator in ["equals", "in"] {
            let wanted = if operator == "in" {
                json!([value])
            } else {
                value.clone()
            };
            assert!(
                evaluate(&json!({"operator":operator,"value":wanted}), &value, None)
                    .unwrap()
                    .1
            );
        }
        let absent = json!("\u{1}".repeat(174_000));
        let (preview, matched) = evaluate(&condition, &absent, None).unwrap();
        assert!(!matched);
        assert_eq!(preview["truncated"], true);
        assert!(utf16_len(&stringify(&preview)) <= LIMIT);
    }

    #[test]
    fn changed_requires_an_exact_baseline_even_on_refresh() {
        let condition = json!({"operator":"changed"});
        let exact = json!("🔥".repeat(7_999));
        let over = json!("🔥".repeat(8_000));
        assert_eq!(
            evaluate(&condition, &exact, None).unwrap(),
            (exact.clone(), false)
        );
        assert!(evaluate(&condition, &over, Some(&exact)).is_err());
        assert!(snapshot(&condition, &over).is_err());
        assert!(snapshot(&condition, &json!("a\0b")).is_err());
        assert_eq!(snapshot(&condition, &json!(r"\u0000")).unwrap(), r"\u0000");
        assert!(
            evaluate(&condition, &json!("small"), Some(&exact))
                .unwrap()
                .1
        );
    }

    #[test]
    fn repeated_failures_keep_the_baseline_and_compare_entire_errors() {
        let now = Utc::now();
        let err = |suffix| Err(format!("{}{suffix}", "x".repeat(1_000)));
        let mut state = json!({"value":"good"});
        for result in [
            err('a'),
            err('a'),
            err('b'),
            err('b'),
            Ok((json!("good"), false)),
            err('b'),
            err('b'),
        ] {
            let reading = record(Some(&state), result, now);
            assert!(reading.observation.is_none());
            assert_eq!(reading.previous["value"], "good");
            state = reading.previous;
        }
        let wake = record(Some(&state), err('b'), now).observation.unwrap();
        assert_eq!(wake["reason"], "probe_error");
        assert_eq!(wake["value"]["consecutiveFailures"], 3);
    }
}
