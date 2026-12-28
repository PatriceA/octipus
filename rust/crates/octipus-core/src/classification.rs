//! Provider-agnostic failure classification, ported from
//! `src/core/errors/classification.ts`.
//!
//! Every provider and transport failure goes through [`classify`], which maps
//! the raw message, error code and HTTP status onto a [`FailoverReason`] and
//! the [`RecoveryAction`] the caller should take. The rule table is ordered
//! from most to least specific and is identical to Node's; the vectors in
//! `tests/classification.rs` are checked against the Node implementation.

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;

/// Why a call failed, as far as failover is concerned. Wire names match Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FailoverReason {
    RateLimit,
    AuthFailed,
    ContextTooBig,
    ToolCallInvalid,
    NetworkTimeout,
    ProviderDown,
    /// Refused connection or unknown host: a stopped server or a wrong URL.
    EndpointUnreachable,
    QuotaExhausted,
    InvalidResponse,
    CompressionNeeded,
    CredentialRotate,
    FallbackModel,
    RetryTransient,
    RetryWithBackoff,
    AbortFatal,
    BudgetExceeded,
    DuplicateSpawn,
    CascadedCancellation,
    ChildTimeout,
    TaskDrift,
    PermissionDenied,
    ConcurrencyLimit,
    CacheHit,
    Unknown,
}

impl FailoverReason {
    /// The string Node uses (`FailoverReason` enum value).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::AuthFailed => "auth_failed",
            Self::ContextTooBig => "context_too_big",
            Self::ToolCallInvalid => "tool_call_invalid",
            Self::NetworkTimeout => "network_timeout",
            Self::ProviderDown => "provider_down",
            Self::EndpointUnreachable => "endpoint_unreachable",
            Self::QuotaExhausted => "quota_exhausted",
            Self::InvalidResponse => "invalid_response",
            Self::CompressionNeeded => "compression_needed",
            Self::CredentialRotate => "credential_rotate",
            Self::FallbackModel => "fallback_model",
            Self::RetryTransient => "retry_transient",
            Self::RetryWithBackoff => "retry_with_backoff",
            Self::AbortFatal => "abort_fatal",
            Self::BudgetExceeded => "budget_exceeded",
            Self::DuplicateSpawn => "duplicate_spawn",
            Self::CascadedCancellation => "cascaded_cancellation",
            Self::ChildTimeout => "child_timeout",
            Self::TaskDrift => "task_drift",
            Self::PermissionDenied => "permission_denied",
            Self::ConcurrencyLimit => "concurrency_limit",
            Self::CacheHit => "cache_hit",
            Self::Unknown => "unknown",
        }
    }
}

/// What the caller should do about a failure. Wire names match Node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecoveryAction {
    RetryNow,
    RetryBackoff,
    RotateCredential,
    CompressContext,
    FallbackProvider,
    Abort,
    UserPrompt,
    None,
}

impl RecoveryAction {
    /// The string Node uses (`RecoveryAction` enum value).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RetryNow => "retry_now",
            Self::RetryBackoff => "retry_backoff",
            Self::RotateCredential => "rotate_credential",
            Self::CompressContext => "compress_context",
            Self::FallbackProvider => "fallback_provider",
            Self::Abort => "abort",
            Self::UserPrompt => "user_prompt",
            Self::None => "none",
        }
    }
}

/// The parts of a raw failure that classification reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawError {
    pub message: String,
    /// Provider or OS error code (`rate_limit_exceeded`, `ECONNREFUSED`); empty when absent.
    pub code: String,
    pub status: Option<u16>,
    /// From a `Retry-After` header, in milliseconds.
    pub retry_after_ms: Option<u64>,
}

/// A failure with its failover reason and prescribed recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub reason: FailoverReason,
    pub recovery: RecoveryAction,
    pub message: String,
    pub retry_after_ms: Option<u64>,
    /// Where the error came from (`openai`, `anthropic`, `mcp:github`).
    pub provider_hint: Option<String>,
    pub status: Option<u16>,
    pub code: Option<String>,
}

impl ClassifiedError {
    /// An error whose reason is known up front (Node's `new ClassifiedError(...)`).
    #[must_use]
    pub fn new(
        reason: FailoverReason,
        recovery: RecoveryAction,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        Self {
            message: if message.is_empty() {
                reason.as_str().to_owned()
            } else {
                message
            },
            reason,
            recovery,
            retry_after_ms: None,
            provider_hint: None,
            status: None,
            code: None,
        }
    }

    #[must_use]
    pub fn with_provider(mut self, provider: &str) -> Self {
        if self.provider_hint.is_none() {
            self.provider_hint = Some(provider.to_owned());
        }
        self
    }

    /// Whether the caller may retry (now, later, elsewhere or after compaction).
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self.recovery,
            RecoveryAction::RetryNow
                | RecoveryAction::RetryBackoff
                | RecoveryAction::FallbackProvider
                | RecoveryAction::CompressContext
                | RecoveryAction::RotateCredential
        )
    }
}

impl fmt::Display for ClassifiedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ClassifiedError {}

type Test = fn(&Ctx<'_>) -> bool;

struct Ctx<'a> {
    message: &'a str,
    code: &'a str,
    status: Option<u16>,
}

impl Ctx<'_> {
    fn code_in(&self, codes: &[&str]) -> bool {
        codes.contains(&self.code)
    }
    fn status_in(&self, range: std::ops::Range<u16>) -> bool {
        self.status.is_some_and(|s| range.contains(&s))
    }
}

/// Regex patterns, in rule order. `(?i)` mirrors JS's `/i`; the two Ollama
/// parser signatures are case-sensitive in Node and stay so here.
const PATTERNS: [&str; 20] = [
    r"(?i)(?:hit|reached|exceeded).{0,20}(?:usage|subscription) limit",
    r"(?i)selected model is at capacity|workspace routing discovery failed|reconnecting\.\.\.",
    r"(?i)rate[\s._-]?limit|too[\s_-]?many[\s_-]?requests|tpm.exceeded|rpm.exceeded",
    r"(?i)unauthorized|invalid.api.key|authentication.failed|invalid.bearer|forbidden|api[\s_-]?key.*(invalid|not.*valid|missing|expired)",
    r"(?i)context.{0,15}(too|length|window).{0,15}(long|large|exceed)|maximum.context.length|tokens?.{0,10}(exceed|limit|maximum)|input.*too.*(long|large)|prompt.*(too.*long|exceeds)|token.*limit|reduce.*(input|messages)|number.*of.*tokens|this.*model.*maximum.*context",
    r"(?i)quota.*(exhaust|exceed|reached)|exceeded.{0,30}quota|insufficient[\s_-]?quota|resource.?exhausted|credit.*(exhaust|insufficient|depleted)|billing.*limit|limit.reached|capacity.*(exceed|reach)|no.*credits",
    r"(?i)(tool|function).call.*(invalid|malformed|schema|failed|failed to parse)|could not parse.*(tool|function)|arguments.*(invalid|malformed)|function.*arguments.*invalid",
    r"Value looks like object|find closing '\}' symbol|XML syntax error.*element|<parameter>.*</function>",
    r"(?i)abort(ed)?|cancel(l)?ed by user|user.aborted|operation.*(cancel|abort)",
    r"(?i)child.*(timeout|timed.?out)|subagent.*timeout",
    r"(?i)ECONNREFUSED|ENOTFOUND|connection refused|Name or service not known",
    r"(?i)timeout|timed.?out|network.*error|socket.hang.up|connection.*(reset|refused|closed)|ENOTFOUND|fetch failed",
    r"(?i)service.*(unavailable|down)|upstream.*(error|failure)|bad.gateway|gateway.timeout|overloaded|provider.*unavailable|internal.server.error",
    r"(?i)permission.*(denied|required)|not.*allowed|content.*(policy|filter)|safety.*(block|filter)|responsible.ai",
    r"(?i)budget.*(exceed|exhaust)|cost.*(limit|cap).*(exceed|reach)",
    r"(?i)duplicate.*(spawn|agent|job)|already.*(spawned|running)",
    r"(?i)concurrenc(y|ent).*(limit|exceed|full)|semaphore.*(full|timeout)|queue.*full|too.many.concurrent",
    r"(?i)^cache[:\s]?hit$|cache.hit",
    r"(?i)empty.response|no.choices|returned.*no.*(choices|content)|malformed.response|unexpected.response|invalid.json|unexpected end of JSON input|unterminated string in JSON|unexpected token.*(?:in JSON|is not valid JSON)|unexpected non-whitespace character.*in JSON|expected .*in JSON at position",
    r"(?i)ENOTFOUND|Name or service not known",
];

/// Compiled [`PATTERNS`]. A pattern that failed to compile never matches; the
/// unit test below asserts they all compile.
static RE: LazyLock<Vec<Option<Regex>>> =
    LazyLock::new(|| PATTERNS.iter().map(|p| Regex::new(p).ok()).collect());

fn m(i: usize, text: &str) -> bool {
    RE.get(i)
        .and_then(Option::as_ref)
        .is_some_and(|re| re.is_match(text))
}

use FailoverReason as F;
use RecoveryAction as R;

/// Node's `PATTERNS`, same order.
const RULES: &[(Test, FailoverReason, RecoveryAction)] = &[
    (|c| m(0, c.message), F::QuotaExhausted, R::FallbackProvider),
    (|c| m(1, c.message), F::ProviderDown, R::RetryBackoff),
    (
        |c| c.code_in(&["insufficient_quota", "billing_hard_limit_reached"]),
        F::QuotaExhausted,
        R::FallbackProvider,
    ),
    (|c| c.status == Some(429), F::RateLimit, R::RetryBackoff),
    (
        |c| c.code == "rate_limit_exceeded" || m(2, c.message),
        F::RateLimit,
        R::RetryBackoff,
    ),
    (
        |c| matches!(c.status, Some(401 | 403)),
        F::AuthFailed,
        R::RotateCredential,
    ),
    (
        |c| c.code_in(&["invalid_api_key", "authentication_error"]) || m(3, c.message),
        F::AuthFailed,
        R::RotateCredential,
    ),
    (
        |c| c.code_in(&["context_length_exceeded", "string_above_max_length"]) || m(4, c.message),
        F::ContextTooBig,
        R::CompressContext,
    ),
    (
        |c| c.status == Some(402),
        F::QuotaExhausted,
        R::FallbackProvider,
    ),
    (
        |c| c.code_in(&["insufficient_quota", "billing_hard_limit_reached"]) || m(5, c.message),
        F::QuotaExhausted,
        R::FallbackProvider,
    ),
    (
        |c| c.code_in(&["invalid_function_arguments", "tool_use_failed"]) || m(6, c.message),
        F::ToolCallInvalid,
        R::RetryNow,
    ),
    (|c| m(7, c.message), F::ToolCallInvalid, R::RetryNow),
    (
        |c| c.code == "ABORT_ERR" || m(8, c.message),
        F::CascadedCancellation,
        R::Abort,
    ),
    (|c| m(9, c.message), F::ChildTimeout, R::RetryBackoff),
    (
        |c| {
            c.code_in(&["ECONNREFUSED", "ENOTFOUND"]) || (c.code != "EAI_AGAIN" && m(10, c.message))
        },
        F::EndpointUnreachable,
        R::UserPrompt,
    ),
    (
        |c| {
            c.code_in(&["ECONNRESET", "ETIMEDOUT", "EAI_AGAIN", "UND_ERR_SOCKET"])
                || m(11, c.message)
        },
        F::NetworkTimeout,
        R::RetryBackoff,
    ),
    (
        |c| c.status_in(500..600),
        F::ProviderDown,
        R::FallbackProvider,
    ),
    // A proxy's "Upstream error: ..." wording on a 4xx is still a bad request.
    (
        |c| !c.status_in(400..500) && m(12, c.message),
        F::ProviderDown,
        R::FallbackProvider,
    ),
    (
        |c| c.code == "permission_denied" || m(13, c.message),
        F::PermissionDenied,
        R::UserPrompt,
    ),
    (|c| m(14, c.message), F::BudgetExceeded, R::Abort),
    (|c| m(15, c.message), F::DuplicateSpawn, R::None),
    (|c| m(16, c.message), F::ConcurrencyLimit, R::RetryBackoff),
    (|c| m(17, c.message), F::CacheHit, R::None),
    (|c| m(18, c.message), F::InvalidResponse, R::RetryNow),
    (|c| c.status_in(400..500), F::AbortFatal, R::Abort),
];

/// A `Retry-After` header in milliseconds, read like Node: `parseFloat` of the
/// value as seconds (so an HTTP date is ignored), negative clamped to zero.
#[must_use]
pub fn parse_retry_after(value: &str) -> Option<u64> {
    let s = value.trim_start();
    let end = s
        .char_indices()
        .take_while(|&(i, ch)| {
            ch.is_ascii_digit() || ch == '.' || (i == 0 && (ch == '-' || ch == '+'))
        })
        .last()
        .map_or(0, |(i, ch)| i + ch.len_utf8());
    let secs: f64 = s[..end].parse().ok().filter(|v: &f64| v.is_finite())?;
    // ponytail: f64 → u64 saturates; absurd header values clamp instead of wrapping.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some((secs * 1000.0).max(0.0).round() as u64)
}

/// What the user reads for a refused connection or unknown host.
fn unreachable_message(message: &str, code: &str) -> String {
    let what = if code == "ENOTFOUND" || m(19, message) {
        "host not found"
    } else {
        "connection refused"
    };
    let code = if code.is_empty() {
        String::new()
    } else {
        format!(", {code}")
    };
    let message = if message.is_empty() {
        "no response"
    } else {
        message
    };
    format!(
        "Model endpoint unreachable ({what}{code}): {message}. Check that the model server is running and that the model's endpoint URL is correct."
    )
}

/// Classify a raw failure (Node's `classifyError`).
#[must_use]
pub fn classify(raw: &RawError, provider_hint: Option<&str>) -> ClassifiedError {
    let ctx = Ctx {
        message: &raw.message,
        code: &raw.code,
        status: raw.status,
    };
    let (reason, recovery) = RULES
        .iter()
        .find(|(test, _, _)| test(&ctx))
        .map_or((F::Unknown, R::Abort), |&(_, reason, recovery)| {
            (reason, recovery)
        });
    let message = if reason == F::EndpointUnreachable {
        unreachable_message(&raw.message, &raw.code)
    } else if raw.message.is_empty() {
        if reason == F::Unknown {
            "Unclassified error".to_owned()
        } else {
            reason.as_str().to_owned()
        }
    } else {
        raw.message.clone()
    };
    ClassifiedError {
        reason,
        recovery,
        message,
        retry_after_ms: raw.retry_after_ms,
        provider_hint: provider_hint.map(str::to_owned),
        status: raw.status,
        code: (!raw.code.is_empty()).then(|| raw.code.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        for (i, p) in PATTERNS.iter().enumerate() {
            assert!(Regex::new(p).is_ok(), "pattern {i} does not compile: {p}");
        }
    }
}
