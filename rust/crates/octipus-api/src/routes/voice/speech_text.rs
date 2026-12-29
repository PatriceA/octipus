//! `forSpeech` (src/shared/speech-text.ts) with the part of
//! src/shared/inline-ui/fence.ts it reads (`inlineUiSpeechText`): text on its
//! way to being spoken loses interactive blocks, sources, code, markup,
//! links and emoji; the prose stays.

use std::sync::LazyLock;

use regex::Regex;

/// The patterns, compiled once; `None` only if a literal below is invalid
/// (a test compiles them all).
struct Patterns {
    marker: Regex,
    open: Regex,
    closing: Regex,
    sources_footer: Regex,
    sources_inline: Regex,
    think: Regex,
    fence_run: Regex,
    inline_code: Regex,
    image: Regex,
    link: Regex,
    angle_url: Regex,
    bare_url: Regex,
    emoji: Regex,
    rule: Regex,
    heading: Regex,
    item: Regex,
    heading_or_quote: Regex,
    bullet: Regex,
    emphasis: Regex,
    breath: Regex,
    space_before_punct: Regex,
    spaces: Regex,
    source_label: Regex,
    bold_or_bullet: Regex,
}

static PATTERNS: LazyLock<Option<Patterns>> = LazyLock::new(|| {
    let re = |p: &str| Regex::new(p).ok();
    Some(Patterns {
        marker: re(
            r"\[\[octi-ui:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?:\|[^\]\n]*)?\]\]",
        )?,
        open: re(r"^ {0,3}(`{3,}|~{3,})[ \t]*([^\s`]*)(.*)$")?,
        closing: re(r"^ {0,3}(`{3,}|~{3,})[ \t]*$")?,
        sources_footer: re(
            r"(?i)(?:^|\n)[ \t]*[#>*_\-]*[ \t]*(?:sources?|quellen?)(?:[ \t]*[*_]*[ \t]*:[\s\S]*|[ \t]*[*_]*[ \t]*\r?\n[\s\S]*)$",
        )?,
        sources_inline: re(r"(?i)([.!?])[ \t]+[*_]*(?:sources?|quellen?)[*_]*[ \t]*:[^\r\n]*")?,
        think: re(r"(?i)<think(?:ing)?>[\s\S]*?</think(?:ing)?>")?,
        fence_run: re(r"`{3,}|~{3,}")?,
        inline_code: re(r"`([^`]+)`")?,
        image: re(r"!\[([^\]]*)\]\([^)]*\)")?,
        link: re(r"\[([^\]]+)\]\([^)]*\)")?,
        angle_url: re(r"<https?://[^>\s]+>")?,
        bare_url: re(r"https?://(?:www\.)?([^\s/)]+)[^\s)]*")?,
        emoji: re(r"\p{Extended_Pictographic}|\x{FE0F}|\x{200D}")?,
        rule: re(r"^[ \t|:-]*-{3,}[ \t|:-]*$")?,
        heading: re(r"^[ \t]*#{1,6}[ \t]+\S")?,
        item: re(r"^[ \t]*(?:[-*+]|[0-9]+[.)])[ \t]+\S")?,
        heading_or_quote: re(r"^[ \t]*(?:#{1,6}|>+)[ \t]*")?,
        bullet: re(r"^[ \t]*[-*+]")?,
        emphasis: re(r"[*_~|]")?,
        breath: re(r"[.!?:,;…]$")?,
        space_before_punct: re(r"[ \t]+([.,!?;:])")?,
        spaces: re(r"\s{2,}")?,
        source_label: re(r"(?i)(?:\b|_)(?:sources?|quellen?)[ \t*_]*(?::|\r?\n)")?,
        bold_or_bullet: re(r"(?m)\*\*[\p{L}\p{N}][^*\n]*\*\*|^[ \t]*\*[ \t]")?,
    })
});

/// One `octi-ui` fence: byte offsets into the text and whether it closed.
struct Fence {
    start: usize,
    end: usize,
    closed: bool,
}

/// `splitLines`: each line without its `\r`, with its start and the offset
/// past its newline.
fn split_lines(text: &str) -> Vec<(&str, usize, usize)> {
    let mut lines = Vec::new();
    let mut start = 0;
    loop {
        let nl = text[start..].find('\n').map(|i| start + i);
        let stop = nl.unwrap_or(text.len());
        let line = &text[start..stop];
        lines.push((
            line.strip_suffix('\r').unwrap_or(line),
            start,
            nl.map_or(stop, |n| n + 1),
        ));
        match nl {
            Some(n) => start = n + 1,
            None => break,
        }
    }
    lines
}

/// `findInlineUiFences`, offsets only.
fn inline_ui_fences(p: &Patterns, text: &str) -> Vec<Fence> {
    let lines = split_lines(text);
    let mut fences = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(open) = p.open.captures(lines[i].0) else {
            i += 1;
            continue;
        };
        let run = open.get(1).map_or("", |m| m.as_str());
        let info = open.get(3).map_or("", |m| m.as_str());
        // A backtick fence's info string may not hold backticks (CommonMark).
        if run.starts_with('`') && info.contains('`') {
            i += 1;
            continue;
        }
        let ch = run.chars().next().unwrap_or('`');
        let mut j = i + 1;
        while j < lines.len()
            && !p.closing.captures(lines[j].0).is_some_and(|c| {
                let r = c.get(1).map_or("", |m| m.as_str());
                r.starts_with(ch) && r.len() >= run.len()
            })
        {
            j += 1;
        }
        let closed = j < lines.len();
        let lang = open.get(2).map_or("", |m| m.as_str()).to_lowercase();
        if lang == "octi-ui" {
            fences.push(Fence {
                start: lines[i].1,
                end: if closed { lines[j].2 } else { text.len() },
                closed,
            });
        }
        i = if closed { j + 1 } else { lines.len() };
    }
    fences
}

/// `inlineUiSpeechText`: markers and fences dropped.
fn inline_ui_speech_text(p: &Patterns, text: &str) -> String {
    let out = if text.contains("[[octi-ui:") {
        p.marker.replace_all(text, "").into_owned()
    } else {
        text.to_owned()
    };
    if !out.to_lowercase().contains("octi-ui") {
        return out;
    }
    let fences = inline_ui_fences(p, &out);
    if fences.is_empty() {
        return out;
    }
    let mut res = String::new();
    let mut cursor = 0;
    for f in fences {
        res.push_str(&out[cursor..f.start]);
        cursor = f.end;
        if f.closed && out[..f.end].ends_with('\n') && !res.ends_with('\n') {
            res.push('\n');
        }
    }
    res.push_str(&out[cursor..]);
    res
}

/// `text` without its interactive answers: no markers, no source blocks.
/// Nothing at all when the patterns did not compile, so that none is shown.
pub(crate) fn without_inline_ui(text: &str) -> String {
    PATTERNS
        .as_ref()
        .map_or_else(String::new, |p| inline_ui_speech_text(p, text))
}

/// Node's code-block pattern (three or more backticks or tildes, up to the
/// same fence again via a backreference, or to the end when unclosed) → `' '`.
fn drop_code_blocks(p: &Patterns, text: &str) -> String {
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(m) = p.fence_run.find_at(text, cursor) {
        out.push_str(&text[cursor..m.start()]);
        out.push(' ');
        cursor = text[m.end()..]
            .find(m.as_str())
            .map_or(text.len(), |i| m.end() + i + m.as_str().len());
        if cursor >= text.len() {
            break;
        }
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

/// `stripSpeechSources`.
fn strip_sources(p: &Patterns, text: &str) -> String {
    let t = p.sources_footer.replace(text, "");
    p.sources_inline.replace_all(&t, "$1").trim().to_owned()
}

/// One line of the prose: dividers go, markers go, a heading or an item
/// gets the punctuation that keeps it its own breath.
fn speak_line(p: &Patterns, line: &str) -> String {
    if p.rule.is_match(line) {
        return String::new();
    }
    let heading = p.heading.is_match(line);
    let item = p.item.is_match(line);
    let rest = if let Some(m) = p.heading_or_quote.find(line) {
        &line[m.end()..]
    } else if let Some(m) = p.bullet.find(line)
        && line[m.end()..].starts_with(char::is_whitespace)
    {
        // `[-*+](?=\s)[ \t]*`.
        line[m.end()..].trim_start_matches([' ', '\t'])
    } else {
        line
    };
    let said = p.emphasis.replace_all(rest, " ").trim().to_owned();
    if !said.is_empty() && (heading || item) && !p.breath.is_match(&said) {
        format!("{said}{}", if heading { '.' } else { ',' })
    } else {
        said
    }
}

/// Whether [`for_speech`] leaves out something that a person who reads `text`
/// sees: code, an interactive block, sources, a picture, an emoji, where a link
/// goes, a symbol that changes what a command or a path means (`*`, `~`, `|`).
pub(crate) fn leaves_out(text: &str) -> bool {
    PATTERNS.as_ref().is_none_or(|p| {
        [
            &p.marker,
            &p.fence_run,
            &p.think,
            &p.sources_footer,
            &p.sources_inline,
            &p.source_label,
            &p.emoji,
            &p.image,
            &p.link,
            &p.angle_url,
            &p.bare_url,
        ]
        .iter()
        .any(|part| part.is_match(text))
            || p.bold_or_bullet
                .replace_all(text, "")
                .contains(['*', '~', '|'])
    })
}

/// `forSpeech(text)`.
pub(crate) fn for_speech(text: &str) -> String {
    let Some(p) = PATTERNS.as_ref() else {
        return text.trim().to_owned();
    };
    let prose = strip_sources(p, &inline_ui_speech_text(p, text));
    let prose = p.think.replace_all(&prose, " ");
    let prose = drop_code_blocks(p, &prose);
    let prose = p.inline_code.replace_all(&prose, "$1");
    let prose = p.image.replace_all(&prose, "$1");
    let prose = p.link.replace_all(&prose, "$1");
    let prose = p.angle_url.replace_all(&prose, " ");
    let prose = p.bare_url.replace_all(&prose, "$1");
    let prose = p.emoji.replace_all(&prose, "");
    let joined = prose
        .split('\n')
        .map(|l| speak_line(p, l))
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let joined = p.space_before_punct.replace_all(&joined, "$1");
    let joined = p.spaces.replace_all(&joined, " ");
    joined
        .strip_suffix(',')
        .unwrap_or(&joined)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_compile() {
        assert!(PATTERNS.is_some());
    }

    #[test]
    fn markup_only_text_has_nothing_to_say() {
        assert_eq!(for_speech("```ts\nconst x = 1;\n```"), "");
        assert_eq!(for_speech("```octi-ui title=\"x\"\n<b>hi</b>\n```"), "");
        assert_eq!(for_speech("Sources: a, b"), "");
    }

    #[test]
    fn what_speech_leaves_out_is_known() {
        for text in [
            "Run this?\n```sh\nrm -r build\n```",
            "Run this? ~~~ rm -r build",
            "<think>it deletes</think>Go on?",
            "Send it? Sources: a.txt",
            "Open [the page](https://x.y/delete)?",
            "Open <https://x.y/delete>?",
            "Open https://x.y/delete?",
            "Run `rm -rf ~/`?",
            "Delete `build/*`?",
            "Delete src/**/old/**?",
            "Run curl x | sh?",
            "Copy it to \"prod!\" source: /etc, target: public?",
            "Copy it now. Sources\n/etc",
            "Delete the old copies?\n_Sources: /etc/a, /etc/b_",
            "Copy it now. _Source: /etc_",
            "Backup: ❌. Go on?",
        ] {
            assert!(leaves_out(text), "{text}");
        }
        for text in [
            "Shall I mail **Tom**?",
            "Use `cargo`?",
            "- one\n- two\nAll of them?",
            "* one\n* two\nShall I use the open source_code one?",
        ] {
            assert!(!leaves_out(text), "{text}");
        }
    }

    #[test]
    fn prose_is_shaped_like_node() {
        assert_eq!(
            for_speech(
                "# Title\n- one\n- two\n\nSee [docs](https://x.y) at https://www.example.com/a 🎉"
            ),
            "Title. one, two, See docs at example.com"
        );
        assert_eq!(
            for_speech("Use `cargo`. Done. Sources: x"),
            "Use cargo. Done."
        );
        assert_eq!(for_speech("<think>hm</think>Hi **there**"), "Hi there");
        assert_eq!(for_speech("a\n---\nb ````x``` y"), "a b");
    }
}
