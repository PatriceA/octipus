//! The hosted page documents of src/api/routes/artifact-pages.ts: the outer
//! chrome, the session entry page (entry-page.ts), the sandboxed embed and
//! their stylesheets (widget-render.ts, src/shared/inline-ui/theme.ts), plus
//! the per-IP token bucket the pages share (rate-limit.ts). Pure string
//! building; the route decides who sees what.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::Result;
use crate::csp::{CspInput, Network, build_embed_csp, embed_origin_sources};

/// For responses that are data, not pages: nothing loads, nothing runs, and
/// the document has an opaque origin.
pub const INERT_CSP: &str = "default-src 'none'; frame-ancestors 'none'; sandbox";

const FONT_TOKENS: &[(&str, &str)] = &[
    (
        "--octi-mono",
        "ui-monospace, SFMono-Regular, \"JetBrains Mono\", Menlo, Consolas, monospace",
    ),
    (
        "--octi-sans",
        "ui-sans-serif, system-ui, -apple-system, \"Segoe UI\", Roboto, \"Helvetica Neue\", Arial, sans-serif",
    ),
];

const LIGHT_TOKENS: &[(&str, &str)] = &[
    ("--octi-surface", "#fafaf9"),
    ("--octi-surface-container", "#f5f5f4"),
    ("--octi-surface-container-high", "#ececeb"),
    ("--octi-on-surface", "#1c1b1f"),
    ("--octi-on-surface-variant", "#49454f"),
    ("--octi-outline", "#d6d3d1"),
    ("--octi-outline-variant", "#e7e5e4"),
    ("--octi-primary", "#6750a4"),
    ("--octi-link", "#4f46e5"),
    ("--octi-error", "#b91c1c"),
    ("--octi-success", "#15803d"),
    ("--octi-warning", "#b45309"),
];

const DARK_OVERRIDES: &[(&str, &str)] = &[
    ("--octi-surface", "#1c1b1f"),
    ("--octi-surface-container", "#211f24"),
    ("--octi-surface-container-high", "#2b2930"),
    ("--octi-on-surface", "#e6e1e5"),
    ("--octi-on-surface-variant", "#cac4d0"),
    ("--octi-outline", "#49454f"),
    ("--octi-outline-variant", "#36343b"),
    ("--octi-link", "#a5b4fc"),
];

/// `tokenDeclarations`.
fn token_declarations<'a>(
    tokens: impl Iterator<Item = &'a (&'a str, &'a str)>,
    indent: &str,
) -> String {
    tokens
        .map(|(k, v)| format!("{indent}{k}: {v};"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `ARTIFACT_BASE_CSS`: the baseline stylesheet of every hosted page.
pub static ARTIFACT_BASE_CSS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "
:root {{
  color-scheme: light dark;
{}
}}
@media (prefers-color-scheme: dark) {{
  :root {{
{}
  }}
}}
{BASE_RULES}",
        token_declarations(LIGHT_TOKENS.iter().chain(FONT_TOKENS), "  "),
        token_declarations(DARK_OVERRIDES.iter(), "    "),
    )
});

const BASE_RULES: &str = "* { box-sizing: border-box; }
html, body { margin: 0; padding: 0; }
body {
  font-family: var(--octi-sans);
  font-size: 14px;
  line-height: 1.55;
  color: var(--octi-on-surface);
  background: var(--octi-surface);
  -webkit-font-smoothing: antialiased;
  -moz-osx-font-smoothing: grayscale;
}
h1, h2, h3, h4, h5, h6 { margin: 0 0 0.5em; font-weight: 600; line-height: 1.3; color: var(--octi-on-surface); }
h1 { font-size: 1.5rem; }
h2 { font-size: 1.25rem; }
h3 { font-size: 1.125rem; }
h4, h5, h6 { font-size: 1rem; }
p { margin: 0 0 1em; }
a { color: var(--octi-link); text-decoration: none; }
a:hover { text-decoration: underline; }
code, kbd, samp, pre { font-family: var(--octi-mono); font-size: 0.92em; }
code { background: var(--octi-surface-container); padding: 0.1em 0.35em; border-radius: 4px; }
pre {
  background: var(--octi-surface-container);
  padding: 12px 14px;
  border-radius: 6px;
  overflow-x: auto;
  border: 1px solid var(--octi-outline-variant);
}
pre code { background: transparent; padding: 0; }
table { border-collapse: collapse; width: 100%; margin: 0 0 1em; font-size: 0.92em; }
th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid var(--octi-outline-variant); }
th { font-weight: 600; color: var(--octi-on-surface-variant); background: var(--octi-surface-container); }
tbody tr:hover { background: var(--octi-surface-container); }
ul, ol { margin: 0 0 1em; padding-left: 1.5em; }
li { margin-bottom: 0.25em; }
hr { border: 0; border-top: 1px solid var(--octi-outline-variant); margin: 1.5em 0; }
blockquote {
  margin: 0 0 1em;
  padding: 0.5em 1em;
  border-left: 3px solid var(--octi-outline);
  color: var(--octi-on-surface-variant);
  background: var(--octi-surface-container);
}
img, svg, canvas { max-width: 100%; }
.aw-card, .octi-card {
  background: var(--octi-surface-container);
  border: 1px solid var(--octi-outline-variant);
  border-radius: 10px;
  padding: 16px;
}
.octi-page { max-width: 1200px; margin: 0 auto; padding: 24px; }
";

/// `ARTIFACT_OUTER_CSS`: the outer chrome's stylesheet.
pub static ARTIFACT_OUTER_CSS: LazyLock<String> = LazyLock::new(|| {
    format!(
        "
{}
.octi-outer {{ display: flex; flex-direction: column; min-height: 100vh; }}
.octi-outer-header {{
  position: sticky; top: 0; z-index: 10;
  display: flex; align-items: center; justify-content: space-between;
  padding: 12px 20px;
  background: var(--octi-surface-container);
  border-bottom: 1px solid var(--octi-outline-variant);
}}
.octi-outer-header h1 {{ font-size: 1.05rem; margin: 0; font-weight: 600; }}
.octi-outer-brand {{ font-size: 0.75rem; color: var(--octi-on-surface-variant); letter-spacing: 0.05em; text-transform: uppercase; }}
.octi-outer-frame {{ flex: 1; border: 0; width: 100%; background: var(--octi-surface); }}
",
        *ARTIFACT_BASE_CSS
    )
});

/// `escapeHtml` of src/shared/html.ts (a string; the five specials).
#[must_use]
pub fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

const ENTRY_SCRIPT: &str = "fetch(location.href, {credentials:'same-origin', headers:{'X-Octipus-Artifact-Entry':'1'}, cache:'no-store'})
.then(function(r){if(r.ok) location.replace(location.href); else document.getElementById('status').textContent='Sign in to Octipus, or use a valid share link, to open this artifact.';})
.catch(function(){document.getElementById('status').textContent='Could not reach Octipus. Try opening the artifact again.';});";

/// `artifactEntryPage`: `(html, csp)` of the page that establishes this
/// origin before retrying a Strict-cookie link. Never names the artifact.
#[must_use]
pub fn entry_page(sign_in_url: &str) -> (String, String) {
    let hash =
        base64::engine::general_purpose::STANDARD.encode(Sha256::digest(ENTRY_SCRIPT.as_bytes()));
    (
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><title>Open artifact · Octipus</title>
<style>body{{font:16px/1.6 system-ui;max-width:36rem;margin:15vh auto;padding:24px}}a{{margin-right:16px}}</style></head>
<body><h1>Open artifact</h1><p id=\"status\">Checking your Octipus session…</p><a href=\"{}\">Sign in to Octipus</a><a href=\"\">Try again</a><script>{ENTRY_SCRIPT}</script></body></html>",
            esc(sign_in_url)
        ),
        format!(
            "default-src 'none'; script-src 'sha256-{hash}'; connect-src 'self'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        ),
    )
}

/// `outerCsp`: no script, only its own embed; framed where the embed may be.
#[must_use]
pub fn outer_csp(allowed_embed_origins: &[String]) -> String {
    let ancestors = std::iter::once("'self'".to_owned())
        .chain(embed_origin_sources(allowed_embed_origins))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "default-src 'none'; style-src 'unsafe-inline'; frame-src 'self'; frame-ancestors {ancestors}; base-uri 'none'; form-action 'none'"
    )
}

/// `buildOuterHtml`.
#[must_use]
pub fn outer_html(title: &str, embed_src: &str) -> String {
    let title = esc(title);
    format!(
        "<!doctype html>
<html><head>
<meta charset=\"utf-8\">
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">
<title>{title}</title>
<style>{}</style>
</head><body>
<div class=\"octi-outer\">
  <header class=\"octi-outer-header\">
    <h1>{title}</h1>
    <span class=\"octi-outer-brand\">Octipus</span>
  </header>
  <iframe class=\"octi-outer-frame\" sandbox=\"allow-scripts\" src=\"{}\"></iframe>
</div>
</body></html>",
        *ARTIFACT_OUTER_CSS,
        esc(embed_src)
    )
}

/// The inputs of `buildEmbedHtml`.
#[derive(Debug, Default)]
pub struct Embed<'a> {
    pub artifact_id: &'a str,
    pub title: &'a str,
    /// `artifact.network === 'none'`: a closed page (no SDK, gateway or token).
    pub closed: bool,
    pub allowed_embed_origins: &'a [String],
    /// `settings.sdkSha256` (hex), empty when unknown.
    pub sdk_sha256: &'a str,
    /// The SDK file is on disk (`sdkAvailable`).
    pub sdk_available: bool,
    /// `settings.gatewayWss`, empty when unset.
    pub gateway_wss: &'a str,
    pub token: &'a str,
    pub css: &'a str,
    pub body: &'a str,
    /// The version's built bundle, inlined.
    pub bundle: Option<&'a str>,
}

/// `buildEmbedHtml`: `(html, csp)`, the bundle inlined under its exact hash.
///
/// # Errors
/// A configured `sdkSha256` that is not 64 hex characters (Node throws).
pub fn embed_html(e: &Embed<'_>) -> Result<(String, String)> {
    let mut hashes = vec![];
    if !e.sdk_sha256.is_empty() && !e.closed {
        hashes.push(e.sdk_sha256.to_owned());
    }
    let script = e.bundle.map(escape_script_close);
    if let Some(s) = script.as_deref().filter(|s| !s.is_empty()) {
        hashes.push(hex(&Sha256::digest(s.as_bytes())));
    }
    let csp = build_embed_csp(&CspInput {
        script_sha256s: &hashes,
        gateway_wss: Some(e.gateway_wss).filter(|g| !g.is_empty()),
        frame_ancestors: e.allowed_embed_origins,
        network: if e.closed {
            Network::None
        } else {
            Network::Default
        },
    })?;
    let token_meta = if e.closed {
        String::new()
    } else {
        format!(
            "<meta name=\"octipus-artifact-token\" content=\"{}\">",
            esc(e.token)
        )
    };
    let gateway_meta = if !e.gateway_wss.is_empty() && !e.closed {
        format!(
            "<meta name=\"octipus-gateway-wss\" content=\"{}\">",
            esc(e.gateway_wss)
        )
    } else {
        String::new()
    };
    let sdk = if e.sdk_available && !e.closed {
        "<script src=\"/octipus-artifact-client.js\"></script>"
    } else {
        ""
    };
    let inline = script
        .filter(|s| !s.is_empty())
        .map(|s| format!("<script>{s}</script>"))
        .unwrap_or_default();
    let html = format!(
        "<!doctype html>
<html><head>
<meta charset=\"utf-8\">
<title>{}</title>
<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">
<meta name=\"octipus-artifact-id\" content=\"{}\">
{token_meta}
{gateway_meta}
<style>{}</style>
</head><body>
{}
{sdk}
{inline}
</body></html>",
        esc(e.title),
        esc(&csp),
        esc(e.artifact_id),
        e.css,
        e.body,
    );
    Ok((html, csp))
}

/// `source.replace(/<\/script/gi, '<\\/script')`.
fn escape_script_close(source: &str) -> String {
    let lower = source.to_ascii_lowercase();
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for (i, _) in lower.match_indices("</script") {
        out.push_str(&source[last..i]);
        out.push_str("<\\/script");
        last = i + "</script".len();
    }
    out.push_str(&source[last..]);
    out
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// `resolveBusPath`: a dotted path on the data bus (`a.0.b`); `None` where
/// JavaScript would read `undefined`.
#[must_use]
pub fn resolve_bus_path<'a>(root: &'a Value, expr: &str) -> Option<&'a Value> {
    expr.split('.')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .try_fold(root, |cur, p| match cur {
            Value::Array(a) => p.parse::<usize>().ok().and_then(|i| a.get(i)),
            Value::Object(o) => o.get(p),
            _ => None,
        })
}

/// `checkRateLimit`: a process-local token bucket per key.
#[derive(Debug, Default)]
pub struct RateLimiter(Mutex<HashMap<String, (f64, i64)>>);

impl RateLimiter {
    /// `Ok(())` when allowed, else `Err(retry_after_seconds)`.
    ///
    /// # Errors
    /// The bucket is empty: the seconds until it holds a token.
    // ponytail: buckets are never evicted, as in Node; a sweep when the map grows matters.
    pub fn check(
        &self,
        key: &str,
        capacity: f64,
        refill: f64,
        now_ms: i64,
    ) -> std::result::Result<(), i64> {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let bucket = map.entry(key.to_owned()).or_insert((capacity, now_ms));
        #[allow(clippy::cast_precision_loss)] // milliseconds since a recent instant
        let elapsed = (now_ms - bucket.1) as f64 / 1000.0;
        bucket.0 = capacity.min(bucket.0 + elapsed * refill);
        bucket.1 = now_ms;
        if bucket.0 < 1.0 {
            #[allow(clippy::cast_possible_truncation)] // a few seconds
            return Err(((1.0 - bucket.0) / refill).ceil() as i64);
        }
        bucket.0 -= 1.0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The recorded Node pages (conformance baseline 54) are what these build.
    #[test]
    fn matches_the_node_recording() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../conformance/baseline/54-artifacts-recording.json"
        );
        let Ok(text) = std::fs::read_to_string(path) else {
            return; // the conformance tree is not part of a packaged crate
        };
        let rec: Value = serde_json::from_str(&text).unwrap();
        let body = |p: &str, needle: &str| {
            rec["http"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| {
                    e["path"] == p && e["response"].as_str().is_some_and(|r| r.contains(needle))
                })
                .and_then(|e| e["response"].as_str())
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            outer_html("Conf public", "/a/conf-art-public/embed"),
            body("/a/conf-art-public", "octi-outer")
        );
        let (entry, csp) = entry_page("http://localhost:3000/login?returnTo=%2Fartifacts");
        let recorded = body("/a/conf-art-board", "Open artifact");
        // The sign-in link carries the recording host's public URL.
        let cut = |s: &str| s.split("<a href=").next().unwrap().to_owned();
        assert_eq!(cut(&entry), cut(&recorded));
        assert!(entry.ends_with(recorded.split("Sign in to Octipus</a>").nth(1).unwrap()));
        assert!(csp.starts_with("default-src 'none'; script-src 'sha256-"));
    }

    #[test]
    fn embed_inlines_and_pins_the_bundle() {
        let (html, csp) = embed_html(&Embed {
            artifact_id: "a",
            title: "T<",
            bundle: Some("x()</SCRIPT>"),
            token: "tok",
            body: "<p>b</p>",
            ..Embed::default()
        })
        .unwrap();
        assert!(html.contains("<script>x()<\\/script></script>"));
        assert!(html.contains("<title>T&lt;</title>"));
        assert!(html.contains("content=\"tok\""));
        assert!(csp.contains("script-src 'self' 'sha256-"));
        let (closed, _) = embed_html(&Embed {
            closed: true,
            token: "tok",
            ..Embed::default()
        })
        .unwrap();
        assert!(!closed.contains("tok"));
    }

    #[test]
    fn bus_paths_and_buckets() {
        let bus = json!({ "feed": { "items": [{ "t": 1 }] } });
        assert_eq!(resolve_bus_path(&bus, "feed.items.0.t"), Some(&json!(1)));
        assert_eq!(resolve_bus_path(&bus, ""), Some(&bus));
        assert_eq!(resolve_bus_path(&bus, "feed.x.y"), None);
        let rl = RateLimiter::default();
        for _ in 0..2 {
            assert!(rl.check("k", 2.0, 1.0, 0).is_ok());
        }
        assert_eq!(rl.check("k", 2.0, 1.0, 0), Err(1));
        assert!(rl.check("k", 2.0, 1.0, 1000).is_ok());
    }

    #[test]
    fn buckets_refill_at_exact_boundaries_and_keep_route_and_ip_isolation() {
        let rl = RateLimiter::default();
        for _ in 0..30 {
            assert_eq!(rl.check("embed:alice", 30.0, 1.0, 0), Ok(()));
        }
        assert_eq!(rl.check("embed:alice", 30.0, 1.0, 0), Err(1));
        assert_eq!(rl.check("embed:alice", 30.0, 1.0, 999), Err(1));
        assert_eq!(rl.check("embed:alice", 30.0, 1.0, 1000), Ok(()));
        assert_eq!(rl.check("embed:alice", 30.0, 1.0, 1000), Err(1));
        assert_eq!(rl.check("embed:bob", 30.0, 1.0, 1000), Ok(()));
        assert_eq!(rl.check("a:alice", 30.0, 1.0, 1000), Ok(()));
        // Long idle periods refill only to capacity.
        for _ in 0..30 {
            assert_eq!(rl.check("embed:alice", 30.0, 1.0, 100_000), Ok(()));
        }
        assert_eq!(rl.check("embed:alice", 30.0, 1.0, 100_000), Err(1));
        for _ in 0..60 {
            assert_eq!(rl.check("data:alice", 60.0, 2.0, 0), Ok(()));
        }
        assert_eq!(rl.check("data:alice", 60.0, 2.0, 499), Err(1));
        assert_eq!(rl.check("data:alice", 60.0, 2.0, 500), Ok(()));
        assert_eq!(rl.check("data:alice", 60.0, 2.0, 500), Err(1));
    }
}
