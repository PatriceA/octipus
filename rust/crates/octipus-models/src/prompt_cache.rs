//! Prompt-cache markers and keys, ported from `providers/prompt-cache.ts`,
//! `providers/prompt-cache-key.ts`, `providers/tool-search.ts` and
//! `cacheAffinityKey` in `providers/usage.ts`.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::js;

/// Node's `cachePolicy` (`CompletionOptions.cachePolicy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePolicy {
    Default,
    Off,
    Session,
}

/// Who paces a conversation's requests (Node's `CachePacing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CachePacing {
    Human,
    Machine,
}

/// Lifetimes of the two breakpoint tiers: `Some("1h")` or the 5-minute default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheTtls {
    pub prefix: Option<&'static str>,
    pub history: Option<&'static str>,
}

/// Node's `cacheTtlsFor`.
pub(crate) fn cache_ttls_for(
    policy: Option<CachePolicy>,
    pacing: Option<CachePacing>,
) -> CacheTtls {
    if policy == Some(CachePolicy::Session) {
        return CacheTtls {
            prefix: Some("1h"),
            history: Some("1h"),
        };
    }
    CacheTtls {
        prefix: (pacing == Some(CachePacing::Human)).then_some("1h"),
        history: None,
    }
}

/// Node's `cacheControl`: one `cache_control` marker.
pub(crate) fn cache_control(ttl: Option<&str>) -> Value {
    match ttl {
        Some(ttl) => json!({ "type": "ephemeral", "ttl": ttl }),
        None => json!({ "type": "ephemeral" }),
    }
}

static VOLATILE_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\n\nCURRENT DATE ?&? ?/?\s?TIME")
        .unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

/// Node's `splitVolatileSystem`: the stable prefix before the date block and
/// the volatile rest. `None` when nothing is cacheable.
pub(crate) fn split_volatile_system(system: &str) -> Option<(&str, &str)> {
    match VOLATILE_MARKER.find(system) {
        None if js::trim(system).is_empty() => None,
        None => Some((system, "")),
        Some(m) if m.start() == 0 => None,
        Some(m) => Some((&system[..m.start()], &system[m.start()..])),
    }
}

/// Node's `buildCachedBlocks`. `shared_end` is a UTF-16 offset (JavaScript `length`).
pub(crate) fn build_cached_blocks(
    split: (&str, &str),
    ttl: Option<&str>,
    shared_end: Option<usize>,
) -> Vec<Value> {
    let (stable, volatile) = split;
    let text = |t: &str| json!({ "type": "text", "text": t, "cache_control": cache_control(ttl) });
    let mut blocks = match shared_end {
        Some(end) if end > 0 && end < js::utf16_len(stable) => {
            let at = js::utf16_to_byte(stable, end);
            vec![text(&stable[..at]), text(&stable[at..])]
        }
        _ => vec![text(stable)],
    };
    if !volatile.is_empty() {
        blocks.push(json!({ "type": "text", "text": volatile }));
    }
    blocks
}

static ANTHROPIC_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|/)anthropic/").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

/// Node's `isAnthropicFamily`: the model routes to an Anthropic upstream.
#[must_use]
pub fn is_anthropic_family(model: &str) -> bool {
    model.to_lowercase().contains("claude") || ANTHROPIC_PATH.is_match(model)
}

/// Node's `applyAnthropicCacheControl` on OpenAI-shaped messages: the first
/// splittable system message (and the last of its run) and the newest settled
/// history turn get breakpoints. Returns whether a system breakpoint was set.
pub(crate) fn apply_anthropic_cache_control(
    messages: &mut [Value],
    conversation: bool,
    history: Option<bool>,
    ttls: CacheTtls,
) -> bool {
    let mark = |msg: &mut Value| -> bool {
        if msg["role"] != "system" {
            return false;
        }
        let Some(blocks) = msg["content"]
            .as_str()
            .and_then(split_volatile_system)
            .map(|split| build_cached_blocks(split, ttls.prefix, None))
        else {
            return false;
        };
        msg["content"] = Value::Array(blocks);
        true
    };
    let first = messages.iter_mut().position(mark);
    if let Some(first) = first {
        let mut last = first;
        while last + 1 < messages.len() && messages[last + 1]["role"] == "system" {
            last += 1;
        }
        if last > first {
            mark(&mut messages[last]);
        }
    }
    if history != Some(false) {
        let skip = if conversation { 1 } else { 2 };
        let end = messages.len().saturating_sub(skip - 1);
        let marker = cache_control(ttls.history);
        for msg in messages[..end].iter_mut().rev() {
            if msg["role"] == "system" {
                continue;
            }
            if let Some(text) = msg["content"].as_str() {
                msg["content"] = json!([{ "type": "text", "text": text, "cache_control": marker }]);
                break;
            }
            if let Some(last) = msg["content"].as_array_mut().and_then(|a| a.last_mut()) {
                last["cache_control"] = marker;
                break;
            }
        }
    }
    first.is_some()
}

/// Lowercase hex SHA-256 (Node's `createHash('sha256')...digest('hex')`).
pub(crate) fn sha256_hex(text: &str) -> String {
    use std::fmt::Write as _;
    Sha256::digest(text.as_bytes())
        .iter()
        .fold(String::with_capacity(64), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

/// Node's `cacheAffinityKey`: a hashed per-conversation routing key, or
/// `None` without a session.
#[must_use]
pub fn cache_affinity_key(
    session_id: Option<&str>,
    user_id: Option<&str>,
    scope: Option<&str>,
) -> Option<String> {
    let session = session_id.filter(|s| !s.is_empty())?;
    let scope = scope
        .filter(|s| !s.is_empty())
        .map(|s| format!(":{s}"))
        .unwrap_or_default();
    let digest = sha256_hex(&format!("{}:{session}{scope}", user_id.unwrap_or("")));
    Some(format!("octi-{}", &digest[..32]))
}

// ── OpenAI `prompt_cache_key` (prompt-cache-key.ts) ─────────────────────

/// `OpenAI`'s guidance: about this many requests a minute per key.
pub const REQUESTS_PER_MINUTE_PER_KEY: usize = 15;
const WINDOW_MS: u64 = 60_000;
const SHRINK_HOLD_MS: u64 = 10 * 60_000;
const MAX_PARTITIONS: usize = 64;
const MAX_FAMILIES: usize = 512;

/// Node's `scopeKind`: the agent kind a cache scope names, without its generation.
#[must_use]
pub fn scope_kind(cache_scope: Option<&str>) -> &str {
    match cache_scope {
        None | Some("") => "root",
        Some(s) if s.starts_with("child:") => s,
        Some(s) => s.split(':').next().unwrap_or(s),
    }
}

struct Family {
    hits: VecDeque<u64>,
    partitions: usize,
    changed_at: u64,
}

/// Node's `CacheKeyPartitioner`: one `prompt_cache_key` per prefix family
/// (model, agent kind, tool names), split into power-of-two session buckets
/// only above `OpenAI`'s per-key rate.
pub struct CacheKeyPartitioner {
    /// Least recently used first.
    families: Vec<(String, Family)>,
    now: Box<dyn Fn() -> u64 + Send>,
}

impl std::fmt::Debug for CacheKeyPartitioner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheKeyPartitioner")
            .field("families", &self.families.len())
            .finish_non_exhaustive()
    }
}

impl Default for CacheKeyPartitioner {
    fn default() -> Self {
        Self::new(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        })
    }
}

impl CacheKeyPartitioner {
    /// A partitioner reading the time (milliseconds) from `now`.
    #[must_use]
    pub fn new(now: impl Fn() -> u64 + Send + 'static) -> Self {
        Self {
            families: Vec::new(),
            now: Box::new(now),
        }
    }

    /// The key for one request, counted toward its family's rate; `None`
    /// without a session.
    pub fn key(
        &mut self,
        model: &str,
        session_id: Option<&str>,
        user_id: Option<&str>,
        cache_scope: Option<&str>,
        tool_names: &[&str],
    ) -> Option<String> {
        let session = session_id.filter(|s| !s.is_empty())?;
        let family = sha256_hex(&format!(
            "{model}\n{}\n{}",
            scope_kind(cache_scope),
            tool_names.join(",")
        ))[..24]
            .to_owned();
        let partitions = self.record(&family);
        let bucket = if partitions == 1 {
            0
        } else {
            let head = &sha256_hex(&format!("{}:{session}", user_id.unwrap_or("")))[..8];
            usize::from_str_radix(head, 16).unwrap_or(0) % partitions
        };
        Some(if bucket == 0 {
            format!("octi-{family}")
        } else {
            format!("octi-{family}-{bucket}")
        })
    }

    fn record(&mut self, family: &str) -> usize {
        let now = (self.now)();
        let state = if let Some(i) = self.families.iter().position(|(k, _)| k == family) {
            self.families.remove(i).1
        } else {
            if self.families.len() >= MAX_FAMILIES {
                self.drop_idle(now);
            }
            Family {
                hits: VecDeque::new(),
                partitions: 1,
                changed_at: now,
            }
        };
        self.families.push((family.to_owned(), state));
        let Some((_, state)) = self.families.last_mut() else {
            return 1;
        };
        state.hits.push_back(now);
        while state.hits.front().is_some_and(|&t| t + WINDOW_MS <= now) {
            state.hits.pop_front();
        }
        let wanted = state
            .hits
            .len()
            .div_ceil(REQUESTS_PER_MINUTE_PER_KEY)
            .next_power_of_two()
            .min(MAX_PARTITIONS);
        if wanted > state.partitions {
            state.partitions = wanted;
            state.changed_at = now;
        } else if wanted < state.partitions && now - state.changed_at >= SHRINK_HOLD_MS {
            state.partitions = wanted.max(state.partitions / 2);
            state.changed_at = now;
        }
        state.partitions
    }

    fn drop_idle(&mut self, now: u64) {
        self.families.retain(|(_, s)| {
            now.saturating_sub(s.hits.back().copied().unwrap_or(0)) <= SHRINK_HOLD_MS
        });
        if self.families.len() >= MAX_FAMILIES {
            self.families.remove(0);
        }
    }
}

static SHARED_PARTITIONER: LazyLock<Mutex<CacheKeyPartitioner>> =
    LazyLock::new(|| Mutex::new(CacheKeyPartitioner::default()));

/// Node's `promptCacheKey`: the process-wide partitioner's key.
#[must_use]
pub fn prompt_cache_key(
    model: &str,
    session_id: Option<&str>,
    user_id: Option<&str>,
    cache_scope: Option<&str>,
    tool_names: &[&str],
) -> Option<String> {
    SHARED_PARTITIONER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .key(model, session_id, user_id, cache_scope, tool_names)
}

// ── Anthropic tool search (tool-search.ts) ──────────────────────────────

/// Drop replayed tool-search blocks from assistant turns (a turn of nothing
/// but search blocks keeps them).
pub(crate) fn without_search_blocks(messages: &mut [Value]) {
    for m in messages.iter_mut().filter(|m| m["role"] == "assistant") {
        let Some(blocks) = m["content"].as_array() else {
            continue;
        };
        let kept: Vec<Value> = blocks
            .iter()
            .filter(|b| {
                !matches!(
                    b["type"].as_str(),
                    Some("server_tool_use" | "tool_search_tool_result")
                )
            })
            .cloned()
            .collect();
        if !kept.is_empty() && kept.len() != blocks.len() {
            m["content"] = Value::Array(kept);
        }
    }
}

/// Mark `deferred` tools `defer_loading` and put the search tool first.
pub(crate) fn with_tool_search(tools: Vec<Value>, deferred: &[String]) -> Vec<Value> {
    let mut out =
        vec![json!({ "type": "tool_search_tool_bm25_20251119", "name": "tool_search_tool_bm25" })];
    out.extend(tools.into_iter().map(|mut t| {
        if t["name"]
            .as_str()
            .is_some_and(|n| deferred.iter().any(|d| d == n))
        {
            t["defer_loading"] = Value::Bool(true);
        }
        t
    }));
    out
}

/// `OpenRouter`'s `stickyProviders`: `model::conversation` → the upstream that
/// served it, least recently used first, capped at 500.
static STICKY_PROVIDERS: LazyLock<Mutex<Vec<(String, String)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
const STICKY_MAX: usize = 500;

pub(crate) fn pinned_provider(key: &str) -> Option<String> {
    STICKY_PROVIDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, p)| p.clone())
}

pub(crate) fn remember_provider(key: Option<&str>, provider: Option<&str>) {
    let (Some(key), Some(provider)) = (key, provider.filter(|p| !p.is_empty())) else {
        return;
    };
    let mut map = STICKY_PROVIDERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    map.retain(|(k, _)| k != key);
    map.push((key.to_owned(), provider.to_owned()));
    if map.len() > STICKY_MAX {
        map.remove(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn split_and_blocks() {
        assert_eq!(split_volatile_system("  "), None);
        assert_eq!(split_volatile_system("\n\nCURRENT DATE/TIME x"), None);
        assert_eq!(
            split_volatile_system("a\n\nCURRENT DATE/TIME x"),
            Some(("a", "\n\nCURRENT DATE/TIME x"))
        );
        let blocks = build_cached_blocks(("ab😀cd", "v"), Some("1h"), Some(4));
        assert_eq!(blocks[0]["text"], "ab😀");
        assert_eq!(blocks[1]["text"], "cd");
        assert_eq!(blocks[2], json!({ "type": "text", "text": "v" }));
    }

    #[test]
    fn family_heuristic() {
        assert!(is_anthropic_family("anthropic/claude-x"));
        assert!(is_anthropic_family("ANTHROPIC/x"));
        assert!(!is_anthropic_family("anthropic-gateway/llama"));
    }

    #[test]
    fn history_breakpoint_walks_past_call_only_turns() {
        let mut msgs = vec![
            json!({ "role": "system", "content": "stable\n\nCURRENT DATE/TIME now" }),
            json!({ "role": "user", "content": "q" }),
            json!({ "role": "assistant", "content": null, "tool_calls": [] }),
            json!({ "role": "tool", "content": "r" }),
        ];
        let ttls = cache_ttls_for(None, None);
        assert!(apply_anthropic_cache_control(&mut msgs, false, None, ttls));
        assert_eq!(msgs[1]["content"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(msgs[3]["content"], "r");
    }

    #[test]
    fn affinity_key_is_stable() {
        assert_eq!(cache_affinity_key(None, Some("u"), None), None);
        let a = cache_affinity_key(Some("s"), Some("u"), Some("root"));
        assert_eq!(a.as_deref().map(str::len), Some(37));
        assert_ne!(a, cache_affinity_key(Some("s"), Some("u"), None));
    }

    fn clock() -> (Arc<AtomicU64>, impl Fn() -> u64 + Send + 'static) {
        let t = Arc::new(AtomicU64::new(1_000_000));
        let r = t.clone();
        (t, move || r.load(Ordering::SeqCst))
    }

    const TOOLS: &[&str] = &["filesystem__read_file", "shell__run"];

    /// prompt-cache-key.test.ts
    #[test]
    fn families_and_partitions() {
        let (_, now) = clock();
        let mut p = CacheKeyPartitioner::new(now);
        let a = p
            .key("gpt-5.6", Some("s1"), Some("u1"), Some("root:g1"), TOOLS)
            .unwrap();
        assert!(a.starts_with("octi-") && a.len() == 29);
        assert_eq!(
            p.key("gpt-5.6", Some("s2"), Some("u2"), Some("root:g1"), TOOLS)
                .unwrap(),
            a
        );
        assert_eq!(
            p.key("gpt-5.6", Some("s1"), None, Some("root:g2"), TOOLS)
                .unwrap(),
            a
        );
        assert_ne!(
            p.key("gpt-5.5", Some("s1"), None, Some("root:g1"), TOOLS)
                .unwrap(),
            a
        );
        assert_ne!(
            p.key("gpt-5.6", Some("s1"), None, Some("child:research"), TOOLS)
                .unwrap(),
            a
        );
        assert_ne!(
            p.key(
                "gpt-5.6",
                Some("s1"),
                None,
                Some("root:g1"),
                &["shell__run", "filesystem__read_file"]
            )
            .unwrap(),
            a
        );
        assert_eq!(p.key("gpt-5.6", None, None, None, TOOLS), None);
        for (scope, kind) in [
            (None, "root"),
            (Some("root:abc"), "root"),
            (Some("child:research"), "child:research"),
            (Some("companion:owner:g"), "companion"),
            (Some("briefing:g"), "briefing"),
        ] {
            assert_eq!(scope_kind(scope), kind);
        }
    }

    #[test]
    fn a_quiet_minute_does_not_reshuffle_a_long_quiet_does() {
        let (t, now) = clock();
        let mut p = CacheKeyPartitioner::new(now);
        let key = |p: &mut CacheKeyPartitioner, s: &str| {
            p.key("gpt-5.6", Some(s), None, Some("root:g1"), TOOLS)
                .unwrap()
        };
        for i in 0..REQUESTS_PER_MINUTE_PER_KEY * 2 - 1 {
            key(&mut p, &format!("s{i}"));
        }
        let busy = key(&mut p, "s3");
        assert!(
            busy.rsplit('-')
                .next()
                .is_some_and(|b| b.parse::<u32>().is_ok())
        );
        t.fetch_add(2 * 60_000, Ordering::SeqCst);
        assert_eq!(key(&mut p, "s3"), busy);
        t.fetch_add(10 * 60_000, Ordering::SeqCst);
        assert_eq!(key(&mut p, "s3").len(), 29);
    }
}
