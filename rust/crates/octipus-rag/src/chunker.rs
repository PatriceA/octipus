//! How indexed text is cut into chunks: the structural Markdown chunker
//! (src/core/rag/markdown-chunker.ts), the flat chunker of
//! `EmbeddingService.chunkText` and the raw-code guard
//! (src/core/rag/code-detection.ts).
//!
//! Lengths and cut positions are JavaScript's: UTF-16 code units, so a
//! document with astral characters splits where Node splits it. A cut inside
//! a surrogate pair leaves Node a lone surrogate, which reaches Postgres as
//! U+FFFD; the pieces here carry U+FFFD in its place (same length, same
//! stored text).

use std::sync::LazyLock;

use regress::Regex;

use crate::scope::is_js_whitespace;

/// The most characters (UTF-16 code units) of a chunk, its heading line
/// included: `SOFT_MAX_CHARS`, also `MAX_CHUNK_SIZE` of the flat chunker.
pub const SOFT_MAX_CHARS: usize = 1000;

/// The most of a piece a table's header may take for it to be repeated on every piece.
const MAX_TABLE_HEADER_SHARE: f64 = 0.25;

/// One chunk of `chunk_markdown` (`StructuralChunk`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuralChunk {
    /// The heading line plus body for a section; bare prose for preamble and overflow pieces.
    pub content: String,
    /// 0 = body/overflow, 1 = H1, 2 = H2, …
    pub heading_level: u8,
    /// Ancestor headings, root → self (self included for a section chunk).
    pub section_path: Vec<String>,
    /// Index of the nearest enclosing emitted section, `None` at top level.
    pub parent_index: Option<usize>,
}

#[allow(clippy::expect_used)] // fixed patterns, checked by the tests
fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).expect("chunker pattern")
}

static HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^(#{1,6})\s+(.+?)\s*#*\s*$", ""));
static MARKDOWN_PATH: LazyLock<Regex> = LazyLock::new(|| re(r"\.(md|markdown|mdx)$", "i"));
static ATX_HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"(^|\n)#{1,6}\s+\S", ""));
static TABLE_ROW: LazyLock<Regex> = LazyLock::new(|| re(r"^\|.*\|\s*$", ""));
static TABLE_SEPARATOR: LazyLock<Regex> = LazyLock::new(|| re(r"^\|(\s*:?-{3,}:?\s*\|)+\s*$", ""));

/// JavaScript's `.length`.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JavaScript's `.trim()`.
fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `.slice(0, n)` in UTF-16 code units (a split surrogate becomes U+FFFD).
pub(crate) fn js_prefix(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// `markdown.split(/\r?\n/)`.
fn split_lines(s: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = s.split('\n').collect();
    let last = lines.len() - 1;
    for line in &mut lines[..last] {
        *line = line.strip_suffix('\r').unwrap_or(line);
    }
    lines
}

/// `text.split(/\n\n+/)`.
fn split_blank_runs(s: &str) -> Vec<&str> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0, 0);
    while i + 1 < b.len() {
        if b[i] == b'\n' && b[i + 1] == b'\n' {
            out.push(&s[start..i]);
            i += 2;
            while i < b.len() && b[i] == b'\n' {
                i += 1;
            }
            start = i;
        } else {
            i += 1;
        }
    }
    out.push(&s[start..]);
    out
}

/// An open heading scope of `chunk_markdown`; `emitted` is the chunk it
/// produced, `None` while it has no body.
struct Open {
    level: u8,
    title: String,
    path: Vec<String>,
    emitted: Option<usize>,
}

/// Finalise the body gathered for the innermost open section (or the
/// preamble): a section with no body emits nothing.
fn flush(chunks: &mut Vec<StructuralChunk>, stack: &mut [Open], body: &mut String) {
    let taken = std::mem::take(body);
    let trimmed = js_trim(&taken);
    let Some((cur, ancestors)) = stack.split_last_mut() else {
        // Preamble: prose before the first heading.
        if !trimmed.is_empty() {
            for piece in split_paragraphs(trimmed, SOFT_MAX_CHARS, SOFT_MAX_CHARS) {
                chunks.push(StructuralChunk {
                    content: piece,
                    heading_level: 0,
                    section_path: Vec::new(),
                    parent_index: None,
                });
            }
        }
        return;
    };
    if trimmed.is_empty() {
        return; // heading-only section: no orphan header chunk
    }
    let parent_index = ancestors.iter().rev().find_map(|a| a.emitted);
    let heading_line = format!("{} {}", "#".repeat(usize::from(cur.level)), cur.title);
    // The first piece carries the heading line, so it leaves room for it.
    let first_max =
        (SOFT_MAX_CHARS / 2).max(SOFT_MAX_CHARS.saturating_sub(js_len(&heading_line) + 2));
    let mut pieces = split_paragraphs(trimmed, SOFT_MAX_CHARS, first_max).into_iter();
    let first_index = chunks.len();
    // `trimmed` is non-empty, so there is a first piece.
    let first = pieces.next().unwrap_or_default();
    chunks.push(StructuralChunk {
        content: format!("{heading_line}\n\n{first}"),
        heading_level: cur.level,
        section_path: cur.path.clone(),
        parent_index,
    });
    cur.emitted = Some(first_index);
    for piece in pieces {
        chunks.push(StructuralChunk {
            content: piece,
            heading_level: 0,
            section_path: cur.path.clone(),
            parent_index: Some(first_index),
        });
    }
}

/// `chunkMarkdown`: one chunk per section, the heading line glued to its
/// own body; a heading without body emits nothing (its title rides on the
/// descendants' `section_path`). Code fences are never split.
#[must_use]
pub fn chunk_markdown(markdown: &str) -> Vec<StructuralChunk> {
    let mut chunks = Vec::new();
    let mut stack: Vec<Open> = Vec::new();
    let mut body = String::new();
    let lines = split_lines(markdown);
    let is_fence = |l: &str| l.trim_start_matches(is_js_whitespace).starts_with("```");
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if is_fence(line) {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
            i += 1;
            while i < lines.len() {
                body.push('\n');
                body.push_str(lines[i]);
                i += 1;
                if is_fence(lines[i - 1]) {
                    break;
                }
            }
            continue;
        }
        if let Some(m) = HEADING.find(line) {
            flush(&mut chunks, &mut stack, &mut body);
            i += 1;
            let (Some(hashes), Some(title)) = (m.group(1), m.group(2)) else {
                continue;
            };
            // 1..=6 by the pattern.
            let level = u8::try_from(hashes.len()).unwrap_or(6);
            let title = js_trim(&line[title]).to_owned();
            while stack.last().is_some_and(|o| o.level >= level) {
                stack.pop();
            }
            let mut path = stack.last().map(|p| p.path.clone()).unwrap_or_default();
            path.push(title.clone());
            stack.push(Open {
                level,
                title,
                path,
                emitted: None,
            });
            continue;
        }
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(line);
        i += 1;
    }
    flush(&mut chunks, &mut stack, &mut body);
    chunks
}

/// `EmbeddingService.chunkText`: the whole text when it fits (even empty,
/// as in Node), else `split_paragraphs`.
#[must_use]
pub fn chunk_text(text: &str, max: usize) -> Vec<String> {
    if js_len(text) <= max {
        return vec![text.to_owned()];
    }
    split_paragraphs(text, max, max)
}

/// `splitParagraphs`: `text` in pieces of at most `max` characters (the
/// first at most `first_max`), whole paragraphs together where they fit; a
/// longer paragraph is cut at sentence ends, then whitespace, then anywhere,
/// and a Markdown table in pieces of whole rows under a repeated header.
#[must_use]
pub fn split_paragraphs(text: &str, max: usize, first_max: usize) -> Vec<String> {
    // ponytail: Node loops forever on a zero limit; one unit is the floor here.
    let (max, first_max) = (max.max(1), first_max.max(1));
    let mut out: Vec<String> = Vec::new();
    let mut current = String::new();
    let limit = |out: &Vec<String>| if out.is_empty() { first_max } else { max };
    let push_current = |out: &mut Vec<String>, current: &mut String| {
        let t = js_trim(current);
        if !t.is_empty() {
            out.push(t.to_owned());
        }
        current.clear();
    };
    for para in split_blank_runs(text) {
        let para_len = js_len(para);
        if !current.is_empty() && js_len(&current) + para_len + 2 > limit(&out) {
            push_current(&mut out, &mut current);
        }
        if para_len <= limit(&out) {
            if !current.is_empty() {
                current.push_str("\n\n");
            }
            current.push_str(para);
            continue;
        }
        push_current(&mut out, &mut current);
        let room = limit(&out);
        let pieces = if is_markdown_table(para) {
            split_table(para, max, room)
        } else {
            split_long(para, max, room)
        };
        for piece in pieces {
            if !current.is_empty() {
                push_current(&mut out, &mut current);
            }
            current = piece;
        }
    }
    push_current(&mut out, &mut current);
    out
}

/// A paragraph that is one Markdown table: every line a `|` row, the second the `---` separator.
fn is_markdown_table(para: &str) -> bool {
    let lines: Vec<&str> = js_trim(para).split('\n').collect();
    lines.len() >= 3
        && lines.iter().all(|l| TABLE_ROW.find(l).is_some())
        && TABLE_SEPARATOR.find(lines[1]).is_some()
}

/// A table longer than `max` in pieces of whole rows, each opening with the
/// header row and separator; a header over a quarter of a piece is not
/// repeated (the table is cut like prose), a row too long for one piece is
/// cut like prose on its own.
fn split_table(para: &str, max: usize, first_max: usize) -> Vec<String> {
    let lines: Vec<&str> = js_trim(para).split('\n').collect();
    let header = format!("{}\n{}", lines[0], lines[1]);
    let header_len = js_len(&header);
    #[allow(clippy::cast_precision_loss)] // chunk sizes, far below 2^52
    if header_len as f64 > max as f64 * MAX_TABLE_HEADER_SHARE {
        return split_long(para, max, first_max);
    }
    let mut out: Vec<String> = Vec::new();
    let mut held: Vec<&str> = Vec::new();
    let mut length = header_len;
    let flush = |out: &mut Vec<String>, held: &mut Vec<&str>, length: &mut usize| {
        if !held.is_empty() {
            out.push(format!("{header}\n{}", held.join("\n")));
        }
        held.clear();
        *length = header_len;
    };
    for row in &lines[2..] {
        let room = if out.is_empty() { first_max } else { max };
        let row_len = js_len(row);
        if header_len + 1 + row_len > room {
            flush(&mut out, &mut held, &mut length);
            let room = if out.is_empty() { first_max } else { max };
            out.extend(split_long(row, max, room));
            continue;
        }
        if length + 1 + row_len > room {
            flush(&mut out, &mut held, &mut length);
        }
        held.push(row);
        length += 1 + row_len;
    }
    flush(&mut out, &mut held, &mut length);
    out
}

/// `String.prototype.lastIndexOf(needle, from)` over UTF-16 units.
fn last_index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    let last_start = hay.len().checked_sub(needle.len())?;
    (0..=from.min(last_start))
        .rev()
        .find(|&i| &hay[i..i + needle.len()] == needle)
}

/// One paragraph longer than `max` in pieces of at most `max` (the first at
/// most `first_max`): at sentence ends, then whitespace, then anywhere.
fn split_long(para: &str, max: usize, first_max: usize) -> Vec<String> {
    const MARKS: [&str; 5] = [". ", "? ", "! ", "; ", "\n"];
    let marks: Vec<Vec<u16>> = MARKS.iter().map(|m| m.encode_utf16().collect()).collect();
    // One UTF-16 buffer walked by a cursor: re-encoding the remainder per
    // piece made a long paragraph quadratic. The buffer is trimmed at the end
    // once, so trimming the remainder only skips leading whitespace.
    let is_space = |u: u16| char::from_u32(u32::from(u)).is_some_and(is_js_whitespace);
    let units: Vec<u16> = js_trim(para).encode_utf16().collect();
    let mut start = 0;
    let mut out: Vec<String> = Vec::new();
    loop {
        let rest = &units[start..];
        let room = if out.is_empty() { first_max } else { max };
        if rest.len() <= room {
            if !rest.is_empty() {
                out.push(String::from_utf16_lossy(rest));
            }
            break;
        }
        let window = &rest[..=room];
        let found = |needle: &[u16], from: usize| last_index_of(window, needle, from);
        let sentence = marks.iter().filter_map(|m| found(m, room - 1)).max();
        let space = found(&[u16::from(b' ')], room);
        #[allow(clippy::cast_precision_loss)] // chunk sizes, far below 2^52
        let half = room as f64 * 0.5;
        #[allow(clippy::cast_precision_loss)]
        let cut = match (sentence, space) {
            (Some(s), _) if s as f64 > half => s + 1,
            (_, Some(s)) if s as f64 > half => s,
            _ => room,
        };
        out.push(js_trim(&String::from_utf16_lossy(&rest[..cut])).to_owned());
        start += cut;
        while units.get(start).copied().is_some_and(is_space) {
            start += 1;
        }
    }
    out
}

/// `looksLikeMarkdown`: a Markdown file extension, or an ATX heading on its own line.
#[must_use]
pub fn looks_like_markdown(text: &str, file_path: Option<&str>) -> bool {
    file_path.is_some_and(|p| !p.is_empty() && MARKDOWN_PATH.find(p).is_some())
        || ATX_HEADING.find(text).is_some()
}

/// Programming-language source extensions (without the dot).
const CODE_EXTENSIONS: &[&str] = &[
    "ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs", "go", "rs", "c", "h", "cc", "cpp", "cxx",
    "hpp", "hh", "java", "kt", "kts", "scala", "cs", "swift", "m", "mm", "py", "pyi", "rb", "php",
    "pl", "pm", "lua", "r", "sh", "bash", "zsh", "fish", "ps1", "vue", "svelte", "astro", "ex",
    "exs", "erl", "clj", "cljs", "hs", "ml", "dart", "groovy", "gradle",
];

/// Extension-less filenames that are code/build scripts, not prose.
const CODE_BASENAMES: &[&str] = &[
    "Dockerfile",
    "Makefile",
    "Rakefile",
    "Gemfile",
    "Jenkinsfile",
    "Vagrantfile",
    "Brewfile",
    "Procfile",
    "Containerfile",
];

/// Why code is not indexed (`CODE_NOT_INDEXED_MESSAGE`).
pub const CODE_NOT_INDEXED_MESSAGE: &str = "Raw source-code files are not indexed into the knowledge base by design — it bloats retrieval and hurt result quality before. Use the repo_registry tool to navigate code, read the file directly, or index a generated summary instead.";

/// Node's POSIX `path.extname`, without the dot.
fn extension(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or(trimmed);
    match base.rfind('.') {
        // A dotfile (`.bashrc`) and `..` have no extension.
        Some(0) | None => "",
        Some(_) if base == ".." => "",
        Some(i) => &base[i + 1..],
    }
}

/// `isCodeFile`: a raw source-code file (by extension or a known code
/// basename), which is never indexed.
#[must_use]
pub fn is_code_file(file_path: &str) -> bool {
    let base = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
    if CODE_BASENAMES.contains(&base) {
        return true;
    }
    let ext = extension(file_path).to_lowercase();
    !ext.is_empty() && CODE_EXTENSIONS.contains(&ext.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_glue_heading_to_body_and_link_parents() {
        let c = chunk_markdown(
            "# Title\n\nIntro paragraph.\n\n## Section A\n\nBody of A.\n\n## Section B\n\nBody of B.\n",
        );
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].content, "# Title\n\nIntro paragraph.");
        assert_eq!(c[1].section_path, ["Title", "Section A"]);
        assert_eq!(c[2].parent_index, Some(0));
        // Heading-only ancestors emit nothing; the leaf parents to the nearest emitted one.
        let c = chunk_markdown("# A\n\nbody-a\n\n## B\n\n### C\n\nbody-c");
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].section_path, ["A", "B", "C"]);
        assert_eq!(c[1].parent_index, Some(0));
    }

    #[test]
    fn heading_pattern_backtracks_like_javascript() {
        // `#  ` is a heading with an empty title; `# ` and `####### x` are not.
        let c = chunk_markdown("#  \nbody");
        assert_eq!(c[0].content, "# \n\nbody");
        assert_eq!(chunk_markdown("####### x")[0].heading_level, 0);
        assert_eq!(chunk_markdown("## Title ##\nb")[0].section_path, ["Title"]);
    }

    #[test]
    fn long_paragraphs_cut_at_sentences_in_utf16_units() {
        let para = "😀".repeat(600); // 1200 UTF-16 units, no break
        let pieces = split_paragraphs(&para, 1000, 1000);
        assert_eq!(
            pieces.iter().map(|p| js_len(p)).collect::<Vec<_>>(),
            [1000, 200]
        );
        let s = format!("{}. {}", "a".repeat(700), "b".repeat(700));
        assert_eq!(
            split_paragraphs(&s, 1000, 1000)[0],
            format!("{}.", "a".repeat(700))
        );
    }

    #[test]
    fn long_paragraph_splits_in_linear_time() {
        // 2M units: the old re-encode-the-remainder loop took minutes here.
        let para = format!("{}x", "word ".repeat(400_000));
        let start = std::time::Instant::now();
        let pieces = split_paragraphs(&para, 1000, 1000);
        assert!(start.elapsed().as_secs() < 20, "took {:?}", start.elapsed());
        assert!(pieces.iter().all(|p| js_len(p) <= 1000 && !p.is_empty()));
        assert_eq!(pieces.join(" "), js_trim(&para));
    }

    #[test]
    fn tables_repeat_their_header() {
        use std::fmt::Write;
        let mut t = String::from("| a | b |\n|---|---|");
        for i in 0..100 {
            write!(t, "\n| {i} | value {i} |").unwrap();
        }
        let pieces = split_paragraphs(&t, 300, 300);
        assert!(pieces.len() > 1);
        assert!(
            pieces
                .iter()
                .all(|p| p.starts_with("| a | b |\n|---|---|\n") && js_len(p) <= 300)
        );
    }

    #[test]
    fn markdown_and_code_detection() {
        assert!(looks_like_markdown("x", Some("a/README.MD")));
        assert!(looks_like_markdown("text\n## H", None));
        assert!(!looks_like_markdown("#hashtag", None));
        assert!(
            is_code_file("src/main.RS")
                && is_code_file("x/Dockerfile")
                && is_code_file("a\\Makefile")
        );
        assert!(!is_code_file("notes.md") && !is_code_file(".bashrc") && !is_code_file("README"));
        assert_eq!(chunk_text("", 1000), [""]);
    }
}
