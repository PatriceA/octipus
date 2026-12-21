//! Bundled product help, searched locally (src/core/product-docs.ts): the
//! `search_product_docs` and `read_product_doc` functions of the knowledge
//! group. No database, models or startup work.
//!
//! Node caches the scan for 60 s; this scans on every call.
// ponytail: no scan cache; add one (keyed by root, 60 s) if doc search shows up in profiles.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use octipus_models::js::{utf16_len, utf16_to_byte};
use regress::Regex;
use serde_json::{Map, Value, json};
use unicode_normalization::UnicodeNormalization;

use crate::ToolError;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILES: usize = 400;
const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "how",
    "i", "in", "is", "it", "me", "my", "of", "on", "or", "our", "the", "this", "to", "use", "we",
    "what", "when", "where", "which", "with", "you", "your",
];

#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).expect("product-docs pattern")
}

static WORD: LazyLock<Regex> = LazyLock::new(|| re(r"[\p{L}\p{N}_]+", "gu"));
static HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^(#{1,6})\s+(.+?)\s*#*$", ""));
static TITLE: LazyLock<Regex> = LazyLock::new(|| re(r"^#\s+", ""));
static FENCE: LazyLock<Regex> = LazyLock::new(|| re(r"^(```+|~~~+)", ""));

/// `words`: NFKC, lower case, `[\p{L}\p{N}_]+` runs, a plural `s` dropped
/// from words over four units (not `ss`), the setup aliases applied.
fn words(text: &str) -> Vec<String> {
    let text: String = text.nfkc().collect::<String>().to_lowercase();
    WORD.find_iter(&text)
        .map(|m| {
            let w = &text[m.range()];
            let w = if utf16_len(w) > 4 && w.ends_with('s') && !w.ends_with("ss") {
                &w[..w.len() - 1]
            } else {
                w
            };
            match w {
                "configure" | "configuration" | "configuring" => "setup",
                "installation" => "install",
                "connection" | "connecting" => "connect",
                w => w,
            }
            .to_owned()
        })
        .collect()
}

/// JavaScript's `s.trimStart()`.
fn trim_start(s: &str) -> &str {
    s.trim_start_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

/// `.slice(0, n)` in UTF-16 code units.
fn prefix(s: &str, n: usize) -> &str {
    &s[..utf16_to_byte(s, n)]
}

/// `String.prototype.localeCompare` under the root collation for file
/// names: whitespace < `_` < `-` < `,` … `/` … < digits < letters, letters
/// case-insensitive first, then lower case before upper case.
// ponytail: ASCII collation only, other characters after letters by code
// point. Use an ICU collator if the manual ever gets non-ASCII file names.
pub(crate) fn locale_cmp(a: &str, b: &str) -> Ordering {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn primary(c: char) -> u32 {
        if c.is_whitespace() {
            return 0;
        }
        if let Some(i) = PUNCT.find(c) {
            return 1 + u32::try_from(i).unwrap_or(0);
        }
        match c {
            '0'..='9' => 100 + u32::from(c) - u32::from('0'),
            'a'..='z' | 'A'..='Z' => 200 + u32::from(c.to_ascii_lowercase()) - u32::from('a'),
            c => 1000 + u32::from(c),
        }
    }
    a.chars()
        .map(primary)
        .cmp(b.chars().map(primary))
        .then_with(|| {
            a.chars()
                .map(|c| c.is_ascii_uppercase())
                .cmp(b.chars().map(|c| c.is_ascii_uppercase()))
        })
}

struct Section {
    heading: String,
    /// 1-based first line.
    line: usize,
    /// Exclusive 0-based end line.
    end: usize,
    terms: HashMap<String, u32>,
}

struct Document {
    file: String,
    title: String,
    lines: Vec<String>,
    sections: Vec<Section>,
}

fn failed(msg: impl Into<String>) -> ToolError {
    ToolError::Failed(msg.into())
}

/// The manual under one root (`<install>/docs`). The root is a server/test
/// seam, never a tool argument.
#[derive(Debug, Clone)]
pub struct ProductDocs {
    root: PathBuf,
}

impl ProductDocs {
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// The files: root-level `.md`, plus `architecture/` and `guides/` and
    /// their subdirectories except `generated/`; no changelogs, no `qa.md`,
    /// no symlinks.
    #[allow(clippy::case_sensitive_file_extension_comparisons)] // on the lower-cased name
    fn files(&self) -> Result<Vec<String>, ToolError> {
        fn walk(dir: &Path, prefix: &str, files: &mut Vec<String>) -> Result<(), ToolError> {
            let mut entries: Vec<(String, std::fs::FileType)> = std::fs::read_dir(dir)
                .map_err(|e| failed(e.to_string()))?
                .filter_map(Result::ok)
                .filter_map(|e| Some((e.file_name().into_string().ok()?, e.file_type().ok()?)))
                .collect();
            entries.sort_by(|a, b| locale_cmp(&a.0, &b.0));
            for (name, ty) in entries {
                let file = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                if ty.is_symlink() {
                    continue;
                }
                let lower = file.to_lowercase();
                if ty.is_dir() {
                    let wanted = if prefix.is_empty() {
                        name == "architecture" || name == "guides"
                    } else {
                        name != "generated"
                    };
                    if wanted {
                        walk(&dir.join(&name), &file, files)?;
                    }
                } else if ty.is_file()
                    && lower.ends_with(".md") // lower-cased: `/\.md$/i`
                    && !lower.contains("changelog")
                    && lower != "qa.md"
                {
                    files.push(file);
                }
                if files.len() > MAX_FILES {
                    return Err(failed(
                        "Bundled documentation exceeds the local search file limit.",
                    ));
                }
            }
            Ok(())
        }
        let meta = std::fs::symlink_metadata(&self.root).map_err(|e| failed(e.to_string()))?;
        if !meta.is_dir() {
            return Err(failed(
                "The bundled documentation directory is missing or is a symbolic link.",
            ));
        }
        let mut files = Vec::new();
        walk(&self.root, "", &mut files)?;
        Ok(files)
    }

    fn load(&self) -> Result<Vec<Document>, ToolError> {
        let mut bytes = 0;
        let mut documents = Vec::new();
        for file in self.files()? {
            let path = self.root.join(&file);
            let info = std::fs::symlink_metadata(&path).map_err(|e| failed(e.to_string()))?;
            if !info.is_file() {
                return Err(failed(format!(
                    "Bundled documentation changed during search: {file}"
                )));
            }
            bytes += info.len();
            if info.len() > MAX_FILE_BYTES || bytes > MAX_TOTAL_BYTES {
                return Err(failed(
                    "Bundled documentation exceeds the local search size limit.",
                ));
            }
            let text = std::fs::read(&path).map_err(|e| failed(e.to_string()))?;
            let text = String::from_utf8_lossy(&text);
            documents.push(parse(file, &text));
        }
        Ok(documents)
    }

    /// `search(query, limit)`: sections ranked by idf-weighted term hits,
    /// at most two per file.
    ///
    /// # Errors
    /// Node's validation and scan errors.
    pub fn search(&self, query: &Value, limit: Option<&Value>) -> Result<Value, ToolError> {
        let Some(query) = query.as_str() else {
            return Err(failed("query.trim is not a function"));
        };
        if octipus_models::js::trim(query).is_empty() || utf16_len(query) > 500 {
            return Err(failed(
                "Use a documentation query between 1 and 500 characters.",
            ));
        }
        let limit = int_arg(limit, 5)
            .filter(|l| (1..=10).contains(l))
            .ok_or_else(|| failed("Documentation result limit must be between 1 and 10."))?;
        let mut tokens: Vec<String> = Vec::new();
        for w in words(query) {
            if !STOP.contains(&w.as_str()) && !tokens.contains(&w) {
                tokens.push(w);
            }
        }
        if tokens.is_empty() {
            return Ok(json!([]));
        }
        let documents = self.load()?;
        let sections: Vec<&Section> = documents.iter().flat_map(|d| &d.sections).collect();
        #[allow(clippy::cast_precision_loss)] // counts far below 2^52
        let idf: HashMap<&str, f64> = tokens
            .iter()
            .map(|t| {
                let n = sections.iter().filter(|s| s.terms.contains_key(t)).count();
                (
                    t.as_str(),
                    (1.0 + sections.len() as f64 / (1 + n) as f64).ln(),
                )
            })
            .collect();
        let mut ranked: Vec<(f64, Value)> = Vec::new();
        for doc in &documents {
            let title: HashSet<String> = words(&doc.title).into_iter().collect();
            let path: HashSet<String> = words(&doc.file).into_iter().collect();
            for section in &doc.sections {
                let heading: HashSet<String> = words(&section.heading).into_iter().collect();
                let (mut score, mut matched) = (0.0, 0_u32);
                for token in &tokens {
                    let count = section.terms.get(token).copied().unwrap_or(0);
                    let (h, t, p) = (
                        heading.contains(token),
                        title.contains(token),
                        path.contains(token),
                    );
                    if count > 0 || h || t || p {
                        matched += 1;
                    }
                    let weight = f64::from(count.min(3))
                        + if h { 6.0 } else { 0.0 }
                        + if t { 3.0 } else { 0.0 }
                        + if p { 2.0 } else { 0.0 };
                    score += idf.get(token.as_str()).copied().unwrap_or(1.0) * weight;
                }
                if matched == 0 {
                    continue;
                }
                let start = section.line - 1;
                let hit = doc.lines[start..section.end]
                    .iter()
                    .position(|l| words(l).iter().any(|w| tokens.contains(w)));
                let from = hit.map_or(start, |o| start.max((start + o).saturating_sub(2)));
                let excerpt = doc.lines[from..section.end.min(from + 12)].join("\n");
                ranked.push((
                    score + f64::from(matched) * 10.0,
                    json!({
                        "file": doc.file, "title": doc.title, "heading": section.heading,
                        "line": from + 1, "excerpt": prefix(&excerpt, 1800),
                    }),
                ));
            }
        }
        ranked.sort_by(|(sa, a), (sb, b)| {
            sb.partial_cmp(sa)
                .unwrap_or(Ordering::Equal)
                .then_with(|| {
                    locale_cmp(
                        a["file"].as_str().unwrap_or(""),
                        b["file"].as_str().unwrap_or(""),
                    )
                })
                .then_with(|| a["line"].as_u64().cmp(&b["line"].as_u64()))
        });
        let mut per_file: HashMap<String, usize> = HashMap::new();
        let hits: Vec<Value> = ranked
            .into_iter()
            .map(|(_, hit)| hit)
            .filter(|hit| {
                let n = per_file
                    .entry(hit["file"].as_str().unwrap_or("").to_owned())
                    .or_default();
                *n += 1;
                *n <= 2
            })
            .take(limit)
            .collect();
        Ok(Value::Array(hits))
    }

    /// `read(file, line, maxLines)`: numbered source lines of one manual file.
    ///
    /// # Errors
    /// Node's validation errors; a file search did not return.
    pub fn read(
        &self,
        file: &Value,
        line: Option<&Value>,
        max_lines: Option<&Value>,
    ) -> Result<Value, ToolError> {
        let (line, max) = match (int_arg(line, 1), int_arg(max_lines, 60)) {
            (Some(l), Some(m)) if l >= 1 && (1..=120).contains(&m) => (l, m),
            _ => return Err(failed("Use a positive start line and 1–120 lines.")),
        };
        let wanted = file.as_str().map(|f| f.replace('\\', "/"));
        let docs = self.load()?;
        let Some(doc) = wanted.and_then(|w| docs.into_iter().find(|d| d.file == w)) else {
            return Err(failed(
                "Choose a bundled documentation file returned by search_product_docs.",
            ));
        };
        let end = doc.lines.len().min(line - 1 + max);
        let start = (line - 1).min(end);
        let text = doc.lines[start..end]
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{}: {t}", line + i))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(json!({
            "file": doc.file, "line": line, "totalLines": doc.lines.len(),
            "content": prefix(&text, 24_000),
            "truncated": end < doc.lines.len() || utf16_len(&text) > 24_000,
        }))
    }
}

/// An integer argument: absent is `default`; anything but an integral
/// number (`Number.isInteger`) is `None`.
fn int_arg(v: Option<&Value>, default: usize) -> Option<usize> {
    match v {
        None => Some(default),
        Some(v) => v
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= 1e15)
            .and_then(|f| format!("{f:.0}").parse().ok()),
    }
}

/// Split one file into its heading sections (fenced code ignored).
fn parse(file: String, text: &str) -> Document {
    let lines: Vec<String> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned())
        .collect();
    let title = lines
        .iter()
        .find_map(|l| {
            TITLE.find(l).map(|m| {
                l[m.end()..]
                    .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                    .to_owned()
            })
        })
        .unwrap_or_else(|| file.clone());
    let mut sections = Vec::new();
    let (mut heading, mut start, mut fence) = (title.clone(), 0, None::<char>);
    let mut ancestors: Vec<(usize, String)> = Vec::new();
    let add = |sections: &mut Vec<Section>, heading: &str, start: usize, end: usize| {
        if end <= start {
            return;
        }
        let mut terms = HashMap::new();
        for w in words(&lines[start..end].join("\n")) {
            *terms.entry(w).or_insert(0) += 1;
        }
        sections.push(Section {
            heading: heading.to_owned(),
            line: start + 1,
            end,
            terms,
        });
    };
    for (i, line) in lines.iter().enumerate() {
        let trimmed = trim_start(line);
        if let Some(m) = FENCE.find(trimmed) {
            let mark = trimmed[m.range()].chars().next();
            fence = match fence {
                None => mark,
                Some(f) if Some(f) == mark => None,
                f => f,
            };
            continue;
        }
        if fence.is_some() {
            continue;
        }
        let Some(m) = HEADING.find(line) else {
            continue;
        };
        let (Some(hashes), Some(text)) = (m.group(1), m.group(2)) else {
            continue;
        };
        let (level, text) = (hashes.len(), line[text].to_owned());
        add(&mut sections, &heading, start, i);
        while ancestors.last().is_some_and(|(l, _)| *l >= level) {
            ancestors.pop();
        }
        ancestors.push((level, text.clone()));
        let path: Vec<&str> = ancestors
            .iter()
            .filter(|(l, _)| *l > 1)
            .map(|(_, t)| t.as_str())
            .collect();
        heading = if path.is_empty() {
            text
        } else {
            path.join(" › ")
        };
        start = i;
    }
    add(&mut sections, &heading, start, lines.len());
    Document {
        file,
        title,
        lines,
        sections,
    }
}

/// The `search`/`read` arguments of the two handlers.
pub(crate) fn run(
    docs: &ProductDocs,
    name: &str,
    args: &Map<String, Value>,
) -> Result<Value, ToolError> {
    match name {
        "search_product_docs" => {
            docs.search(args.get("query").unwrap_or(&Value::Null), args.get("limit"))
        }
        _ => docs.read(
            args.get("path").unwrap_or(&Value::Null),
            args.get("line"),
            args.get("max_lines"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_normalise_strip_plurals_and_alias() {
        assert_eq!(
            words("Configuring ＭＣＰ servers, class, gas"),
            ["setup", "mcp", "server", "class", "gas"]
        );
        assert_eq!(words("Installation connections"), ["install", "connect"]);
    }

    #[test]
    fn locale_order_is_root_collation_for_file_names() {
        let mut names = vec![
            "EXECUTION-RELIABILITY.md",
            "EXECUTION_ENVIRONMENTS.md",
            "agents.md",
            "API.md",
            "Api.md",
            "2fa.md",
        ];
        names.sort_by(|a, b| locale_cmp(a, b));
        assert_eq!(
            names,
            [
                "2fa.md",
                "agents.md",
                "Api.md",
                "API.md",
                "EXECUTION_ENVIRONMENTS.md",
                "EXECUTION-RELIABILITY.md"
            ]
        );
    }

    #[test]
    fn sections_follow_headings_outside_fences() {
        let doc = parse(
            "a.md".into(),
            "# Title\nintro\n## Setup\n```\n# not a heading\n~~~\n```\n### Deep ##\nx\r\n",
        );
        let headings: Vec<(&str, usize, usize)> = doc
            .sections
            .iter()
            .map(|s| (s.heading.as_str(), s.line, s.end))
            .collect();
        assert_eq!(
            headings,
            [("Title", 1, 2), ("Setup", 3, 7), ("Setup › Deep", 8, 10)]
        );
        assert_eq!(doc.lines[8], "x");
    }

    #[test]
    fn integer_arguments_follow_number_is_integer() {
        assert_eq!(int_arg(None, 5), Some(5));
        assert_eq!(int_arg(Some(&json!(3.0)), 5), Some(3));
        assert_eq!(int_arg(Some(&json!(2.5)), 5), None);
        assert_eq!(int_arg(Some(&json!("3")), 5), None);
        assert_eq!(int_arg(Some(&Value::Null), 5), None);
    }
}
