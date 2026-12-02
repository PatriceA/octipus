//! Node's `safeRegExp` (`src/utils/sanitize.ts`) over a flagless JavaScript
//! `RegExp`, shared by the permission conditions and `search_files`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use rquickjs::{Context, Function, Runtime};

/// libregexp polls the interrupt handler every 10 000 backtracking steps:
/// one `test` may take about 1M steps, fancy-regex's old default limit.
const BUDGET_POLLS: u32 = 100;

/// Node's `safeRegExp` and a pattern cache, in `QuickJS`'s own JavaScript.
const PRELUDE: &str = r"
const cache = new Map();
globalThis.safe = (p) => {
  if (p.length > 200) return false;
  if (/(\.\*){3,}/.test(p)) return false;
  if (/(\([^)]*\+[^)]*\))\1*\+/.test(p)) return false;
  try { new RegExp(p); return true; } catch { return false; }
};
globalThis.test = (p, s) => {
  let r = cache.get(p);
  if (!r) {
    if (cache.size >= 64) cache.clear();
    r = new RegExp(p);
    cache.set(p, r);
  }
  return r.test(s);
};
";

/// One `QuickJS` runtime per thread; its interrupt handler is the step budget.
struct Engine {
    ctx: Context,
    polls: Arc<AtomicU32>,
    _rt: Runtime,
}

impl Engine {
    fn new() -> Option<Self> {
        let rt = Runtime::new().ok()?;
        rt.set_memory_limit(32 << 20);
        rt.set_max_stack_size(1 << 20);
        let polls = Arc::new(AtomicU32::new(0));
        let counter = Arc::clone(&polls);
        rt.set_interrupt_handler(Some(Box::new(move || {
            counter.fetch_add(1, Ordering::Relaxed) >= BUDGET_POLLS
        })));
        let ctx = Context::full(&rt).ok()?;
        ctx.with(|ctx| ctx.eval::<(), _>(PRELUDE)).ok()?;
        Some(Self {
            ctx,
            polls,
            _rt: rt,
        })
    }

    /// `globalThis[name](pattern, subject)`; `None` when the step budget
    /// ran out (an uncatchable interrupt) or the engine failed.
    fn call(&self, name: &str, pattern: &str, subject: &str) -> Option<bool> {
        self.polls.store(0, Ordering::Relaxed);
        self.ctx.with(|ctx| {
            let result = ctx
                .globals()
                .get::<_, Function>(name)
                .and_then(|f| f.call::<_, bool>((pattern, subject)));
            if result.is_err() {
                drop(ctx.catch());
            }
            result.ok()
        })
    }
}

thread_local! {
    static ENGINE: Option<Engine> = Engine::new();
}

fn call(name: &str, pattern: &str, subject: &str) -> Option<bool> {
    ENGINE.with(|engine| engine.as_ref()?.call(name, pattern, subject))
}

/// A flagless JavaScript `RegExp`, run by `QuickJS`'s ECMAScript engine: pattern
/// and subject are UTF-16 code units (`.`, `\w`, `\d`, `\s`, `\b`, escaped
/// surrogates and quantifiers over astral characters behave as in Node;
/// Rust-only syntax such as `(?i)` is refused).
pub(crate) struct JsRegex(String);

impl JsRegex {
    /// `RegExp.prototype.test`, bounded: `None` once the match exceeds its
    /// backtracking budget, where Node would hang (`^(a|aa)+$` on `a…a!`).
    pub(crate) fn test(&self, subject: &str) -> Option<bool> {
        call("test", &self.0, subject)
    }
}

/// `safeRegExp`: `None` for a pattern over 200 UTF-16 units, with `.*`
/// three times in a row, with a repeated group that itself holds a `+`, or
/// invalid as a JavaScript `RegExp`. Fails closed if the guards themselves
/// exceed the budget.
pub(crate) fn safe_regexp(pattern: &str) -> Option<JsRegex> {
    call("safe", pattern, "")
        .filter(|ok| *ok)
        .map(|_| JsRegex(pattern.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_semantics() {
        let t = |p: &str, s: &str| safe_regexp(p).is_some_and(|r| r.test(s) == Some(true));
        assert!(!t(r"^\w+$", "é"));
        assert!(!t(r"^\d$", "٣"));
        assert!(!t("^.$", "😀"));
        assert!(t("^..$", "😀"));
        assert!(safe_regexp("(?i)a").is_none());
        assert!(safe_regexp(".*.*.*").is_none());
        assert!(safe_regexp("(a+)+").is_none());
        assert!(safe_regexp(&"a".repeat(201)).is_none());
        assert!(safe_regexp(&"a".repeat(200)).is_some());
        assert!(safe_regexp("(").is_none());
    }

    #[test]
    fn length_guard_counts_utf16_units() {
        for pattern in ["😀".repeat(100), format!("{}a", "😀".repeat(99))] {
            assert!(safe_regexp(&pattern).is_some(), "{pattern:?}");
        }
        for pattern in [format!("{}a", "😀".repeat(100)), "😀".repeat(101)] {
            assert!(safe_regexp(&pattern).is_none(), "{pattern:?}");
        }
    }

    #[test]
    fn tests_are_stateless_and_preserve_js_whitespace() {
        let regex = safe_regexp(r"^\s$").unwrap();
        for _ in 0..3 {
            assert_eq!(Some(true), regex.test("\u{feff}"));
            assert_eq!(Some(true), regex.test("\u{a0}"));
            assert_eq!(Some(false), regex.test("\u{85}"));
            assert_eq!(Some(false), regex.test(""));
        }
        let empty = safe_regexp("").unwrap();
        assert_eq!(Some(true), empty.test(""));
        assert_eq!(Some(true), empty.test("😀"));
    }

    #[test]
    fn escaped_surrogates_remain_separate_atoms() {
        for pattern in [r"^\uD83D\uDE00$", r"^\uD83D\uDE00{1}$"] {
            assert_eq!(Some(true), safe_regexp(pattern).unwrap().test("😀"));
        }
        assert_eq!(
            Some(false),
            safe_regexp(r"^[\uD83D\uDE00]$").unwrap().test("😀")
        );
        let escaped = safe_regexp(r"^\\uD83D\\uDE00$").unwrap();
        assert_eq!(Some(true), escaped.test(r"\uD83D\uDE00"));
        assert_eq!(Some(false), escaped.test("😀"));
        assert_eq!(Some(true), safe_regexp(r"^\u002a$").unwrap().test("*"));
    }

    #[test]
    fn catastrophic_backtracking_exhausts_the_budget() {
        let regex = safe_regexp("^(a|aa)+$").unwrap();
        let started = std::time::Instant::now();
        for n in [32, 64, 255] {
            assert_eq!(None, regex.test(&format!("{}!", "a".repeat(n))));
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        // The engine stays usable after an interrupted match.
        assert_eq!(Some(true), regex.test(&"a".repeat(255)));
        assert_eq!(Some(false), regex.test("a!"));
    }

    /// Opt-in measurement, with correctness checks but no flaky timing limit.
    #[test]
    #[ignore = "manual regex search microbenchmark"]
    fn benchmark_filename_matching() {
        let started = std::time::Instant::now();
        let mut matches = 0;
        for _ in 0..1_000 {
            let regex = safe_regexp(std::hint::black_box(r"^\uD83D\uDE00\.txt$")).unwrap();
            for name in ["A.txt", "é.txt", "٣.txt", "😀.txt"] {
                matches += usize::from(regex.test(std::hint::black_box(name)) == Some(true));
            }
        }
        assert_eq!(matches, 1_000);
        eprintln!(
            "1000 compilations, 4000 filename tests: {:?}",
            started.elapsed()
        );
    }
}
