//! The deterministic message classifier (`src/core/agent/classifier.ts`):
//! keyword heuristics that tag a message `casual`, `task` (with a topic that
//! names a worker role), `approval` or `ambiguous`, score its complexity, and
//! pick the chat/work-split `outputMode`. Patterns are the Node `RegExp`
//! literals run by `regress`, so word boundaries, case folding and the
//! keyword tie-break behave as in Node. `tests/agent_service.rs` checks a
//! corpus against the Node classifier.

use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use crate::text::JsRegex;

/// `MessageClassification` as the classifier returns it.
#[derive(Debug, Clone, PartialEq)]
pub struct Classification {
    /// `casual`, `task`, `approval` or `ambiguous` (the service also answers
    /// with `casual` / `approval` for commands and approval replies).
    pub kind: &'static str,
    pub confidence: f64,
    /// `simple`, `moderate` or `complex`.
    pub complexity: Option<&'static str>,
    /// The worker role the task belongs to.
    pub topic: Option<&'static str>,
    /// `inline` or `file`.
    pub output_mode: Option<&'static str>,
}

impl Classification {
    /// A fixed answer (`{ type, confidence }`), as the service's command and
    /// failure paths build it.
    #[must_use]
    pub const fn fixed(kind: &'static str, confidence: f64) -> Self {
        Self {
            kind,
            confidence,
            complexity: None,
            topic: None,
            output_mode: None,
        }
    }

    /// The JSON Node sends, in its key order.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.kind));
        m.insert("confidence".into(), js_number(self.confidence));
        if let Some(c) = self.complexity {
            m.insert("complexity".into(), json!(c));
        }
        if let Some(t) = self.topic {
            m.insert("topic".into(), json!(t));
        }
        if let Some(o) = self.output_mode {
            m.insert("outputMode".into(), json!(o));
        }
        Value::Object(m)
    }
}

/// A JS number as `JSON.stringify` writes it: integral values without `.0`.
#[must_use]
pub fn js_number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9_007_199_254_740_992.0 {
        // ponytail: exact below 2^53, the only range a confidence or count reaches.
        #[allow(clippy::cast_possible_truncation)]
        return json!(n as i64);
    }
    json!(n)
}

fn re(pattern: &str, flags: &str) -> JsRegex {
    JsRegex::new(pattern, flags)
}

static CASUAL_PATTERNS: LazyLock<Vec<JsRegex>> = LazyLock::new(|| {
    [
        r"^(hi|hello|hey|greetings|good\s*(morning|afternoon|evening)|howdy|sup)\b",
        r"^(thanks|thank\s*you|thx|cheers)\b",
        r"^(bye|goodbye|see\s*you|later|cya)\b",
        r"^(how\s*are\s*you|what'?s\s*up|how'?s\s*it\s*going)",
        r"^(yes|no|ok|okay|sure|nope|yep|yeah)\b",
        r"^what\s+is\s+the\s+\w+\s+of\b",
        r"^(can you|could you)\s+(explain|tell|clarify)",
        r"\b(more detail|elaborate|clarify)\b",
        r"^who\s+(am\s+i|are\s+you)\b",
        r"^what\s+(do\s+you\s+know\s+about\s+me|is\s+my\s+name)\b",
        r"^(what\s+time|what\s+day|what\s+date|what'?s\s+the\s+(time|date|day))\b",
        r"^\s*(what\s+is\s+|what'?s\s+|how\s+much\s+is\s+)?\d[\d\s+\-*/×÷.()]*\??\s*$",
        r#"^(say|repeat|tell\s+me)\s+(the\s+word|"|')"#,
        r"^(define|what\s+does)\s+\w+\s+(mean|stand\s+for)",
    ]
    .iter()
    .map(|p| re(p, "i"))
    .collect()
});

const TASK_KEYWORDS: &[(&str, &[&str])] = &[
    (
        "coding",
        &[
            "implement",
            "implementation",
            "write code",
            "develop",
            "program",
            "refactor",
            "fix bug",
            "fix the bug",
            "debug",
            "add feature",
            "api endpoint",
            "frontend",
            "backend",
            "component",
            "function",
            "class",
            "module",
            "unit test",
            "test suite",
            "webpack",
            "typescript",
            "javascript",
            "python",
            "python script",
            "matplotlib",
            "rust",
            "java",
            "css",
            "html",
            "react",
            "next.js",
            "vue",
            "angular",
            "npm",
            "package.json",
            "commit the",
            "pull request",
            "merge request",
            "git status",
            "git diff",
            "git log",
            "git push",
            "git commit",
        ],
    ),
    (
        "research",
        &[
            "research",
            "investigate",
            "summary",
            "find out",
            "look up",
            "search for",
            "search the web",
            "search online",
            "web search",
            "compare",
            "evaluate",
            "how does",
            "why does",
            "summarize",
            "assess",
            "benchmark",
            "survey",
            "learn about",
            "study",
            "explore",
            "alternatives",
            "best practices",
            "design pattern",
            "pros and cons",
            "scrape",
            "hacker news",
            "front page",
            "top stories",
            "open github",
            "open http",
            "latest release",
            "release notes",
            "latest version",
            "tell me about",
            "features of",
        ],
    ),
    (
        "devops",
        &[
            "docker",
            "dockerfile",
            "container",
            "kubernetes",
            "k8s",
            "ci/cd",
            "pipeline",
            "github actions",
            "deploy",
            "deployment",
            "nginx",
            "reverse proxy",
            "ssl",
            "tls",
            "load balancer",
            "infrastructure",
            "terraform",
            "ansible",
            "helm",
            "server",
            "cluster",
            "scaling",
            "auto-scaling",
            "monitoring",
            "grafana",
            "prometheus",
        ],
    ),
    (
        "security",
        &[
            "security",
            "vulnerability",
            "vulnerabilities",
            "audit",
            "owasp",
            "penetration",
            "threat model",
            "sql injection",
            "xss",
            "csrf",
            "authentication flow",
            "access control",
            "encryption",
            "security review",
            "cve",
            "exploit",
            "hardening",
        ],
    ),
    (
        "review",
        &[
            "review the changes",
            "review the change",
            "review the diff",
            "review the code",
            "review the pr",
            "review this pr",
            "review the pull request",
            "review this pull request",
            "review of this pull request",
            "review of the pull request",
            "code review",
            "pr review",
            "against our guidelines",
            "against the guidelines",
            "repo guidelines",
            "coding guidelines",
            "project guidelines",
            "style guidelines",
            "compliance review",
            "review against",
        ],
    ),
    (
        "qa",
        &[
            "qa",
            "qa/validate",
            "qa validate",
            "validate",
            "validate wiring",
            "validate pipeline",
            "validate artifact",
            "artifacts_toolbox__validate",
            "run tests",
            "run the tests",
            "test suite",
            "unit tests",
            "integration tests",
            "e2e tests",
            "verify",
            "verification",
            "sanity check",
            "sanity-check",
        ],
    ),
    (
        "data",
        &[
            "database schema",
            "data model",
            "data pipeline",
            "etl",
            "sql query",
            "migration",
            "row-level security",
            "multi-tenant",
            "data warehouse",
            "analytics",
            "data engineering",
            "postgresql",
            "mysql",
            "mongodb",
            "redis schema",
            "live artifact",
            "create artifact",
            "dashboard",
            "rss feed",
            "data source",
            "hosted dashboard",
            "news feed",
            "artifact toolbox",
            "toolbox tool",
            "art_collect",
            "art_widget",
            "art_transform",
            "art_export",
            "artifacts_toolbox__list",
            "artifacts_toolbox__describe",
            "artifacts_toolbox__search",
            "describe artifact",
            "list artifact tools",
            "list the artifact",
            "artifact tools",
            "create a dashboard",
            "create a artifact",
            "create an artifact",
            "dashboard artifact",
            "pie chart",
            "bar chart",
            "line chart",
            "csv export",
            "export csv",
            "label count",
            "label-count",
            "group by label",
        ],
    ),
    (
        "writing",
        &[
            "documentation",
            "api documentation",
            "write docs",
            "readme",
            "technical writing",
            "user guide",
            "tutorial",
            "write a report",
            "changelog",
            "write comprehensive",
            "write detailed",
            "error codes",
        ],
    ),
    (
        "architecture",
        &[
            "architecture",
            "system design",
            "design the system",
            "requirements",
            "technical specification",
            "component diagram",
            "data flow",
            "api contract",
            "adr",
            "architecture decision",
            "design document",
            "system architecture",
            "microservices",
            "monolith",
            "event-driven",
        ],
    ),
    (
        "design",
        &[
            "ui design",
            "ux design",
            "user interface",
            "user experience",
            "accessibility",
            "color contrast",
            "typography",
            "wireframe",
            "mockup",
            "prototype",
            "landing page design",
            "responsive design",
        ],
    ),
    (
        "finance",
        &[
            "cost-benefit",
            "budget",
            "financial analysis",
            "pricing",
            "roi",
            "cost analysis",
            "billing",
            "invoice",
            "revenue",
            "cost comparison",
            "cost optimization",
            "analyze the cost",
            "migrating from",
            "migrate from",
        ],
    ),
    (
        "communication",
        &[
            "email",
            "gmail",
            "inbox",
            "mail",
            "send email",
            "read email",
            "calendar",
            "meeting",
            "appointment",
            "event",
            "contacts",
            "address book",
            "drive",
            "docs",
            "sheets",
            "slides",
            "google docs",
            "outlook",
            "office 365",
            "microsoft 365",
            "compose",
            "reply",
            "forward",
            "draft",
            "call me",
            "phone call",
            "ring me",
            "dial",
            "voice call",
            "call at",
            "call to",
            "make a call",
            "give me a call",
        ],
    ),
    (
        "automation",
        &[
            "schedule",
            "scheduled task",
            "recurring task",
            "cron",
            "hook",
            "create a task",
            "create a schedule",
            "every day",
            "every morning",
            "every hour",
            "daily task",
            "weekly task",
            "automate",
            "automation",
            "remind me",
            "alert me",
            "send me every",
            "cron job",
            "when an agent",
            "event-triggered",
            "trigger",
        ],
    ),
    (
        "general",
        &[
            "run",
            "execute",
            "check",
            "update",
            "clean",
            "organize",
            "notify",
            "track",
            "manage",
            "generate",
            "convert",
            "transform",
            "parse",
            "process",
            "extract",
            "list",
            "show me",
            "what are",
            "what experts",
            "what tools",
            "mcp",
            "available",
            "connected",
            "channels",
            "upload",
            "document",
            "knowledge base",
            "send a message",
            "send message",
            "telegram",
            "slack",
            "discord",
            "mattermost",
            "screenshot",
            "take a screenshot",
            "browser",
            "my browser",
            "tabs",
            "open tabs",
        ],
    ),
];

/// A single-word keyword as `new RegExp(`\\b${keyword}\\b`, 'i')`.
static KEYWORD_RES: LazyLock<Vec<Vec<Option<JsRegex>>>> = LazyLock::new(|| {
    TASK_KEYWORDS
        .iter()
        .map(|(_, kws)| {
            kws.iter()
                .map(|kw| (!kw.contains(' ')).then(|| re(&format!(r"\b{kw}\b"), "i")))
                .collect()
        })
        .collect()
});

static APPROVAL_PATTERNS: LazyLock<Vec<JsRegex>> = LazyLock::new(|| {
    [
        r"^(approve|yes|go\s*ahead|proceed|confirm|accept|lgtm|ship\s*it)\b",
        r"^(deny|reject|no|stop|cancel|abort|don'?t)\b",
    ]
    .iter()
    .map(|p| re(p, "i"))
    .collect()
});

static DOC_AUTHORING: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        r"\b(write|draft|compose|create|generate|make|produce|put together|prepare)\b[^.?!\n]{0,40}\b(poems?|stor(?:y|ies)|essays?|letters?|cover letter|reports?|proposals?|plans?|documents?|docs?|readme|articles?|blog ?posts?|blog|posts?|specs?|specifications?|summary|outline|scripts?|songs?|memos?|resumes?|cv|guides?|tutorials?|changelog|emails?|newsletters?|press release|speech|bio|biography|chapters?|whitepapers?)\b",
        "i",
    )
});

static WS: LazyLock<JsRegex> = LazyLock::new(|| re(r"\s+", "g"));
static SENTENCE: LazyLock<JsRegex> = LazyLock::new(|| re(r"[.!?]+", "g"));
static CODE_BLOCK: LazyLock<JsRegex> = LazyLock::new(|| re("```", ""));
static MULTI_PART: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        r"\b(and also|additionally|then|after that|as well as|plus|moreover)\b",
        "i",
    )
});
static COMPLEX_VERBS: LazyLock<JsRegex> = LazyLock::new(|| {
    re(
        r"\b(analyze|compare|design|architect|implement|refactor|optimize|debug|migrate|integrate)\b",
        "i",
    )
});
static GREETING: LazyLock<JsRegex> =
    LazyLock::new(|| re(r"^(hi|hello|hey|thanks|bye|yes|no|ok|help)\b", "i"));
static STRIP: LazyLock<Vec<JsRegex>> = LazyLock::new(|| {
    [
        (r"```[\s\S]*?```", "g"),
        (r"<(script|style)\b[\s\S]*?<\/\1>", "gi"),
        (r"```[\s\S]*?(\n\s*\n|$)", "g"),
        (r"<(script|style)\b[\s\S]*?(\n\s*\n|$)", "gi"),
        (r"<\/?[a-z!][^>]*>", "gi"),
        (r"`[^`]*`", "g"),
    ]
    .iter()
    .map(|(p, f)| re(p, f))
    .collect()
});

/// `s.split(/\s+/).length`.
fn split_count(s: &str) -> usize {
    WS.find_all(s).len() + 1
}

fn score_complexity(message: &str) -> &'static str {
    let words = split_count(message);
    // `message.split(/[.!?]+/).filter(Boolean).length`
    let mut sentences = 0;
    let mut at = 0;
    for m in SENTENCE.find_all(message) {
        sentences += usize::from(m.start() > at);
        at = m.end();
    }
    sentences += usize::from(at < message.len());
    let score = usize::from(words > 50)
        + usize::from(words > 150)
        + usize::from(sentences > 3)
        + usize::from(CODE_BLOCK.test(message))
        + usize::from(MULTI_PART.test(message))
        + usize::from(COMPLEX_VERBS.test(message));
    match score {
        0 | 1 => "simple",
        2 | 3 => "moderate",
        _ => "complex",
    }
}

/// `classifyMessage`: the classification with the chat/work-split
/// `outputMode` default.
#[must_use]
pub fn classify_message(message: &str) -> Classification {
    let mut c = classify_base(message);
    c.output_mode = Some(if DOC_AUTHORING.test(message) {
        "file"
    } else {
        "inline"
    });
    c
}

fn simple(kind: &'static str, confidence: f64) -> Classification {
    Classification {
        complexity: Some("simple"),
        ..Classification::fixed(kind, confidence)
    }
}

fn classify_base(message: &str) -> Classification {
    // Pasted code and backticked identifiers are payload, not intent.
    let stripped = STRIP
        .iter()
        .fold(message.to_owned(), |s, r| r.replace_all(&s, |_| " ".into()));
    let normalized = crate::text::js_trim(&stripped).to_lowercase();
    let complexity = score_complexity(message);

    if APPROVAL_PATTERNS.iter().any(|p| p.test(&normalized)) {
        return simple("approval", 0.9);
    }

    let word_count = split_count(&normalized);
    let authoring = DOC_AUTHORING.test(&normalized);
    if !authoring
        && CASUAL_PATTERNS.iter().any(|p| p.test(&normalized))
        && (!GREETING.test(&normalized) || word_count <= 5)
    {
        return simple("casual", 0.9);
    }
    // Node loops the casual patterns and returns at the first one that
    // qualifies; every match qualifies the same way (the greeting rule does
    // not depend on which pattern matched), so `any` is the same test.

    if !authoring
        && word_count <= 6
        && !TASK_KEYWORDS
            .iter()
            .flat_map(|(_, kws)| kws.iter())
            .any(|kw| normalized.contains(kw))
    {
        return simple("casual", 0.6);
    }

    let mut best: Option<&'static str> = None;
    let mut best_score = 0.0_f64;
    let mut best_pos = usize::MAX;
    for ((category, keywords), res) in TASK_KEYWORDS.iter().zip(KEYWORD_RES.iter()) {
        let mut score = 0.0_f64;
        let mut first = usize::MAX;
        for (kw, single) in keywords.iter().zip(res) {
            let at = match single {
                None => normalized.find(kw).inspect(|_| score += 1.5),
                Some(r) => r.find(&normalized).map(|m| {
                    score += 1.0;
                    m.start()
                }),
            };
            if let Some(at) = at {
                first = first.min(at);
            }
        }
        #[allow(clippy::float_cmp)] // sums of 1 and 1.5: exact in f64, as in JS
        if score > best_score || (score == best_score && score > 0.0 && first < best_pos) {
            best_score = score;
            best = Some(category);
            best_pos = first;
        }
    }

    if let Some(topic) = best {
        if best_score >= 1.5 {
            return Classification {
                kind: "task",
                confidence: (best_score / 4.0).min(1.0),
                complexity: Some(complexity),
                topic: Some(topic),
                output_mode: None,
            };
        }
        #[allow(clippy::float_cmp)]
        if best_score == 1.0 {
            if !authoring && word_count <= 2 {
                return simple("casual", 0.8);
            }
            return Classification {
                kind: "task",
                confidence: 0.4,
                complexity: Some(complexity),
                topic: Some(topic),
                output_mode: None,
            };
        }
    }
    Classification {
        kind: "ambiguous",
        confidence: 0.2,
        complexity: Some(complexity),
        topic: None,
        output_mode: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        let all = CASUAL_PATTERNS
            .iter()
            .chain(APPROVAL_PATTERNS.iter())
            .chain(STRIP.iter())
            .chain(KEYWORD_RES.iter().flatten().flatten())
            .chain([
                &*DOC_AUTHORING,
                &*WS,
                &*SENTENCE,
                &*MULTI_PART,
                &*COMPLEX_VERBS,
                &*GREETING,
            ]);
        for r in all {
            assert!(r.compiled());
        }
    }

    #[test]
    fn the_recorded_turn_classifies_as_in_node() {
        assert_eq!(
            classify_message("Reply with just the word \"ok\".").to_json(),
            json!({"type": "task", "confidence": 0.4, "complexity": "simple", "topic": "communication", "outputMode": "inline"})
        );
        assert_eq!(js_number(1.0), json!(1));
    }
}
