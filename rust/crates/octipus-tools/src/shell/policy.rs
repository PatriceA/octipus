//! The shell content policy (src/tools/shell/policy.ts): which commands are
//! refused outright, which answer to `execute_elevated` and which to
//! `execute_destructive`. Evaluated on the argv a command tokenizes to and on
//! the dequoted text, because `rm -rf '/'` and `'sudo' x` only match there.
//!
//! JavaScript semantics kept: `\s` is JavaScript whitespace, regular
//! expressions run in `regress` (ECMAScript), case folding is
//! `toLowerCase`.

use std::collections::HashSet;
use std::sync::LazyLock;

use octipus_models::js::{js_space, trim as js_trim};
use regress::Regex;

use super::owned_temp::without_owned_temp_cleanup;
use super::positions::shell_command_segments;

fn js_re(pattern: &str, flags: &str) -> Regex {
    Regex::with_flags(pattern, flags)
        .unwrap_or_else(|e| unreachable!("static pattern {pattern}: {e}"))
}

fn test(re: &Regex, text: &str) -> bool {
    re.find(text).is_some()
}

/// `text.split(/\s+/).filter(Boolean)`.
fn words(text: &str) -> Vec<String> {
    text.split(js_space)
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Node's segment `split`: at `&&`, `||` or one of `;&|()`, a newline or a
/// backtick; empty pieces kept.
fn split_segments(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < bytes.len() {
        let two = &bytes[i..bytes.len().min(i + 2)];
        let width = if two == b"&&" || two == b"||" {
            2
        } else {
            usize::from(matches!(
                bytes[i],
                b';' | b'&' | b'|' | b'\n' | b'(' | b')' | b'`'
            ))
        };
        if width == 0 {
            i += 1;
        } else {
            out.push(&text[start..i]);
            i += width;
            start = i;
        }
    }
    out.push(&text[start..]);
    out
}

/// `text.toLowerCase().replace(/[^\S\n]+/g, ' ')`.
fn lower_collapsed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.to_lowercase().chars() {
        if js_space(c) && c != '\n' {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// `tokenizeSafe`: argv for a command with no shell metacharacters, else
/// `None` (`;` `&` `|` `<` `>` `` ` `` `$(` `${` brace expansion, newline,
/// an unclosed quote, or no token at all).
#[must_use]
pub fn tokenize_safe(cmd: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = cmd.chars().collect();
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            let end = chars[i + 1..].iter().position(|&x| x == c)? + i + 1;
            let inside: String = chars[i + 1..end].iter().collect();
            if c == '"' && (inside.contains("$(") || inside.contains("${") || inside.contains('`'))
            {
                return None;
            }
            buf.push_str(&inside);
            i = end + 1;
            continue;
        }
        if js_space(c) {
            if !buf.is_empty() {
                tokens.push(std::mem::take(&mut buf));
            }
            i += 1;
            continue;
        }
        // POSIX only: on Windows `\` is the path separator.
        if c == '\\' && i + 1 < chars.len() && !cfg!(windows) {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == '{' && brace_expansion(&chars[i..]) {
            return None;
        }
        if c == '$' && matches!(chars.get(i + 1), Some('(' | '{')) {
            return None;
        }
        if matches!(c, ';' | '&' | '|' | '<' | '>' | '`' | '\n') {
            return None;
        }
        buf.push(c);
        i += 1;
    }
    if !buf.is_empty() {
        tokens.push(buf);
    }
    (!tokens.is_empty()).then_some(tokens)
}

/// `/^\{[^{}]*,[^{}]*\}/`: `{` then a comma before any brace, then a `}`.
fn brace_expansion(rest: &[char]) -> bool {
    let mut comma = false;
    for &c in &rest[1..] {
        match c {
            '{' => return false,
            '}' => return comma,
            ',' => comma = true,
            _ => {}
        }
    }
    false
}

/// Commands refused outright, whoever asks.
pub const BLOCKED_COMMANDS: &[&str] = &[
    "rm -rf /",
    "rm -rf ~",
    "rm -rf /*",
    "mkfs",
    ":(){:|:&};:",
    "dd if=/dev/random",
    "chmod -R 777 /",
    "chmod 777 /",
    "nc ",
    "ncat ",
    "netcat ",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
];

/// Commands that answer to the DENY-by-default `execute_elevated`.
pub const ELEVATED_COMMANDS: &[&str] = &[
    "sudo",
    "su",
    "chown",
    "chmod",
    "systemctl",
    "service",
    "apt",
    "apt-get",
    "yum",
    "dnf",
    "pacman",
    "docker",
    "podman",
    "mount",
    "umount",
    "iptables",
    "ip6tables",
    "nft",
    "kill",
    "pkill",
    "killall",
    "xkill",
    "taskkill",
    "wmic",
];

/// Entries refused wherever they appear (substring); the short words are
/// matched only in command position.
const MATCH_ANYWHERE: &[&str] = &[
    "rm -rf /",
    "rm -rf ~",
    "rm -rf /*",
    "mkfs",
    ":(){:|:&};:",
    "dd if=/dev/random",
    "chmod -R 777 /",
    "chmod 777 /",
];

const PROCESS_COMMANDS: &[&str] = &["shutdown", "reboot", "halt", "poweroff"];

const COMMAND_WRAPPERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "ksh",
    "dash",
    "ash",
    "fish",
    "env",
    "timeout",
    "nohup",
    "nice",
    "ionice",
    "setsid",
    "stdbuf",
    "script",
    "xargs",
    "time",
    "watch",
    "sudo",
    "su",
    "doas",
    "chroot",
    "unshare",
    "eval",
    "exec",
    "flock",
    "strace",
    "ltrace",
    "proxychains",
    "proxychains4",
    "runuser",
    "command",
    "busybox",
    "firejail",
    "systemd-run",
    "runner",
    "builtin",
    "if",
    "then",
    "else",
    "do",
    "while",
    "until",
    "!",
    "{",
];

const SHELLS: &[&str] = &["sh", "bash", "zsh", "ksh", "dash", "ash", "fish"];

/// The wrappers whose first positional is a path, not the command.
const TAKES_PATH_ARG: &[&str] = &["flock", "chroot", "unshare", "runuser", "script"];

/// Wrapper options that take a separate value, per wrapper (lowercase keys).
fn value_taking_flags(head: &str) -> &'static [&'static str] {
    match head {
        "env" => &["-u", "--unset", "-c", "--chdir"],
        "exec" => &["-a"],
        "systemd-run" => &[
            "-u",
            "--unit",
            "--description",
            "-p",
            "--property",
            "--uid",
            "--gid",
            "--working-directory",
        ],
        "firejail" => &["--profile", "--name", "--hostname", "--net", "--dns"],
        "timeout" => &["-s", "--signal", "-k", "--kill-after"],
        "nice" => &["-n", "--adjustment"],
        "ionice" => &["-c", "--class", "-n", "--classdata"],
        "strace" => &["-o", "--output", "-p", "--attach", "-e", "-s"],
        "ltrace" => &["-o", "-p", "-e", "-s"],
        "xargs" => &[
            "-i",
            "--replace",
            "-a",
            "--arg-file",
            "-n",
            "--max-args",
            "--max-procs",
            "-s",
            "-d",
            "--delimiter",
            "-e",
            "-l",
        ],
        "stdbuf" => &["-i", "--input", "-o", "--output", "-e", "--error"],
        "watch" => &["-n", "--interval"],
        "time" => &["-o", "--output", "-f", "--format"],
        "proxychains" | "proxychains4" => &["-f"],
        "sudo" => &["-u", "--user", "-g", "--group", "-p", "--prompt"],
        "su" => &["-s", "--shell"],
        "doas" => &["-u", "-C"],
        "runuser" => &["-u", "--user", "-g", "--group", "-s", "--shell"],
        "unshare" => &["--map-user", "--map-group", "--setgroups"],
        "script" => &["-l", "--log-out"],
        _ => &[],
    }
}

/// Flags whose value is a command line, per wrapper; `None` = the wrapper
/// has no entry (Node's `COMMAND_STRING_FLAGS[head]` undefined).
fn command_string_flags(head: &str) -> Option<&'static [&'static str]> {
    Some(match head {
        "env" => &["-s", "--split-string"],
        "sh" | "bash" | "zsh" | "fish" | "script" | "su" | "runuser" => &["-c", "--command"],
        "ksh" | "dash" | "ash" | "busybox" | "doas" | "sudo" => &["-c"],
        _ => return None,
    })
}

const MAX_PEEL_DEPTH: usize = 12;

struct Patterns {
    flag: Regex,
    wrapper_arg: Regex,
    wrapper_path_arg: Regex,
    placeholder: Regex,
    assignment: Regex,
    joined: Regex,
    shell_c: Regex,
    newer_xy: Regex,
    pre: Regex,
    pager: Regex,
    in_windows_shell: Regex,
    in_code: Regex,
    injection: Vec<Regex>,
}

static RE: LazyLock<Patterns> = LazyLock::new(|| Patterns {
    flag: js_re(r"^-{1,2}[a-z][a-z0-9-]*(?:=.*)?$", "i"),
    wrapper_arg: js_re(r"^(?:--|-?\d+(?:\.\d+)?[smhd]?)$", "i"),
    wrapper_path_arg: js_re(r"^[./~]|\/", ""),
    placeholder: js_re(r"^\{\}$|^%$", ""),
    assignment: js_re(r"^[a-z_][a-z0-9_]*=", "i"),
    joined: js_re(r"^(--?[a-z][a-z0-9-]*)=([\s\S]+)$", "i"),
    shell_c: js_re(r"^-[a-z]*c[a-z]*$", "i"),
    newer_xy: js_re(r"^-newer[a-z]{2}$", "i"),
    pre: js_re(r"^--pre(?:=|$)", ""),
    pager: js_re(r"^--open-files-in-pager(?:=|$)", ""),
    in_windows_shell: js_re(
        r"\b(remove-item|ri|rm|rd|rmdir|del|erase)\s([^;&|\n]*\s)?(-r\w*|\/s)\b|\bformat(-volume\b|\s+[a-z]:)",
        "i",
    ),
    in_code: js_re(
        r"\b(rmtree|removedirs|\bunlink\b|shutil\.rm|os\.remove|fs\.rm|rmSync|rmdirSync|unlinkSync|remove_entry|FileUtils\.rm|File\.delete)\b",
        "i",
    ),
    injection: [
        r";\s*rm\s+",
        r"\|\s*rm\s+",
        r"`.*rm.*`",
        r"\$\(.*rm.*\)",
        r">\s*\/dev\/sd",
        r">\s*\/dev\/hd",
        r"\|\s*curl\s+",
        r"\|\s*wget\s+",
        r"\|\s*nc\s+",
        r"\|\s*ncat\s+",
        r"\|\s*netcat\s+",
        r"`[^`]*`.*`[^`]*`",
        r"\$\(.*\).*\|\s*(curl|wget|nc|ncat|netcat)\s",
    ]
    .iter()
    .map(|p| js_re(p, "i"))
    .collect(),
});

/// A command's own name: no path, lowercase, no Windows executable suffix.
#[must_use]
pub fn basename(token: &str) -> String {
    let last = token.rsplit(['\\', '/']).next().unwrap_or_default();
    let lower = last.to_lowercase();
    for ext in [".exe", ".com", ".cmd", ".bat"] {
        if let Some(stem) = lower.strip_suffix(ext) {
            return stem.to_owned();
        }
    }
    lower
}

/// `DATA_SUFFIX` on the last dot-segment: a file's extension, not a
/// binary's name (`halt.json` vs `mkfs.ext4`).
fn looks_like_filename(after_match: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        "json", "yml", "yaml", "sh", "bash", "zsh", "js", "jsx", "ts", "tsx", "mjs", "cjs", "py",
        "rb", "go", "rs", "java", "php", "pl", "lua", "c", "h", "o", "a", "so", "cc", "cpp", "hpp",
        "cs", "swift", "kt", "scala", "sql", "css", "htm", "html", "shtm", "shtml", "txt", "md",
        "rst", "toml", "conf", "cfg", "ini", "xml", "lock", "log", "csv", "tsv", "env", "bak",
        "tmp", "gz", "zip", "tar", "snap", "test", "spec",
    ];
    let last = after_match.rsplit('.').next().unwrap_or_default();
    SUFFIXES.iter().any(|s| s.eq_ignore_ascii_case(last))
}

/// `dequotedForms`: the argv joined (when it tokenizes) and the text with
/// quotes and backslashes removed, lowercased, horizontal space collapsed.
fn dequoted_forms(command: &str) -> Vec<String> {
    let mut forms = Vec::new();
    if let Some(argv) = tokenize_safe(command) {
        forms.push(argv.join(" "));
    }
    let stripped: String = command
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '\\'))
        .collect();
    let stripped = js_trim(&stripped);
    if !stripped.is_empty() {
        forms.push(stripped.to_owned());
    }
    forms.iter().map(|f| lower_collapsed(f)).collect()
}

/// `candidateArgv`: a segment peeled of leading assignments and wrapper
/// chains, every step a candidate.
fn candidate_argv(segment: Vec<String>) -> Vec<Vec<String>> {
    let re = &*RE;
    let mut rest = segment;
    if rest.is_empty() {
        return Vec::new();
    }
    let mut candidates = vec![rest.clone()];
    for _ in 0..MAX_PEEL_DEPTH {
        let mut changed = false;
        let i = rest.iter().take_while(|t| test(&re.assignment, t)).count();
        if i > 0 {
            rest.drain(..i);
            changed = true;
            if !rest.is_empty() {
                candidates.push(rest.clone());
            }
        }
        if let Some(first) = rest.first().map(|t| basename(t))
            && COMMAND_WRAPPERS.contains(&first.as_str())
        {
            let takes_path = TAKES_PATH_ARG.contains(&first.as_str());
            let mut inline: Option<Vec<String>> = None;
            let mut j = 1;
            while j < rest.len() {
                let t = &rest[j];
                if let Some(m) = re.joined.find(t)
                    && let (Some(flag), Some(value)) = (m.group(1), m.group(2))
                    && command_string_flags(&first)
                        .is_some_and(|f| f.contains(&t[flag].to_lowercase().as_str()))
                {
                    let mut cmd = vec![t[value].to_owned()];
                    cmd.extend(rest[j + 1..].iter().cloned());
                    inline = Some(cmd);
                    break;
                }
                let prev = &rest[j - 1];
                let is_option_value = j > 1
                    && !prev.is_empty()
                    && value_taking_flags(&first).contains(&prev.to_lowercase().as_str());
                let name = basename(t);
                if !is_option_value
                    && (COMMAND_WRAPPERS.contains(&name.as_str())
                        || ELEVATED_COMMANDS.contains(&name.as_str()))
                {
                    break;
                }
                if !(test(&re.flag, t)
                    || test(&re.wrapper_arg, t)
                    || test(&re.placeholder, t)
                    || is_option_value
                    || (takes_path && test(&re.wrapper_path_arg, t)))
                {
                    break;
                }
                j += 1;
            }
            rest = inline.unwrap_or_else(|| rest[j..].to_vec());
            changed = true;
            if !rest.is_empty() {
                candidates.push(rest.clone());
            }
        }
        if !changed {
            break;
        }
    }
    candidates
}

fn command_candidates(segment: &str) -> Vec<String> {
    candidate_argv(words(segment))
        .into_iter()
        .map(|argv| head_joined(&argv))
        .collect()
}

/// `[basename(argv[0]), ...argv.slice(1)].join(' ')`.
fn head_joined(argv: &[String]) -> String {
    let mut parts = vec![basename(&argv[0])];
    parts.extend(argv[1..].iter().cloned());
    parts.join(" ")
}

/// `commandStringPayloads`: the arguments a wrapper runs as source.
fn command_string_payloads(candidate: &[String]) -> Vec<String> {
    let head = basename(&candidate[0]);
    let at = |k: usize| candidate.get(k).map(String::as_str);
    match head.as_str() {
        "eval" => return vec![candidate[1..].join(" ")],
        "trap" => {
            if candidate[1..].iter().any(|a| a == "-l" || a == "-p") {
                return Vec::new();
            }
            let payload = at(if at(1) == Some("--") { 2 } else { 1 });
            return match payload {
                Some(p) if !p.is_empty() && p != "-" => vec![p.to_owned()],
                _ => Vec::new(),
            };
        }
        "watch" => {
            let (mut i, mut exec) = (1, false);
            while i < candidate.len() && candidate[i].starts_with('-') {
                let option = &candidate[i];
                if option == "-x" || option == "--exec" {
                    exec = true;
                }
                i += if value_taking_flags("watch").contains(&option.to_lowercase().as_str()) {
                    2
                } else {
                    1
                };
                if option == "--" {
                    break;
                }
            }
            return if exec {
                Vec::new()
            } else {
                vec![candidate.get(i..).unwrap_or_default().join(" ")]
            };
        }
        _ => {}
    }
    let shell = SHELLS.contains(&head.as_str());
    let string_flags = command_string_flags(&head);
    if !shell && string_flags.is_none() {
        return Vec::new();
    }
    let mut i = 1;
    while i < candidate.len() {
        let token = &candidate[i];
        if token == "--" {
            break;
        }
        let (name, value) = match token.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (token.as_str(), None),
        };
        let string_flag = string_flags.is_some_and(|f| f.contains(&name.to_lowercase().as_str()))
            || (shell && test(&RE.shell_c, name));
        if string_flag {
            return vec![
                value.map_or_else(|| at(i + 1).unwrap_or_default().to_owned(), str::to_owned),
            ];
        }
        if (shell && ["-o", "-O", "--rcfile", "--init-file"].contains(&token.as_str()))
            || value_taking_flags(&head).contains(&token.to_lowercase().as_str())
        {
            i += 2;
            continue;
        }
        if !(head == "env" && test(&RE.assignment, token)) {
            // A script or env payload ends the launcher's options.
            if (shell || head == "env") && !token.starts_with('-') {
                break;
            }
        }
        i += 1;
    }
    Vec::new()
}

/// `executableHeredoc`: stdin is data only for known data consumers.
fn executable_heredoc(pipeline: &[Vec<String>]) -> bool {
    !pipeline.iter().all(|argv| data_only_consumer(argv, 0))
}

fn data_only_consumer(argv: &[String], depth: usize) -> bool {
    const TRANSPARENT: &[&str] = &[
        "env", "timeout", "nohup", "nice", "ionice", "setsid", "stdbuf", "time", "command", "exec",
        "builtin",
    ];
    const DATA: &[&str] = &[
        "cat", "echo", "printf", "head", "tail", "wc", "grep", "egrep", "fgrep", "rg",
    ];
    if depth > MAX_PEEL_DEPTH {
        return false;
    }
    for candidate in candidate_argv(argv.to_vec()) {
        if test(&RE.assignment, &candidate[0]) {
            continue;
        }
        let head = basename(&candidate[0]);
        if TRANSPARENT.contains(&head.as_str()) {
            continue;
        }
        if SHELLS.contains(&head.as_str()) {
            let payloads = command_string_payloads(&candidate);
            return !payloads.is_empty()
                && payloads.iter().all(|source| {
                    shell_command_segments(source, None).is_some_and(|commands| {
                        commands.iter().all(|c| data_only_consumer(c, depth + 1))
                    })
                });
        }
        if DATA.contains(&head.as_str()) {
            return !candidate.iter().any(|a| test(&RE.pre, a));
        }
        return head == "git"
            && candidate.get(1).is_some_and(|a| a == "grep")
            && !candidate.iter().any(|a| test(&RE.pager, a));
    }
    false
}

/// `positionCandidates`: the heads a command actually runs, after
/// transparent launchers; an unparseable command falls back to every token.
fn position_candidates(command: &str, depth: usize) -> Vec<String> {
    let judge = |p: &[Vec<String>]| executable_heredoc(p);
    let segments = shell_command_segments(command, Some(&judge));
    match segments {
        Some(segments) if depth <= MAX_PEEL_DEPTH => segments
            .into_iter()
            .flat_map(|argv| argv_positions(argv, depth))
            .collect(),
        _ => dequoted_forms(command)
            .iter()
            .flat_map(|form| {
                split_runs(form, |c| {
                    js_space(c) || matches!(c, ';' | '&' | '|' | '(' | ')' | '\n' | '`')
                })
            })
            .map(|t| basename(&t))
            .collect(),
    }
}

/// The commands `command` runs, each as `<program> <arguments>` in lower
/// case, seen through wrappers such as `timeout` and `bash -c`.
#[must_use]
pub fn command_positions(command: &str) -> Vec<String> {
    position_candidates(command, 0)
}

/// `text.split(/[<class>]+/)`: separators collapse, empty ends kept.
fn split_runs(text: &str, sep: impl Fn(char) -> bool) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut in_sep = false;
    for c in text.chars() {
        if sep(c) {
            if !in_sep {
                out.push(String::new());
            }
            in_sep = true;
        } else {
            in_sep = false;
            if let Some(last) = out.last_mut() {
                last.push(c);
            }
        }
    }
    out
}

const FIND_VALUE_OPTIONS: &[&str] = &[
    "-D",
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-lname",
    "-ilname",
    "-type",
    "-xtype",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-perm",
    "-size",
    "-links",
    "-inum",
    "-samefile",
    "-newer",
    "-anewer",
    "-cnewer",
    "-mtime",
    "-mmin",
    "-atime",
    "-amin",
    "-ctime",
    "-cmin",
    "-used",
    "-printf",
    "-fprint",
    "-fprint0",
    "-fls",
    "-maxdepth",
    "-mindepth",
    "-regextype",
    "-context",
    "-fstype",
];

fn argv_positions(argv: Vec<String>, depth: usize) -> Vec<String> {
    if depth > MAX_PEEL_DEPTH {
        return argv.iter().map(|t| basename(t)).collect();
    }
    let candidates = candidate_argv(argv);
    let payloads: Vec<String> = candidates
        .iter()
        .flat_map(|c| command_string_payloads(c))
        .filter(|p| !p.is_empty())
        .collect();
    let mut result = Vec::new();
    for candidate in &candidates {
        // Source is parsed recursively, never read as a program path.
        if !payloads.contains(&candidate[0]) {
            result.push(head_joined(candidate).to_lowercase());
        }
        if basename(&candidate[0]) == "find" {
            let mut i = 1;
            while i < candidate.len() {
                let arg = candidate[i].as_str();
                if FIND_VALUE_OPTIONS.contains(&arg) || test(&RE.newer_xy, arg) {
                    i += 2;
                    continue;
                }
                if arg == "-fprintf" {
                    i += 3;
                    continue;
                }
                if !["-exec", "-execdir", "-ok", "-okdir"].contains(&arg) {
                    i += 1;
                    continue;
                }
                let mut end = i + 1;
                while end < candidate.len() && candidate[end] != ";" && candidate[end] != "+" {
                    end += 1;
                }
                result.extend(argv_positions(candidate[i + 1..end].to_vec(), depth + 1));
                i = end + 1;
            }
        }
    }
    for payload in &payloads {
        result.extend(position_candidates(payload, depth + 1));
    }
    result
}

/// `headOfSegmentIs`: does a candidate start with `name` as a program?
fn head_of_segment_is(name: &str, candidates: &[String]) -> bool {
    let b = js_trim(&name.to_lowercase()).to_owned();
    if b.is_empty() {
        return false;
    }
    for candidate in candidates {
        let Some(after) = candidate.strip_prefix(b.as_str()) else {
            continue;
        };
        match after.chars().next() {
            None => return true,
            Some(c) if js_space(c) || c == '/' || c == '~' => return true,
            Some('-') => {
                // A dashed name ending in a file extension is a script.
                let remainder = after.split(js_space).next().unwrap_or_default();
                let last = remainder.rsplit('.').next().unwrap_or_default();
                if !looks_like_filename(last) {
                    return true;
                }
            }
            Some(_) => {}
        }
    }
    false
}

/// `invokesCommand`: does any token of any segment start with `name`?
fn invokes_command(text: &str, name: &str) -> bool {
    let b = js_trim(&name.to_lowercase()).to_owned();
    if b.is_empty() {
        return false;
    }
    let needs_args = name.ends_with(' ');
    for segment in split_segments(text) {
        let tokens: Vec<&str> = segment
            .split(|c: char| js_space(c) || matches!(c, '{' | '}' | '$'))
            .filter(|t| !t.is_empty())
            .collect();
        for (i, raw) in tokens.iter().enumerate() {
            if needs_args && i == tokens.len() - 1 {
                continue;
            }
            let token = basename(raw);
            let Some(after) = token.strip_prefix(b.as_str()) else {
                continue;
            };
            match after.chars().next() {
                None | Some('/' | '~') => return true,
                Some('.') => {
                    if !looks_like_filename(&after[1..]) {
                        return true;
                    }
                }
                Some(_) => {}
            }
        }
    }
    false
}

/// `matchElevatedCommand`: the elevated program a command runs, else `None`.
#[must_use]
pub fn match_elevated_command(command: &str) -> Option<&'static str> {
    let candidates = position_candidates(command, 0);
    ELEVATED_COMMANDS
        .iter()
        .copied()
        .find(|e| head_of_segment_is(e, &candidates))
}

/// `matchDestructiveCommand`: how a command destroys work irreversibly.
#[must_use]
pub fn match_destructive_command(command: &str) -> Option<String> {
    let mut command = command.to_owned();
    if let Some(argv) = tokenize_safe(&command)
        && ["node", "nodejs"].contains(&basename(&argv[0]).as_str())
        && argv.len() >= 3
        && argv[argv.len() - 2] == "-e"
        && (argv.len() == 3 || (argv.len() == 4 && argv[1] == "--input-type=module"))
    {
        let source = without_owned_temp_cleanup(&argv[argv.len() - 1]);
        command = format!("node -e {}", serde_json::Value::String(source));
    }
    let mut forms = vec![js_trim(&command).to_lowercase()];
    forms.extend(dequoted_forms(&command));

    // Inline source is matched on the whole command: the segment splitter
    // cuts on the very characters source is made of.
    for form in &forms {
        if let Some(hit) = inline_interpreter_destruction(form) {
            return Some(hit);
        }
    }
    for form in &forms {
        for segment in split_segments(form) {
            for candidate in command_candidates(segment) {
                if let Some(hit) = destructive_form(&candidate) {
                    return Some(hit.to_owned());
                }
            }
        }
    }
    None
}

/// `*`, `./*`, `.*`, `dir/*`: a glob that names no extension or stem.
fn unbounded_glob(a: &str) -> bool {
    a == "*" || a == ".*" || a.ends_with("/*") || a.ends_with("/.*")
}

fn destructive_form(candidate: &str) -> Option<&'static str> {
    const EXEC_BINARIES: &[&str] = &["rm", "unlink", "shred", "truncate", "rmdir"];
    let tokens = words(candidate);
    let head = tokens.first()?;
    let args = &tokens[1..];
    let short_flag = |ch: char| {
        args.iter().any(|a| {
            let mut cs = a.chars();
            cs.next() == Some('-') && cs.next().is_some_and(|c| c != '-') && a[1..].contains(ch)
        })
    };
    let has = |names: &[&str]| names.iter().any(|n| args.iter().any(|a| a == n));
    match head.as_str() {
        "rm" => {
            if short_flag('r') || has(&["--recursive"]) {
                Some("rm -r")
            } else if args
                .iter()
                .any(|a| !a.starts_with('-') && unbounded_glob(a))
            {
                Some("rm <glob>")
            } else {
                None
            }
        }
        "shred" => Some("shred"),
        "truncate" => Some("truncate"),
        "dd" => args
            .iter()
            .any(|a| a.starts_with("of="))
            .then_some("dd of="),
        "rd" | "rmdir" => has(&["/s"]).then_some("rmdir /s"),
        "del" | "erase" => has(&["/s"]).then_some("del /s"),
        "format" => args
            .iter()
            .any(|a| {
                let b = a.as_bytes();
                b.len() == 2 && b[0].is_ascii_lowercase() && b[1] == b':'
            })
            .then_some("format"),
        "rsync" => has(&[
            "--delete",
            "--delete-after",
            "--delete-before",
            "--delete-during",
            "--delete-excluded",
        ])
        .then_some("rsync --delete"),
        "find" => {
            if has(&["-delete"]) {
                return Some("find -delete");
            }
            // The binary `-exec` runs is the token that follows it.
            let at = args.iter().position(|a| a == "-exec" || a == "-execdir")?;
            let run = basename(args.get(at + 1)?);
            EXEC_BINARIES
                .iter()
                .copied()
                .find(|b| *b == run)
                .map(|b| match b {
                    "rm" => "find -exec rm",
                    "unlink" => "find -exec unlink",
                    "shred" => "find -exec shred",
                    "truncate" => "find -exec truncate",
                    _ => "find -exec rmdir",
                })
        }
        "git" => {
            if has(&["reset"]) && has(&["--hard"]) {
                Some("git reset --hard")
            } else if has(&["clean"]) && (short_flag('f') || has(&["--force"])) {
                Some("git clean -f")
            } else if has(&["push"]) && (has(&["--force", "--force-with-lease"]) || short_flag('f'))
            {
                Some("git push --force")
            } else if has(&["checkout"]) && has(&["."]) {
                Some("git checkout .")
            } else if has(&["worktree"])
                && has(&["remove"])
                && (has(&["--force"]) || short_flag('f'))
            {
                Some("git worktree remove --force")
            } else {
                None
            }
        }
        _ => None,
    }
}

/// An interpreter handed inline source runs whatever that source says.
fn inline_interpreter_destruction(form: &str) -> Option<String> {
    const WINDOWS_SHELLS: &[&str] = &["powershell", "pwsh", "cmd"];
    const INTERPRETERS: &[&str] = &[
        "python",
        "python2",
        "python3",
        "node",
        "nodejs",
        "perl",
        "ruby",
        "php",
        "deno",
        "bun",
        "powershell",
        "pwsh",
        "cmd",
    ];
    const INLINE_CODE_FLAGS: &[&str] = &[
        "-c",
        "-e",
        "--eval",
        "-E",
        "--exec",
        "-command",
        "/c",
        "/k",
        "-encodedcommand",
        "-enc",
        "-ec",
    ];
    const ENCODED_FLAGS: &[&str] = &["-encodedcommand", "-enc", "-ec", "-e"];
    let tokens = words(form);
    let at = tokens
        .iter()
        .position(|t| INTERPRETERS.contains(&basename(t).as_str()))?;
    let flags: Vec<&String> = tokens[at + 1..]
        .iter()
        .filter(|t| INLINE_CODE_FLAGS.contains(&t.as_str()))
        .collect();
    if flags.is_empty() {
        return None;
    }
    let name = basename(&tokens[at]);
    if !WINDOWS_SHELLS.contains(&name.as_str()) {
        return test(&RE.in_code, form).then(|| format!("{name} inline code"));
    }
    // Base64 source is unreadable to a keyword scan: it goes to a human.
    if name != "cmd" && flags.iter().any(|f| ENCODED_FLAGS.contains(&f.as_str())) {
        return Some(format!("{name} encoded command"));
    }
    test(&RE.in_windows_shell, form).then(|| format!("{name} inline code"))
}

/// `commandPolicyViolation`: why the content policy refuses a command.
#[must_use]
pub fn command_policy_violation(command: &str) -> Option<String> {
    let raw = js_trim(command);
    let mut forms = vec![lower_collapsed(raw)];
    forms.extend(dequoted_forms(command));

    let positions = position_candidates(command, 0);
    let judge = |p: &[Vec<String>]| executable_heredoc(p);
    let malformed = shell_command_segments(command, Some(&judge)).is_none();
    for blocked in PROCESS_COMMANDS {
        let hit = if malformed {
            invokes_command(command, blocked)
        } else {
            head_of_segment_is(blocked, &positions)
        };
        if hit {
            return Some(format!("Blocked command detected: {blocked}"));
        }
    }
    let anywhere: HashSet<&str> = MATCH_ANYWHERE.iter().copied().collect();
    for form in &forms {
        let squeezed: String = form.chars().filter(|c| !js_space(*c)).collect();
        for blocked in BLOCKED_COMMANDS {
            if PROCESS_COMMANDS.contains(blocked) {
                continue;
            }
            let b = blocked.to_lowercase();
            let hit = if anywhere.contains(blocked) {
                let trimmed = js_trim(&b);
                form.contains(trimmed)
                    // Squeezing defeats `rm  -rf  /`, never for bare words.
                    || (!trimmed.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                        && squeezed.contains(&b.chars().filter(|c| !js_space(*c)).collect::<String>()))
            } else {
                invokes_command(form, &b)
            };
            if hit {
                return Some(format!("Blocked command detected: {blocked}"));
            }
        }
    }
    for form in &forms {
        if RE.injection.iter().any(|p| test(p, form)) {
            return Some("Potential command injection detected".to_owned());
        }
    }
    None
}

/// `ShellTool.resolvePermissionAction`: elevation first (DENY by default),
/// then destruction, else `execute`.
#[must_use]
pub fn permission_action(command: &str) -> &'static str {
    if match_elevated_command(command).is_some() {
        "execute_elevated"
    } else if match_destructive_command(command).is_some() {
        "execute_destructive"
    } else {
        "execute"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_patterns_compile() {
        LazyLock::force(&RE);
    }

    #[test]
    fn spot_checks() {
        assert_eq!(
            tokenize_safe("rm -rf '/'"),
            Some(vec!["rm".into(), "-rf".into(), "/".into()])
        );
        assert_eq!(tokenize_safe("echo {a,b}"), None);
        assert_eq!(
            command_policy_violation("true && rm -rf '/'").as_deref(),
            Some("Blocked command detected: rm -rf /")
        );
        assert_eq!(command_policy_violation("npm run sync tests"), None);
        assert_eq!(match_elevated_command("env -u FOO sudo id"), Some("sudo"));
        assert_eq!(match_elevated_command("bash scripts/build.sh docker"), None);
        assert_eq!(
            match_destructive_command("rm -rf build").as_deref(),
            Some("rm -r")
        );
        assert_eq!(match_destructive_command("rm dist/*.js"), None);
        assert_eq!(permission_action("sudo rm -rf x"), "execute_elevated");
        assert_eq!(split_segments("a&&b|c"), vec!["a", "b", "c"]);
        assert_eq!(
            split_runs(" a;b ", |c| c == ' ' || c == ';'),
            vec!["", "a", "b", ""]
        );
    }
}
