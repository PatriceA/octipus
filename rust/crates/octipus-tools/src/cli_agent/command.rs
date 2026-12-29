//! Shell-command helpers of the CLI adapters (src/core/cli-adapters.ts:
//! `unwrapShellCommand`, `titleFromCommand`, `detectToolFromCommand`,
//! `detectFileChangeFromCommand`) and the log redaction they report vendor
//! errors through (src/utils/command-log.ts `redactedCommand`). The patterns
//! are Node's JavaScript regular expressions, run through `regress`.

use std::sync::LazyLock;

use octipus_models::js::{js_space, trim, utf16_len, utf16_to_byte};
use regress::{Match, Regex};

pub(crate) fn re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags).unwrap_or_else(|e| unreachable!("static pattern: {e}"))
}

struct Patterns {
    shell_wrapper: Regex,
    stdout_redirect: Regex,
    whitespace_run: Regex,
    first_word_dir: Regex,
    sed_edit: Regex,
    mkdir_create: Regex,
    rm_delete: Regex,
    secret_template: Regex,
    sensitive_key: Regex,
    secret_syntax: Regex,
    uri_credentials: Regex,
    token_literal: Regex,
    key_like: Regex,
    user_key: Regex,
    user_flag: Regex,
    flag_like: Regex,
    short_user_inline: Regex,
}

const QUOTED_OR_BARE: &str = r#"("[^"]+"|'[^']+'|\S+)"#;
const SENSITIVE: &str =
    "password|passwd|passphrase|token|secret|api[_-]?key|credential|authorization|cookie";

static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    shell_wrapper: re(r"^\S*\b(?:zsh|bash|sh)\s+-(?:l?i?c)\s+([\s\S]+)$", ""),
    stdout_redirect: re(r#"(^|\s)(\d*)(>>|>)\s*("[^"]+"|'[^']+'|[^\s&|;]+)"#, "g"),
    whitespace_run: re(r"\s+", "g"),
    first_word_dir: re(r"^.*[\\/]", ""),
    sed_edit: re(&format!(r"\bsed\s+-i\S*\s+.*?{QUOTED_OR_BARE}\s*$"), ""),
    mkdir_create: re(&format!(r"\bmkdir\s+(?:-\S+\s+)*{QUOTED_OR_BARE}"), ""),
    rm_delete: re(&format!(r"\brm\s+(?:-\S+\s+)*{QUOTED_OR_BARE}"), ""),
    secret_template: re(r"\{\{secret:[^}]+\}\}", "g"),
    sensitive_key: re(SENSITIVE, "i"),
    secret_syntax: re(
        &format!(
            r#"[\w-]*(?:{SENSITIVE})[\w-]*["']?\s*[:=]|--[\w-]*(?:password|token|secret|api[_-]?key|credential)[\w-]*(?:\s|=)|--(?:proxy-)?user(?:\s|=)|(?:^|\s)-[uU]"#
        ),
        "i",
    ),
    uri_credentials: re(r"([a-z][a-z0-9+.-]*:\/\/)[^/\r\n]*@", "gi"),
    token_literal: re(r"\b(?:gh[pousr]_|github_pat_|sk-)[a-zA-Z0-9_-]{12,}", "g"),
    key_like: re(r"^(?:--)?[\w-]+$", ""),
    user_key: re(r"^--(?:proxy-)?user$", "i"),
    user_flag: re(r"^--(?:proxy-)?user$|^-[uU]$", ""),
    flag_like: re(r"^--?[\w-]+$", ""),
    short_user_inline: re(r"^-[uU].+", ""),
});

pub(crate) fn group<'a>(m: &Match, text: &'a str, i: usize) -> Option<&'a str> {
    m.group(i).map(|r| &text[r])
}

/// `text.replace(re /g, f)`.
pub(crate) fn replace_all(re: &Regex, text: &str, f: impl Fn(&Match) -> String) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in re.find_iter(text) {
        out.push_str(&text[last..m.start()]);
        out.push_str(&f(&m));
        last = m.end();
    }
    out.push_str(&text[last..]);
    out
}

/// JavaScript's `s.slice(0, n)` in UTF-16 units.
pub(crate) fn js_prefix(s: &str, n: usize) -> &str {
    &s[..utf16_to_byte(s, n)]
}

fn strip_quotes(s: &str) -> &str {
    let quoted = s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')));
    if quoted { &s[1..s.len() - 1] } else { s }
}

/// `unwrapShellCommand`: the inner command of `zsh -lc '…'` and similar.
#[must_use]
pub fn unwrap_shell_command(command: &str) -> String {
    let trimmed = trim(command);
    let Some(inner) = RE
        .shell_wrapper
        .find(trimmed)
        .and_then(|m| group(&m, trimmed, 1))
    else {
        return trimmed.to_owned();
    };
    trim(strip_quotes(trim(inner))).to_owned()
}

/// `findStdoutRedirect`: a real stdout file redirect (`>`/`>>`, fd 1 only,
/// not `/dev/null`, not an fd dup).
fn find_stdout_redirect(command: &str) -> Option<(bool, String)> {
    for m in RE.stdout_redirect.find_iter(command) {
        let fd = group(&m, command, 2).unwrap_or("");
        let target = group(&m, command, 4).unwrap_or("");
        if !fd.is_empty() && fd != "1" || target.starts_with('&') {
            continue;
        }
        let path = strip_quotes(target);
        if path == "/dev/null" {
            continue;
        }
        return Some((group(&m, command, 3) == Some(">>"), path.to_owned()));
    }
    None
}

const COMMAND_TITLE_MAX: usize = 60;

/// `titleFromCommand`: the unwrapped command, whitespace collapsed, capped at 60.
#[must_use]
pub fn title_from_command(command: &str) -> String {
    let inner = unwrap_shell_command(command);
    let collapsed = replace_all(&RE.whitespace_run, &inner, |_| " ".into());
    let inner = trim(&collapsed);
    if inner.is_empty() {
        return "shell".into();
    }
    if utf16_len(inner) > COMMAND_TITLE_MAX {
        format!("{}…", js_prefix(inner, COMMAND_TITLE_MAX - 1))
    } else {
        inner.to_owned()
    }
}

/// `detectToolFromCommand`: a descriptive tool name for a shell command.
#[must_use]
pub fn detect_tool_from_command(command: &str) -> String {
    let inner = unwrap_shell_command(command);
    let first = inner.split(js_space).next().unwrap_or("");
    let cmd = match RE.first_word_dir.find(first) {
        Some(m) => &first[m.end()..],
        None => first,
    };
    if let Some((append, _)) = find_stdout_redirect(&inner) {
        return if append { "append_file" } else { "write_file" }.into();
    }
    let mapped = match cmd {
        "cat" => "read_file",
        "find" => "find",
        "ls" => "list",
        "grep" | "rg" => "search",
        "sed" => "edit_file",
        "mkdir" => "create_dir",
        "rm" => "delete",
        "cp" => "copy",
        "mv" => "move",
        "" | "cd" | "echo" => "shell",
        "python" | "python3" => "python",
        other => other,
    };
    mapped.to_owned()
}

/// `detectFileChangeFromCommand`: `(action, path)` of a shell write, in-place
/// edit, directory creation or deletion.
#[must_use]
pub fn detect_file_change_from_command(command: &str) -> Option<(&'static str, String)> {
    let inner = unwrap_shell_command(command);
    if let Some((append, path)) = find_stdout_redirect(&inner) {
        return Some((if append { "append" } else { "write" }, path));
    }
    if let Some(path) = RE.sed_edit.find(&inner).and_then(|m| group(&m, &inner, 1)) {
        return Some(("edit", strip_quotes(path).to_owned()));
    }
    for (pattern, action) in [(&RE.mkdir_create, "create_dir"), (&RE.rm_delete, "delete")] {
        if let Some(path) = pattern.find(&inner).and_then(|m| group(&m, &inner, 1))
            && !path.starts_with('-')
        {
            return Some((action, strip_quotes(path).to_owned()));
        }
    }
    None
}

fn is_word_break(c: char) -> bool {
    js_space(c) || matches!(c, ';' | '&' | '|' | '<' | '>')
}

/// The logging lexer of `redactedCommand`: each complete shell word as
/// `(start, end, unquoted value)`, byte offsets.
pub(crate) fn words(command: &str) -> Vec<(usize, usize, String)> {
    let chars: Vec<(usize, char)> = command.char_indices().collect();
    let at = |i: usize| chars.get(i).map_or(command.len(), |&(b, _)| b);
    let mut result = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if is_word_break(chars[i].1) {
            i += 1;
            continue;
        }
        let start = i;
        let mut quote: Option<char> = None;
        let mut value = String::new();
        while i < chars.len() {
            let c = chars[i].1;
            match quote {
                Some('\'') => {
                    if c == '\'' {
                        quote = None;
                    } else {
                        value.push(c);
                    }
                    i += 1;
                    continue;
                }
                _ if c == '\\' && i + 1 < chars.len() => {
                    let next = chars[i + 1].1;
                    if next != '\n' {
                        value.push(next);
                    }
                    i += 2;
                    continue;
                }
                Some(_) => {
                    if c == '"' {
                        quote = None;
                    } else {
                        value.push(c);
                    }
                    i += 1;
                    continue;
                }
                None => {}
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
                i += 1;
                continue;
            }
            if is_word_break(c) {
                break;
            }
            value.push(c);
            i += 1;
        }
        result.push((at(start), at(i), value));
    }
    result
}

/// `redactedCommand`: the command's structure with common credentials
/// replaced by `[REDACTED]`, capped at 2000 UTF-16 units. For logs only.
#[must_use]
pub fn redacted_command(command: &str) -> String {
    let p = &*RE;
    let source = replace_all(&p.secret_template, command, |_| "[REDACTED]".into());
    let mut output = String::with_capacity(source.len());
    let (mut cursor, mut redact_next) = (0, false);
    for (start, end, value) in words(&source) {
        let raw = &source[start..end];
        let key = value.find('=').map_or(value.as_str(), |e| &value[..e]);
        let has_equals = value.contains('=');
        let replacement = if redact_next {
            redact_next = false;
            "[REDACTED]".to_owned()
        } else if has_equals
            && p.key_like.find(key).is_some()
            && (p.sensitive_key.find(key).is_some() || p.user_key.find(key).is_some())
        {
            format!("{key}=[REDACTED]")
        } else if p.user_flag.find(&value).is_some()
            || p.flag_like.find(&value).is_some() && p.sensitive_key.find(key).is_some()
        {
            redact_next = true;
            raw.to_owned()
        } else if p.short_user_inline.find(&value).is_some() {
            format!("{}[REDACTED]", &value[..2])
        } else if p.secret_syntax.find(&value).is_some() {
            "[REDACTED]".to_owned()
        } else {
            let scrubbed = replace_all(&p.uri_credentials, &value, |m| {
                format!("{}[REDACTED]@", group(m, &value, 1).unwrap_or(""))
            });
            let scrubbed = replace_all(&p.token_literal, &scrubbed, |_| "[REDACTED]".into());
            if scrubbed == value {
                raw.to_owned()
            } else {
                scrubbed
            }
        };
        output.push_str(&source[cursor..start]);
        output.push_str(&replacement);
        cursor = end;
    }
    output.push_str(&source[cursor..]);
    js_prefix(&output, 2000).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_wrappers_unwrap_and_title() {
        assert_eq!(unwrap_shell_command("/bin/zsh -lc 'ls -la'"), "ls -la");
        assert_eq!(title_from_command("bash -c \"echo   hi\""), "echo hi");
        assert_eq!(title_from_command("   "), "shell");
        assert_eq!(detect_tool_from_command("/usr/bin/rg foo"), "search");
        assert_eq!(detect_tool_from_command("echo x >> out.txt"), "append_file");
        assert_eq!(detect_tool_from_command("ls 2>/dev/null"), "list");
    }

    #[test]
    fn file_changes_from_commands() {
        assert_eq!(
            detect_file_change_from_command("cat > 'a b.txt'"),
            Some(("write", "a b.txt".into()))
        );
        assert_eq!(
            detect_file_change_from_command("sed -i 's/a/b/' src/x.rs"),
            Some(("edit", "src/x.rs".into()))
        );
        assert_eq!(
            detect_file_change_from_command("rm -rf -v build"),
            Some(("delete", "build".into()))
        );
        assert_eq!(detect_file_change_from_command("echo hi >&2"), None);
    }

    #[test]
    fn redaction_keeps_structure() {
        assert_eq!(
            redacted_command("curl -u admin:pw https://x:y@h/p --token abc API_KEY=zz"),
            "curl -u [REDACTED] https://[REDACTED]@h/p --token [REDACTED] API_KEY=[REDACTED]"
        );
        assert_eq!(
            redacted_command("use {{secret:GH}} and ghp_abcdefghijklmnop"),
            "use [REDACTED] and [REDACTED]"
        );
    }
}
