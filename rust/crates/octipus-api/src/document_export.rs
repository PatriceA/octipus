//! `export_document`'s writers (src/core/documents/{markdown,export}.ts): the
//! agent's markdown as a `.docx` or a `.xlsx` with one sheet per table.
//!
//! Same small block parser for both, so a table exports identically whichever
//! format is asked for. Both packages are zips of a few XML parts.

// ponytail: XML is built with `format!`; switch to `write!` into one buffer if export size ever matters.
#![allow(clippy::format_collect, clippy::format_push_string)]

use std::collections::HashSet;
use std::io::{Cursor, Write};
use std::sync::LazyLock;

use octipus_models::js;
use octipus_tools::documents::{ExportRequest, RenderError};
use regex::Regex;

#[derive(Clone, Default, PartialEq, Debug)]
struct Run {
    text: String,
    bold: bool,
    italic: bool,
    code: bool,
}

type Runs = Vec<Run>;

enum Block {
    Heading(usize, Runs),
    Paragraph(Runs),
    Quote(Runs),
    Code(String),
    List {
        ordered: bool,
        items: Vec<(usize, Runs)>,
    },
    Table {
        caption: Option<String>,
        header: Vec<Runs>,
        rows: Vec<Vec<Runs>>,
    },
    Rule,
}

fn re(p: &str) -> Regex {
    octipus_core::js_regex::linear(p, false)
}

static LINK: LazyLock<Regex> = LazyLock::new(|| re(r#"\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)"#));
static DELIMITER_ROW: LazyLock<Regex> =
    LazyLock::new(|| re(r"^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*\|?\s*$"));
// What follows is a language and more, as in "c#" or "rust ignore".
static FENCE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(```+|~~~+)[^`]*$"));
// The lines hold no `\n` or `\r`, which JavaScript's `.` leaves out too.
static HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"^(#{1,6})\s+([^\u{2028}\u{2029}]*)$"));
static HEADING_TAIL: LazyLock<Regex> = LazyLock::new(|| re(r"\s+#+\s*$"));
static BULLET: LazyLock<Regex> =
    LazyLock::new(|| re(r"^(\s*)([-*+]|[0-9]+[.)])\s+([^\u{2028}\u{2029}]*)$"));
static QUOTE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*>\s?"));
static ANY_FENCE: LazyLock<Regex> = LazyLock::new(|| re(r"^\s*(```+|~~~+)"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"^[+-]?([0-9]+(\.[0-9]+)?|\.[0-9]+)$"));
static LEADING_ZERO: LazyLock<Regex> = LazyLock::new(|| re(r"^[+-]?0[0-9]"));

/// `/^\s*([-*_])\s*\1\s*\1[\s\-*_]*$/`.
fn is_rule(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !js::js_space(*c));
    let first = marks.next();
    matches!(first, Some('-' | '*' | '_'))
        && marks.next() == first
        && marks.next() == first
        && marks.all(|c| matches!(c, '-' | '*' | '_'))
}

/// A styled part of a line.
struct Token {
    start: usize,
    end: usize,
    text: std::ops::Range<usize>,
    style: (bool, bool, bool),
}

/// The next part from `at` that
/// ``/(`+)([\s\S]*?)\1|\*\*([\s\S]+?)\*\*|__([\s\S]+?)__|\*([^*\n]+?)\*|_([^_\n]+?)_/``
/// finds, without looking at the same text again and again: `ends` says which
/// of `**` and `__` comes no more, and `ticks` where the backticks are.
fn next_token(s: &str, mut at: usize, ends: &mut [bool; 2], ticks: &[Ticks]) -> Option<Token> {
    loop {
        at += s[at..].find(['`', '*', '_'])?;
        let mark = &s[at..=at];
        if mark == "`" {
            let next = ticks.partition_point(|t| t.end <= at);
            let here = ticks[next].end - at;
            let later = ticks.get(next + 1).map_or(0, |t| t.longest);
            // As many as open it close it, or the run is both.
            let count = here.min(later).max(here / 2);
            if count > 0 {
                let close = if count <= here / 2 {
                    at + count
                } else {
                    let closing = ticks[next + 1..].iter().find(|t| t.end - t.start >= count);
                    closing.map_or(at, |t| t.start)
                };
                return Some(Token {
                    start: at,
                    end: close + count,
                    text: at + count..close,
                    style: (false, false, true),
                });
            }
        } else {
            let ended = &mut ends[usize::from(mark == "_")];
            let double = if mark == "*" { "**" } else { "__" };
            if !*ended && s[at..].starts_with(double) {
                let first = s[at + 2..].chars().next().map_or(0, char::len_utf8);
                let from = at + 2 + first;
                if let Some(close) = s[from..].find(double).filter(|_| first > 0) {
                    return Some(Token {
                        start: at,
                        end: from + close + 2,
                        text: at + 2..from + close,
                        style: (true, false, false),
                    });
                }
                *ended = true;
            }
            let rest = &s[at + 1..];
            let close = rest.find([if mark == "*" { '*' } else { '_' }, '\n']);
            if let Some(close) = close.filter(|c| *c > 0 && rest[*c..].starts_with(mark)) {
                return Some(Token {
                    start: at,
                    end: at + close + 2,
                    text: at + 1..at + 1 + close,
                    style: (false, true, false),
                });
            }
        }
        at += 1;
    }
}

/// Backticks in a row, and the longest such row from here on.
struct Ticks {
    start: usize,
    end: usize,
    longest: usize,
}

fn ticks(s: &str) -> Vec<Ticks> {
    let mut out: Vec<Ticks> = Vec::new();
    for (at, _) in s.match_indices('`') {
        match out.last_mut() {
            Some(last) if last.end == at => last.end += 1,
            _ => out.push(Ticks {
                start: at,
                end: at + 1,
                longest: 0,
            }),
        }
    }
    let mut longest = 0;
    for t in out.iter_mut().rev() {
        longest = longest.max(t.end - t.start);
        t.longest = longest;
    }
    out
}

fn group<'a>(m: &regex::Captures<'a>, i: usize) -> Option<&'a str> {
    m.get(i).map(|r| r.as_str())
}

/// `replace(re, '')`: the first match removed.
fn remove_first(re: &Regex, s: &str) -> String {
    re.find(s).map_or_else(
        || s.to_owned(),
        |m| format!("{}{}", &s[..m.start()], &s[m.end()..]),
    )
}

fn push(runs: &mut Runs, text: &str, style: (bool, bool, bool)) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && (last.bold, last.italic, last.code) == style
    {
        last.text.push_str(text);
        return;
    }
    runs.push(Run {
        text: text.to_owned(),
        bold: style.0,
        italic: style.1,
        code: style.2,
    });
}

/// `parseInline`: code spans first and never re-scanned; a link keeps its
/// text, with the URL in parentheses when the text does not say it.
fn parse_inline(line: &str) -> Runs {
    let mut flat = String::new();
    let mut at = 0;
    for m in LINK.captures_iter(line) {
        let whole = m.get_match();
        flat.push_str(&line[at..whole.start()]);
        let label = js::trim(group(&m, 1).unwrap_or_default());
        let url = group(&m, 2).unwrap_or_default();
        if label.is_empty() {
            flat.push_str(url);
        } else if label == url {
            flat.push_str(label);
        } else {
            flat.push_str(&format!("{label} ({url})"));
        }
        at = whole.end();
    }
    flat.push_str(&line[at..]);

    let mut runs = Runs::new();
    let mut index = 0;
    let ticks = ticks(&flat);
    let mut ends = [false; 2];
    while let Some(token) = next_token(&flat, index, &mut ends, &ticks) {
        push(&mut runs, &flat[index..token.start], (false, false, false));
        push(&mut runs, &flat[token.text], token.style);
        index = token.end;
    }
    push(&mut runs, &flat[index..], (false, false, false));
    if runs.is_empty() {
        runs.push(Run::default());
    }
    runs
}

/// `splitRow`: honours escaped pipes.
fn split_row(line: &str) -> Vec<String> {
    let t = js::trim(line);
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut chars = t.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'|') {
            cur.push('|');
            chars.next();
        } else if c == '|' {
            cells.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    cells.push(cur);
    cells.iter().map(|c| js::trim(c).to_owned()).collect()
}

fn is_table_start(lines: &[&str], i: usize) -> bool {
    lines[i].contains('|')
        && lines
            .get(i + 1)
            .is_some_and(|n| n.contains('-') && DELIMITER_ROW.is_match(n))
}

fn is_list_item(l: &str) -> bool {
    BULLET.is_match(l)
}

#[cfg(test)]
pub(crate) fn hostile_input(markdown: &str) {
    let _ = markdown_to_docx(markdown, "A");
}

#[allow(clippy::too_many_lines)] // one branch per block kind, as the Node parser
fn parse_markdown(markdown: &str) -> Vec<Block> {
    let text = markdown.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut blocks = Vec::new();
    let mut last_heading: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if js::trim(line).is_empty() {
            i += 1;
            continue;
        }
        if let Some(f) = FENCE.captures(line) {
            let marker = group(&f, 1)
                .unwrap_or("```")
                .chars()
                .next()
                .unwrap_or('`')
                .to_string()
                .repeat(3);
            let mut body = Vec::new();
            i += 1;
            while i < lines.len()
                && !lines[i]
                    .trim_start_matches(js::js_space)
                    .starts_with(&marker)
            {
                body.push(lines[i]);
                i += 1;
            }
            i += 1;
            blocks.push(Block::Code(body.join("\n")));
            continue;
        }
        if is_rule(line) {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        if let Some(h) = HEADING.captures(line) {
            let level = group(&h, 1).map_or(1, str::len);
            let text = js::trim(&remove_first(
                &HEADING_TAIL,
                group(&h, 2).unwrap_or_default(),
            ))
            .to_owned();
            blocks.push(Block::Heading(level, parse_inline(&text)));
            last_heading = Some(text);
            i += 1;
            continue;
        }
        if is_table_start(&lines, i) {
            let header: Vec<Runs> = split_row(line).iter().map(|c| parse_inline(c)).collect();
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && lines[i].contains('|') && !js::trim(lines[i]).is_empty() {
                let mut cells: Vec<Runs> = split_row(lines[i])
                    .iter()
                    .map(|c| parse_inline(c))
                    .collect();
                // Rectangular, as the header: a ragged row makes a malformed docx table.
                while cells.len() < header.len() {
                    cells.push(parse_inline(""));
                }
                cells.truncate(header.len());
                rows.push(cells);
                i += 1;
            }
            blocks.push(Block::Table {
                caption: last_heading.clone(),
                header,
                rows,
            });
            continue;
        }
        if let Some(b) = BULLET.captures(line) {
            let ordered = group(&b, 2).is_some_and(|m| m.chars().any(|c| c.is_ascii_digit()));
            let mut items = Vec::new();
            while i < lines.len() {
                let Some(item) = BULLET.captures(lines[i]) else {
                    break;
                };
                if group(&item, 2).is_some_and(|m| m.chars().any(|c| c.is_ascii_digit())) != ordered
                {
                    break;
                }
                let indent = group(&item, 1).unwrap_or_default().replace('\t', "  ");
                items.push((
                    (js::utf16_len(&indent) / 2).min(4),
                    parse_inline(group(&item, 3).unwrap_or_default()),
                ));
                i += 1;
            }
            blocks.push(Block::List { ordered, items });
            continue;
        }
        if QUOTE.is_match(line) {
            let mut parts = Vec::new();
            while i < lines.len() && QUOTE.is_match(lines[i]) {
                parts.push(remove_first(&QUOTE, lines[i]));
                i += 1;
            }
            blocks.push(Block::Quote(parse_inline(js::trim(&parts.join(" ")))));
            continue;
        }
        let mut parts = Vec::new();
        while i < lines.len() && !js::trim(lines[i]).is_empty() {
            let l = lines[i];
            let begins = HEADING.is_match(l)
                || is_list_item(l)
                || QUOTE.is_match(l)
                || ANY_FENCE.is_match(l)
                || is_table_start(&lines, i);
            // The first line began nothing else above, so it is text.
            if begins && !parts.is_empty() {
                break;
            }
            parts.push(js::trim(l));
            i += 1;
        }
        if !parts.is_empty() {
            blocks.push(Block::Paragraph(parse_inline(&parts.join(" "))));
        }
    }
    blocks
}

fn runs_to_text(runs: &Runs) -> String {
    runs.iter().map(|r| r.text.as_str()).collect()
}

fn xml(t: &str) -> String {
    // XML 1.0 forbids these; Word/Excel refuse the whole file.
    let t: String = t
        .chars()
        .filter(|c| !matches!(c, '\0'..='\x08' | '\x0B' | '\x0C' | '\x0E'..='\x1F' | '\u{FFFE}' | '\u{FFFF}'))
        .collect();
    t.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_runs(runs: &Runs, force_bold: bool) -> String {
    runs.iter()
        .filter(|r| !r.text.is_empty())
        .map(|r| {
            let mut props = String::new();
            if r.bold || force_bold {
                props.push_str("<w:b/>");
            }
            if r.italic {
                props.push_str("<w:i/>");
            }
            if r.code {
                props.push_str("<w:rStyle w:val=\"CodeChar\"/>");
            }
            let r_pr = if props.is_empty() {
                String::new()
            } else {
                format!("<w:rPr>{props}</w:rPr>")
            };
            format!(
                "<w:r>{r_pr}<w:t xml:space=\"preserve\">{}</w:t></w:r>",
                xml(&r.text)
            )
        })
        .collect()
}

fn paragraph(runs: &Runs, style: Option<&str>, extra_pr: &str, bold: bool) -> String {
    let p_style = style.map_or_else(String::new, |s| format!("<w:pStyle w:val=\"{s}\"/>"));
    let p_pr = if p_style.is_empty() && extra_pr.is_empty() {
        String::new()
    } else {
        format!("<w:pPr>{p_style}{extra_pr}</w:pPr>")
    };
    format!("<w:p>{p_pr}{}</w:p>", render_runs(runs, bold))
}

fn render_table(header: &[Runs], rows: &[Vec<Runs>]) -> String {
    let cell = |runs: &Runs, bold: bool| {
        format!(
            "<w:tc><w:tcPr><w:tcW w:w=\"0\" w:type=\"auto\"/></w:tcPr>{}</w:tc>",
            paragraph(runs, Some("TableText"), "", bold)
        )
    };
    let grid = "<w:gridCol w:w=\"1000\"/>".repeat(header.len());
    let head: String = header.iter().map(|c| cell(c, true)).collect();
    let body: String = rows
        .iter()
        .map(|r| {
            format!(
                "<w:tr>{}</w:tr>",
                r.iter().map(|c| cell(c, false)).collect::<String>()
            )
        })
        .collect();
    let borders: String = ["top", "left", "bottom", "right", "insideH", "insideV"]
        .iter()
        .map(|s| format!("<w:{s} w:val=\"single\" w:sz=\"4\" w:space=\"0\" w:color=\"BFBFBF\"/>"))
        .collect();
    // Word needs a paragraph after a table, and between two of them.
    format!(
        "<w:tbl><w:tblPr><w:tblStyle w:val=\"TableGrid\"/><w:tblW w:w=\"0\" w:type=\"auto\"/><w:tblBorders>{borders}</w:tblBorders></w:tblPr><w:tblGrid>{grid}</w:tblGrid><w:tr><w:trPr><w:tblHeader/></w:trPr>{head}</w:tr>{body}</w:tbl><w:p/>"
    )
}

fn render_block(b: &Block) -> String {
    match b {
        Block::Heading(level, runs) => paragraph(runs, Some(&format!("Heading{}", (*level).min(6))), "", false),
        Block::Paragraph(runs) => paragraph(runs, None, "", false),
        Block::Quote(runs) => paragraph(runs, Some("Quote"), "", false),
        Block::Code(text) => {
            let runs: String = text
                .split('\n')
                .enumerate()
                .map(|(i, l)| {
                    format!("{}<w:t xml:space=\"preserve\">{}</w:t>", if i > 0 { "<w:br/>" } else { "" }, xml(l))
                })
                .collect();
            format!("<w:p><w:pPr><w:pStyle w:val=\"CodeBlock\"/></w:pPr><w:r>{runs}</w:r></w:p>")
        }
        Block::Rule => "<w:p><w:pPr><w:pBdr><w:bottom w:val=\"single\" w:sz=\"6\" w:space=\"1\" w:color=\"BFBFBF\"/></w:pBdr></w:pPr></w:p>".into(),
        Block::List { ordered, items } => items
            .iter()
            .map(|(level, runs)| {
                let num_pr = format!(
                    "<w:numPr><w:ilvl w:val=\"{level}\"/><w:numId w:val=\"{}\"/></w:numPr>",
                    if *ordered { 2 } else { 1 }
                );
                paragraph(runs, Some("ListParagraph"), &num_pr, false)
            })
            .collect(),
        Block::Table { header, rows, .. } => render_table(header, rows),
    }
}

const CONTENT_TYPES: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
<Default Extension="xml" ContentType="application/xml"/>
<Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
<Override PartName="/word/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.styles+xml"/>
<Override PartName="/word/numbering.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.numbering+xml"/>
<Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>
</Types>"#;

const ROOT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/>
</Relationships>"#;

const DOCUMENT_RELS: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
</Relationships>"#;

/// Heading sizes in half-points.
const HEADING_SIZES: [u32; 6] = [32, 28, 24, 22, 20, 20];

fn styles_xml() -> String {
    let headings: String = HEADING_SIZES
        .iter()
        .enumerate()
        .map(|(i, size)| {
            let level = i + 1;
            format!(
                "<w:style w:type=\"paragraph\" w:styleId=\"Heading{level}\"><w:name w:val=\"heading {level}\"/><w:basedOn w:val=\"Normal\"/><w:pPr><w:keepNext/><w:spacing w:before=\"{}\" w:after=\"120\"/><w:outlineLvl w:val=\"{i}\"/></w:pPr><w:rPr><w:b/><w:sz w:val=\"{size}\"/></w:rPr></w:style>",
                if level == 1 { 240 } else { 200 }
            )
        })
        .collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:docDefaults><w:rPrDefault><w:rPr><w:rFonts w:ascii="Calibri" w:hAnsi="Calibri"/><w:sz w:val="22"/></w:rPr></w:rPrDefault></w:docDefaults>
<w:style w:type="paragraph" w:default="1" w:styleId="Normal"><w:name w:val="Normal"/><w:pPr><w:spacing w:after="120" w:line="276" w:lineRule="auto"/></w:pPr></w:style>
{headings}
<w:style w:type="paragraph" w:styleId="ListParagraph"><w:name w:val="List Paragraph"/><w:basedOn w:val="Normal"/><w:pPr><w:spacing w:after="60"/><w:contextualSpacing/></w:pPr></w:style>
<w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/><w:basedOn w:val="Normal"/><w:pPr><w:ind w:left="480"/></w:pPr><w:rPr><w:i/><w:color w:val="555555"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="CodeBlock"><w:name w:val="Code Block"/><w:basedOn w:val="Normal"/><w:pPr><w:shd w:val="clear" w:color="auto" w:fill="F5F5F5"/><w:spacing w:after="120"/><w:ind w:left="240"/></w:pPr><w:rPr><w:rFonts w:ascii="Consolas" w:hAnsi="Consolas"/><w:sz w:val="20"/></w:rPr></w:style>
<w:style w:type="paragraph" w:styleId="TableText"><w:name w:val="Table Text"/><w:basedOn w:val="Normal"/><w:pPr><w:spacing w:after="40"/></w:pPr></w:style>
<w:style w:type="character" w:styleId="CodeChar"><w:name w:val="Code Char"/><w:rPr><w:rFonts w:ascii="Consolas" w:hAnsi="Consolas"/><w:sz w:val="20"/></w:rPr></w:style>
<w:style w:type="table" w:styleId="TableGrid"><w:name w:val="Table Grid"/><w:tblPr><w:tblCellMar><w:top w:w="60" w:type="dxa"/><w:left w:w="90" w:type="dxa"/><w:bottom w:w="60" w:type="dxa"/><w:right w:w="90" w:type="dxa"/></w:tblCellMar></w:tblPr></w:style>
</w:styles>"#
    )
}

/// Five indent levels per list flavour; deeper nesting is folded to 4.
fn numbering_xml() -> String {
    let levels = |bullet: bool| -> String {
        (0..5)
            .map(|i| {
                let fmt = if bullet {
                    "bullet"
                } else {
                    ["decimal", "lowerLetter", "lowerRoman", "decimal", "lowerLetter"][i]
                };
                let symbol = if bullet {
                    ["•", "o", "▪", "•", "o"][i].to_owned()
                } else {
                    format!("%{}.", i + 1)
                };
                let font = if bullet {
                    "<w:rFonts w:ascii=\"Symbol\" w:hAnsi=\"Symbol\" w:hint=\"default\"/>"
                } else {
                    ""
                };
                format!(
                    "<w:lvl w:ilvl=\"{i}\"><w:start w:val=\"1\"/><w:numFmt w:val=\"{fmt}\"/><w:lvlText w:val=\"{}\"/><w:lvlJc w:val=\"left\"/><w:pPr><w:ind w:left=\"{}\" w:hanging=\"360\"/></w:pPr><w:rPr>{font}</w:rPr></w:lvl>",
                    xml(&symbol),
                    720 * (i + 1)
                )
            })
            .collect()
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:numbering xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
<w:abstractNum w:abstractNumId="0"><w:multiLevelType w:val="hybridMultilevel"/>{}</w:abstractNum>
<w:abstractNum w:abstractNumId="1"><w:multiLevelType w:val="hybridMultilevel"/>{}</w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
<w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>
</w:numbering>"#,
        levels(true),
        levels(false)
    )
}

fn core_xml(title: &str) -> String {
    let iso = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<dc:title>{}</dc:title>
<dc:creator>Octipus</dc:creator>
<cp:lastModifiedBy>Octipus</cp:lastModifiedBy>
<dcterms:created xsi:type="dcterms:W3CDTF">{iso}</dcterms:created>
<dcterms:modified xsi:type="dcterms:W3CDTF">{iso}</dcterms:modified>
</cp:coreProperties>"#,
        xml(title)
    )
}

fn zipped(parts: &[(&str, String)]) -> Result<Vec<u8>, RenderError> {
    let failed = |e: &dyn std::fmt::Display| RenderError::Failed(e.to_string());
    let mut buf = Cursor::new(Vec::new());
    {
        let mut z = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, body) in parts {
            z.start_file(*name, opts).map_err(|e| failed(&e))?;
            z.write_all(body.as_bytes()).map_err(|e| failed(&e))?;
        }
        z.finish().map_err(|e| failed(&e))?;
    }
    Ok(buf.into_inner())
}

/// `markdownToDocx`: `title` is the Word title and, unless the markdown opens
/// with a level-1 heading, the first heading.
fn markdown_to_docx(markdown: &str, title: &str) -> Result<Vec<u8>, RenderError> {
    let blocks = parse_markdown(markdown);
    if blocks.is_empty() {
        return Err(RenderError::Refused(
            "Nothing to export — the markdown is empty".into(),
        ));
    }
    let titled = matches!(blocks[0], Block::Heading(1, _));
    let mut body = String::new();
    if !titled {
        body.push_str(&render_block(&Block::Heading(
            1,
            vec![Run {
                text: title.to_owned(),
                ..Run::default()
            }],
        )));
    }
    body.extend(blocks.iter().map(render_block));
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>{body}<w:sectPr><w:pgSz w:w="11906" w:h="16838"/><w:pgMar w:top="1134" w:right="1134" w:bottom="1134" w:left="1134" w:header="709" w:footer="709" w:gutter="0"/></w:sectPr></w:body></w:document>"#
    );
    zipped(&[
        ("[Content_Types].xml", CONTENT_TYPES.into()),
        ("_rels/.rels", ROOT_RELS.into()),
        ("word/_rels/document.xml.rels", DOCUMENT_RELS.into()),
        ("word/document.xml", document),
        ("word/styles.xml", styles_xml()),
        ("word/numbering.xml", numbering_xml()),
        ("docProps/core.xml", core_xml(title)),
    ])
}

enum Cell {
    Text(String),
    Number(String),
}

struct Sheet {
    name: String,
    rows: Vec<Vec<Cell>>,
}

/// `sheetName`: Excel forbids `[]:*?/\` and caps the name at 31 characters.
fn sheet_name(raw: &str, taken: &mut HashSet<String>) -> String {
    let cut =
        |s: &str, n: usize| String::from_utf16_lossy(&s.encode_utf16().take(n).collect::<Vec<_>>());
    let spaced: String = raw
        .chars()
        .map(|c| if "[]:*?/\\".contains(c) { ' ' } else { c })
        .collect();
    let collapsed = spaced
        .split(js::js_space)
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut name = cut(js::trim(&collapsed), 31);
    if name.is_empty() {
        name = "Sheet".into();
    }
    let mut candidate = name.clone();
    let mut n = 2;
    while taken.contains(&candidate.to_lowercase()) {
        let suffix = format!(" ({n})");
        candidate = format!("{}{suffix}", cut(&name, 31 - suffix.len()));
        n += 1;
    }
    taken.insert(candidate.to_lowercase());
    candidate
}

/// `cellValue`: only an unambiguous decimal becomes a number (a phone number
/// with a leading zero stays text).
fn cell_value(text: &str) -> Cell {
    let t = js::trim(text);
    if t.is_empty() || !NUMBER.is_match(t) || LEADING_ZERO.is_match(t) {
        return Cell::Text(if t.is_empty() {
            String::new()
        } else {
            text.to_owned()
        });
    }
    match t.parse::<f64>() {
        Ok(n) if n.is_finite() => Cell::Number(js::number_to_string(n)),
        _ => Cell::Text(text.to_owned()),
    }
}

fn markdown_to_sheets(markdown: &str) -> Vec<Sheet> {
    let mut taken = HashSet::new();
    let mut index = 0;
    parse_markdown(markdown)
        .into_iter()
        .filter_map(|b| match b {
            Block::Table {
                caption,
                header,
                rows,
            } => {
                index += 1;
                let head = header.iter().map(|c| Cell::Text(runs_to_text(c))).collect();
                let body = rows
                    .iter()
                    .map(|r| r.iter().map(|c| cell_value(&runs_to_text(c))).collect());
                Some(Sheet {
                    name: sheet_name(
                        &caption.unwrap_or_else(|| format!("Table {index}")),
                        &mut taken,
                    ),
                    rows: std::iter::once(head).chain(body).collect(),
                })
            }
            _ => None,
        })
        .collect()
}

fn column(mut n: usize) -> String {
    let mut s = String::new();
    loop {
        s.insert(0, char::from(b'A' + u8::try_from(n % 26).unwrap_or(0)));
        if n < 26 {
            return s;
        }
        n = n / 26 - 1;
    }
}

fn sheets_to_xlsx(sheets: &[Sheet]) -> Result<Vec<u8>, RenderError> {
    if sheets.is_empty() {
        return Err(RenderError::Refused(
            "Nothing to export — an xlsx export needs at least one markdown table (a | header | row | followed by a | --- | row)".into(),
        ));
    }
    let mut types = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>"#,
    );
    let mut listed = String::new();
    let mut rels = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
    );
    let mut parts: Vec<(String, String)> = Vec::new();
    for (i, sheet) in sheets.iter().enumerate() {
        let n = i + 1;
        types.push_str(&format!("<Override PartName=\"/xl/worksheets/sheet{n}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>"));
        listed.push_str(&format!(
            "<sheet name=\"{}\" sheetId=\"{n}\" r:id=\"rId{n}\"/>",
            xml(&sheet.name)
        ));
        rels.push_str(&format!("<Relationship Id=\"rId{n}\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet{n}.xml\"/>"));
        let rows: String = sheet
            .rows
            .iter()
            .enumerate()
            .map(|(r, cells)| {
                let cells: String = cells
                    .iter()
                    .enumerate()
                    .map(|(c, cell)| {
                        let at = format!("{}{}", column(c), r + 1);
                        match cell {
                            Cell::Number(v) => format!("<c r=\"{at}\"><v>{v}</v></c>"),
                            Cell::Text(t) if t.is_empty() => String::new(),
                            Cell::Text(t) => format!("<c r=\"{at}\" t=\"inlineStr\"><is><t xml:space=\"preserve\">{}</t></is></c>", xml(t)),
                        }
                    })
                    .collect();
                format!("<row r=\"{}\">{cells}</row>", r + 1)
            })
            .collect();
        parts.push((
            format!("xl/worksheets/sheet{n}.xml"),
            format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>{rows}</sheetData></worksheet>"),
        ));
    }
    types.push_str("</Types>");
    rels.push_str("</Relationships>");
    let workbook = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?><workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\"><sheets>{listed}</sheets></workbook>"
    );
    let root = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
    let mut all: Vec<(&str, String)> = vec![
        ("[Content_Types].xml", types),
        ("_rels/.rels", root.into()),
        ("xl/workbook.xml", workbook),
        ("xl/_rels/workbook.xml.rels", rels),
    ];
    all.extend(parts.iter().map(|(n, b)| (n.as_str(), b.clone())));
    zipped(&all)
}

/// The renderer `PgDocuments` runs: `markdownToDocx` or `sheetsToXlsx(markdownToSheets)`.
pub(crate) fn render(req: &ExportRequest) -> Result<Vec<u8>, RenderError> {
    if req.format == "docx" {
        markdown_to_docx(&req.markdown, &req.title)
    } else {
        sheets_to_xlsx(&markdown_to_sheets(&req.markdown))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn part(bytes: &[u8], name: &str) -> String {
        let mut z = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut s = String::new();
        z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    fn req(format: &str, markdown: &str) -> ExportRequest {
        ExportRequest {
            title: "Q&A".into(),
            save_title: "Q&A".into(),
            markdown: markdown.into(),
            format: format.into(),
            summary: None,
        }
    }

    /// Both writers read the same blocks: a docx gets the title heading and
    /// styled runs, an xlsx a sheet named after the heading with numbers as numbers.
    #[test]
    fn each_code_block_ends() {
        let kinds = |text: &str| {
            let blocks = parse_markdown(text).into_iter().map(|b| match b {
                Block::Code(text) => format!("code {text}"),
                Block::Paragraph(runs) => runs_to_text(&runs),
                _ => "other".to_owned(),
            });
            blocks.collect::<Vec<_>>()
        };
        for language in ["", "c#", "rust ignore", "js title=\"a.js\""] {
            let text = format!("One\n```{language}\nlet a;\n```\nTwo");
            assert_eq!(kinds(&text), ["One", "code let a;", "Two"], "{language}");
        }
        assert_eq!(kinds("One\n```a``b\nTwo").len(), 2);
    }

    #[test]
    fn the_styles_of_a_line() {
        let shown = |line: &str| {
            let runs = parse_inline(line).into_iter().map(|r| {
                let style = [(r.bold, 'b'), (r.italic, 'i'), (r.code, 'c')];
                let style: String = style.iter().filter(|s| s.0).map(|s| s.1).collect();
                format!("{style}:{}", r.text)
            });
            runs.collect::<Vec<_>>().join("|")
        };
        // As the pattern above finds them.
        for (line, runs) in [
            (
                "a `b` **c** *d* _e_ __f__",
                ":a |c:b|: |b:c|: |i:d|: |i:e|: |b:f",
            ),
            ("```a``b", "c:`a|:b"),
            ("``a", ":a"),
            ("`a", ":`a"),
            ("**a*b*", ":*|i:a|:b*"),
            ("***a**", "b:*a"),
            ("** a", ":** a"),
            ("a_b", ":a_b"),
            ("`**a**`", "c:**a**"),
            ("``a`b``", "c:a`b"),
        ] {
            assert_eq!(shown(line), runs, "{line}");
        }
    }

    #[test]
    fn docx_and_xlsx_share_the_parser() {
        assert_eq!(xml("a\u{0}b\u{8}c\u{B}\u{1F}d\u{FFFE}e&"), "abcde&amp;");
        let md = "## Totals\n\n| name | qty | phone |\n| --- | --- | --- |\n| **a** | 12.5 | 0123 |\n\n- one\n  - two\n";
        let docx = render(&req("docx", md)).unwrap();
        let doc = part(&docx, "word/document.xml");
        assert!(doc.contains(
            "<w:pStyle w:val=\"Heading1\"/></w:pPr><w:r><w:t xml:space=\"preserve\">Q&amp;A"
        ));
        assert!(doc.contains("<w:b/></w:rPr><w:t xml:space=\"preserve\">a</w:t>"));
        assert!(doc.contains("<w:ilvl w:val=\"1\"/>"));
        let xlsx = render(&req("xlsx", md)).unwrap();
        assert!(part(&xlsx, "xl/workbook.xml").contains("name=\"Totals\""));
        let sheet = part(&xlsx, "xl/worksheets/sheet1.xml");
        assert!(sheet.contains("<c r=\"B2\"><v>12.5</v></c>"));
        assert!(
            sheet.contains("<c r=\"C2\" t=\"inlineStr\"><is><t xml:space=\"preserve\">0123</t>")
        );
        assert!(matches!(
            render(&req("xlsx", "no table")),
            Err(RenderError::Refused(_))
        ));
        assert!(matches!(
            render(&req("docx", "  ")),
            Err(RenderError::Refused(_))
        ));
    }
}
