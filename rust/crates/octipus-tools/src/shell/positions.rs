//! `shellCommandSegments` (src/tools/shell/command-positions.ts): the argv of
//! every command a shell line runs, quote-aware, including commands inside
//! `$(…)`, backticks and subshells. Literal arguments and here-document
//! bodies never become segments; a body (or here-string) fed to a command
//! the judge calls executable comes back as `sh -c <body>`. Malformed or
//! unsupported input is `None`, so callers fall back to their conservative
//! scan.

use octipus_models::js::js_space;

/// The policy's `executableHeredoc`: does this pipeline run its stdin?
pub type HeredocJudge<'a> = &'a dyn Fn(&[Vec<String>]) -> bool;

/// Node's `scan` throws; any throw is `null`.
struct Malformed;

const MAX_DEPTH: usize = 24;

/// What a pending `<`/`>` token is.
#[derive(Clone, Copy)]
struct Redirect {
    heredoc: bool,
    strip_tabs: bool,
    here_string: bool,
}

struct Document {
    delimiter: String,
    quoted: bool,
    strip_tabs: bool,
    pipeline: usize,
}

/// The locals of one `scan` call.
#[derive(Default)]
struct Frame {
    segments: Vec<Vec<String>>,
    argv: Vec<String>,
    word: String,
    started: bool,
    quoted: bool,
    quote: Option<char>,
    pipeline: usize,
    commands: Vec<(Vec<String>, usize)>,
    redirect: Option<Redirect>,
    strings: Vec<(String, usize)>,
    documents: Vec<Document>,
}

impl Frame {
    fn token(&mut self) {
        if !self.started {
            return;
        }
        let word = std::mem::take(&mut self.word);
        match self.redirect {
            Some(r) if r.here_string => self.strings.push((word, self.pipeline)),
            Some(r) if r.heredoc => self.documents.push(Document {
                delimiter: word,
                quoted: self.quoted,
                strip_tabs: r.strip_tabs,
                pipeline: self.pipeline,
            }),
            Some(_) => {}
            None => self.argv.push(word),
        }
        self.started = false;
        self.quoted = false;
        self.redirect = None;
    }

    fn segment(&mut self) -> Result<(), Malformed> {
        self.token();
        if self.redirect.is_some() {
            return Err(Malformed);
        }
        if !self.argv.is_empty() {
            let argv = std::mem::take(&mut self.argv);
            self.segments.push(argv.clone());
            self.commands.push((argv, self.pipeline));
        }
        Ok(())
    }

    fn pipeline_commands(&self, pipeline: usize) -> Vec<Vec<String>> {
        self.commands
            .iter()
            .filter(|(_, p)| *p == pipeline)
            .map(|(argv, _)| argv.clone())
            .collect()
    }

    fn here_strings(&mut self, judge: Option<HeredocJudge<'_>>) {
        for (body, pipeline) in std::mem::take(&mut self.strings) {
            if judge.is_some_and(|j| j(&self.pipeline_commands(pipeline))) {
                self.segments.push(sh_c(body));
            }
        }
    }
}

fn sh_c(body: String) -> Vec<String> {
    vec!["sh".to_owned(), "-c".to_owned(), body]
}

/// `/^(?:\d+|\{[a-z_][a-z0-9_]*\})$/i`: a redirect's fd prefix.
fn fd_prefix(word: &str) -> bool {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    let Some(name) = word.strip_prefix('{').and_then(|w| w.strip_suffix('}')) else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

struct Scanner<'a> {
    cmd: Vec<char>,
    i: usize,
    judge: Option<HeredocJudge<'a>>,
}

impl Scanner<'_> {
    fn at(&self, k: usize) -> Option<char> {
        self.cmd.get(k).copied()
    }

    fn text(&self, from: usize, to: usize) -> String {
        self.cmd[from..to].iter().collect()
    }

    fn heredocs(&mut self, frame: &mut Frame, depth: usize) -> Result<(), Malformed> {
        let len = self.cmd.len();
        for document in std::mem::take(&mut frame.documents) {
            let start = self.i;
            let (mut end, mut after) = (len, len);
            while self.i < len {
                let line_end = self.cmd[self.i..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map(|p| p + self.i);
                let next = line_end.unwrap_or(len);
                let line = self.text(self.i, next);
                let line = if document.strip_tabs {
                    line.trim_start_matches('\t')
                } else {
                    &line
                };
                if line == document.delimiter {
                    end = self.i;
                    after = line_end.map_or(next, |n| n + 1);
                    break;
                }
                self.i = line_end.map_or(next, |n| n + 1);
            }
            if self
                .judge
                .is_some_and(|j| j(&frame.pipeline_commands(document.pipeline)))
            {
                // stdin to a shell (incl. `cat | sh`) is source even when the
                // delimiter was quoted.
                frame.segments.push(sh_c(self.text(start, end)));
            }
            // An unquoted body expands substitutions; its quotes are literal.
            if !document.quoted {
                self.i = start;
                while self.i < end {
                    let c = self.cmd[self.i];
                    let next = self.at(self.i + 1);
                    if c == '\\' && matches!(next, Some('$' | '`' | '\\' | '\n')) {
                        self.i += 2;
                        continue;
                    }
                    if c == '`' || (c == '$' && next == Some('(')) {
                        self.i += if c == '`' { 1 } else { 2 };
                        let stop = if c == '`' { '`' } else { ')' };
                        let inner = self.scan(Some(stop), depth + 1)?;
                        frame.segments.extend(inner);
                    } else {
                        self.i += 1;
                    }
                }
            }
            self.i = after;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn scan(&mut self, stop: Option<char>, depth: usize) -> Result<Vec<Vec<String>>, Malformed> {
        if depth > MAX_DEPTH {
            return Err(Malformed);
        }
        let mut f = Frame::default();
        let posix = !cfg!(windows);
        while self.i < self.cmd.len() {
            let c = self.cmd[self.i];
            let next = self.at(self.i + 1);
            if f.quote.is_none() && stop == Some(c) {
                self.i += 1;
                f.segment()?;
                f.here_strings(self.judge);
                return Ok(f.segments);
            }
            if f.quote == Some('\'') {
                if c == '\'' {
                    f.quote = None;
                } else {
                    f.word.push(c);
                }
                self.i += 1;
                continue;
            }
            if c == '\\' && posix {
                let Some(n) = next else {
                    return Err(Malformed); // trailing escape
                };
                if f.quote == Some('"') && !matches!(n, '$' | '`' | '"' | '\\' | '\n') {
                    f.word.push(c);
                }
                if n != '\n' {
                    f.word.push(n);
                    f.started = true;
                    f.quoted = true;
                }
                self.i += 2;
                continue;
            }
            if c == '`' || (c == '$' && next == Some('(')) {
                let end = if c == '`' { '`' } else { ')' };
                self.i += if c == '`' { 1 } else { 2 };
                let inner = self.scan(Some(end), depth + 1)?;
                f.segments.extend(inner);
                f.word.push_str("__substitution__");
                f.started = true;
                continue;
            }
            if f.quote == Some('"') {
                if c == '"' {
                    f.quote = None;
                } else {
                    f.word.push(c);
                }
                self.i += 1;
                continue;
            }
            if c == '\'' || c == '"' {
                f.quote = Some(c);
                f.started = true;
                f.quoted = true;
                self.i += 1;
                continue;
            }
            if c == '#' && !f.started {
                while self.i < self.cmd.len() && self.cmd[self.i] != '\n' {
                    self.i += 1;
                }
                continue;
            }
            if c == '<' || c == '>' {
                // A numeric prefix belongs to the redirect, not argv: 2>&1 cmd.
                if f.started && !f.quoted && fd_prefix(&f.word) {
                    f.word.clear();
                    f.started = false;
                } else {
                    f.token();
                }
                if f.redirect.is_some() {
                    return Err(Malformed);
                }
                self.i += 1;
                let heredoc = c == '<' && self.at(self.i) == Some('<');
                if self.at(self.i) == Some(c) {
                    self.i += 1;
                }
                let here_string = heredoc && self.at(self.i) == Some('<');
                if here_string || matches!(self.at(self.i), Some('&' | '|')) {
                    self.i += 1;
                }
                let strip_tabs = heredoc && self.at(self.i) == Some('-');
                if strip_tabs {
                    self.i += 1;
                }
                f.redirect = Some(Redirect {
                    heredoc: heredoc && !here_string,
                    strip_tabs,
                    here_string,
                });
                continue;
            }
            if (c == '{' || c == '}') && !f.started && next.is_none_or(|n| js_space(n) || n == ';')
            {
                f.segment()?;
                self.i += 1;
                continue;
            }
            if c == '(' {
                f.segment()?;
                self.i += 1;
                let inner = self.scan(Some(')'), depth + 1)?;
                f.segments.extend(inner);
                continue;
            }
            if matches!(c, ';' | '&' | '|' | '\n' | ')') {
                f.segment()?;
                let boolean_pipe = c == '|' && next == Some('|');
                let stderr_pipe = c == '|' && next == Some('&');
                self.i += if boolean_pipe || stderr_pipe { 2 } else { 1 };
                if c == '\n' {
                    self.heredocs(&mut f, depth)?;
                }
                if c != '|' || boolean_pipe {
                    f.pipeline += 1;
                }
                continue;
            }
            if js_space(c) {
                f.token();
                self.i += 1;
                continue;
            }
            f.word.push(c);
            f.started = true;
            self.i += 1;
        }
        if f.quote.is_some() || stop.is_some() {
            return Err(Malformed); // unclosed shell syntax
        }
        f.segment()?;
        f.here_strings(self.judge);
        Ok(f.segments)
    }
}

/// `shellCommandSegments(command, executableHeredoc?)`.
#[must_use]
pub fn shell_command_segments(
    command: &str,
    judge: Option<HeredocJudge<'_>>,
) -> Option<Vec<Vec<String>>> {
    let mut scanner = Scanner {
        cmd: command.chars().collect(),
        i: 0,
        judge,
    };
    scanner.scan(None, 0).ok()
}

#[cfg(test)]
mod tests {
    use super::shell_command_segments;

    fn seg(c: &str) -> Option<Vec<Vec<String>>> {
        shell_command_segments(c, None)
    }

    #[test]
    fn splits_quotes_substitutions_and_redirects() {
        assert_eq!(
            seg("echo 'a b' && 2>&1 ls $(id -u) > out"),
            Some(vec![
                vec!["echo".into(), "a b".into()],
                vec!["id".into(), "-u".into()],
                vec!["ls".into(), "__substitution__".into()],
            ])
        );
        assert_eq!(seg("echo 'open"), None);
        assert_eq!(seg("ls >"), None);
        let all = |_: &[Vec<String>]| true;
        assert_eq!(
            shell_command_segments("bash <<EOF\nrm x\nEOF\n", Some(&all)),
            Some(vec![
                vec!["bash".into()],
                vec!["sh".into(), "-c".into(), "rm x\n".into()],
            ])
        );
    }
}
