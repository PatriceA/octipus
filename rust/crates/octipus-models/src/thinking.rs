//! Thinking budgets, ported from `src/models/thinking-budget.ts`.

/// How much a model may think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingLevel {
    Minimal,
    Low,
    Medium,
    High,
}

impl ThinkingLevel {
    const fn default_budget(self) -> u32 {
        match self {
            Self::Minimal => 1024,
            Self::Low => 4096,
            Self::Medium => 8192,
            Self::High => 16384,
        }
    }
}

/// `max_tokens` with the thinking budget included, and the budget itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThinkingBudget {
    pub max_tokens: u32,
    pub thinking_budget: u32,
}

/// Node's `adjustMaxTokensForThinking`: room for the budget on top of the
/// output, scaled down proportionally when the model's limit (less 1024
/// output tokens) is exceeded. `custom` overrides the level's default budget.
#[must_use]
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: u32,
    model_max_tokens: u32,
    level: ThinkingLevel,
    custom: Option<u32>,
) -> ThinkingBudget {
    let budget = custom.unwrap_or_else(|| level.default_budget());
    let total = u64::from(base_max_tokens) + u64::from(budget);
    let allowed = i64::from(model_max_tokens) - 1024;
    #[allow(clippy::cast_possible_wrap, clippy::cast_precision_loss)]
    if total as i64 > allowed {
        let scale = allowed as f64 / total as f64;
        // Math.floor, then saturating like a JS number stored in u32.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let floor = |n: u32| (f64::from(n) * scale).floor().max(0.0) as u32;
        let thinking_budget = floor(budget);
        return ThinkingBudget {
            max_tokens: floor(base_max_tokens).saturating_add(thinking_budget),
            thinking_budget,
        };
    }
    ThinkingBudget {
        max_tokens: u32::try_from(total).unwrap_or(u32::MAX),
        thinking_budget: budget,
    }
}

/// Node's `supportsThinking`: the model id names a reasoning model.
#[must_use]
pub fn supports_thinking(model: &str) -> bool {
    let lower = model.to_lowercase();
    ["o1", "o3", "o4", "deepseek-r1", "reasoning", "think"]
        .iter()
        .any(|k| lower.contains(k))
}

#[cfg(test)]
mod tests {
    //! Node's vectors (`thinking-budget.test.ts`).
    use super::*;

    #[test]
    fn budgets() {
        for (level, expected) in [
            (ThinkingLevel::Minimal, 1024),
            (ThinkingLevel::Low, 4096),
            (ThinkingLevel::Medium, 8192),
            (ThinkingLevel::High, 16384),
        ] {
            assert_eq!(
                adjust_max_tokens_for_thinking(4096, 200_000, level, None).thinking_budget,
                expected
            );
        }
        assert_eq!(
            adjust_max_tokens_for_thinking(4096, 200_000, ThinkingLevel::Medium, None),
            ThinkingBudget {
                max_tokens: 4096 + 8192,
                thinking_budget: 8192
            }
        );
        let scale = f64::from(10_000 - 1024) / f64::from(8000 + 16384);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let f = |n: u32| (f64::from(n) * scale).floor() as u32;
        let r = adjust_max_tokens_for_thinking(8000, 10_000, ThinkingLevel::High, None);
        assert_eq!(
            r,
            ThinkingBudget {
                max_tokens: f(8000) + f(16384),
                thinking_budget: f(16384)
            }
        );
        assert!(r.max_tokens <= 10_000 - 1024);
        assert_eq!(
            adjust_max_tokens_for_thinking(4096, 200_000, ThinkingLevel::Low, Some(2048)),
            ThinkingBudget {
                max_tokens: 4096 + 2048,
                thinking_budget: 2048
            }
        );
    }

    #[test]
    fn reasoning_models() {
        for m in [
            "o1-preview",
            "o3-mini",
            "o4-mini",
            "deepseek-r1",
            "some-reasoning-model",
            "claude-3-think",
            "O1-Preview",
            "DeepSeek-R1",
        ] {
            assert!(supports_thinking(m), "{m}");
        }
        for m in ["gpt-4", "claude-3-sonnet", "gpt-3.5-turbo", "llama-70b"] {
            assert!(!supports_thinking(m), "{m}");
        }
    }
}
