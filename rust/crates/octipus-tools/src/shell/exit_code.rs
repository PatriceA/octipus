//! `interpretExit` (src/tools/shell/exit-code-semantics.ts): non-zero exit
//! codes that are normal answers (`grep` 1 = no match, `diff` 1 = files
//! differ, `test` 1 = false) are labelled so the agent does not retry
//! commands that worked. Only a single-segment command is interpreted.

use std::sync::LazyLock;

use regress::Regex;
use serde_json::{Value, json};

use super::positions::shell_command_segments;

/// `ExitInterpretation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitInterpretation {
    /// `ok`, `expected_nonzero` or `error`.
    pub outcome: &'static str,
    pub semantic: Option<&'static str>,
}

impl ExitInterpretation {
    const OK: Self = Self {
        outcome: "ok",
        semantic: None,
    };
    const ERROR: Self = Self {
        outcome: "error",
        semantic: None,
    };

    /// As Node serialises it (`semantic` omitted when absent).
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self.semantic {
            Some(s) => json!({ "outcome": self.outcome, "semantic": s }),
            None => json!({ "outcome": self.outcome }),
        }
    }
}

fn simple(bin: &str, code: i64) -> Option<&'static str> {
    match (bin, code) {
        ("grep" | "egrep" | "fgrep" | "rg", 1) => Some("no_match"),
        ("grep" | "egrep" | "fgrep" | "rg" | "diff" | "cmp", 2) => Some("error"),
        ("diff" | "cmp", 1) => Some("files_differ"),
        ("test" | "[", 1) => Some("false"),
        _ => None,
    }
}

fn git_subcommand(sub: &str, code: i64) -> Option<&'static str> {
    match (sub, code) {
        ("grep", 1) => Some("no_match"),
        ("grep", 2) => Some("error"),
        ("diff" | "diff-index" | "diff-tree", 1) => Some("has_changes"),
        _ => None,
    }
}

/// `.replace(/.*[/\\]/, '')`: JavaScript's `.` stops at line terminators.
static DIR_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r".*[/\\]").unwrap_or_else(|e| unreachable!("static pattern: {e}"))
});

/// `headCommand`: binary, first non-flag argument (after git's global
/// options) and the flags; empty `bin` unless exactly one segment.
fn head_command(cmd: &str) -> (String, Option<String>, Vec<String>) {
    let Some(segments) = shell_command_segments(cmd, None).filter(|s| s.len() == 1) else {
        return (String::new(), None, Vec::new());
    };
    let parts = &segments[0];
    let first = parts.first().cloned().unwrap_or_default();
    let bin = match DIR_PREFIX.find(&first) {
        Some(m) => format!("{}{}", &first[..m.start()], &first[m.end()..]),
        None => first,
    };
    let mut rest: &[String] = &parts[1..];
    if bin == "git" {
        const VALUE_FLAGS: &[&str] = &[
            "-C",
            "-c",
            "--git-dir",
            "--work-tree",
            "--namespace",
            "--config-env",
            "--super-prefix",
        ];
        while let Some(option) = rest.first().filter(|o| o.starts_with('-')) {
            let skip = if VALUE_FLAGS.contains(&option.as_str()) {
                2
            } else {
                1
            };
            let stop = option == "--";
            rest = rest.get(skip..).unwrap_or_default();
            if stop {
                break;
            }
        }
    }
    let arg1 = rest.iter().find(|p| !p.starts_with('-')).cloned();
    let flags = rest
        .iter()
        .filter(|p| p.starts_with('-'))
        .cloned()
        .collect();
    (bin, arg1, flags)
}

fn labelled(semantic: &'static str, stderr: &str) -> ExitInterpretation {
    if semantic == "error"
        || (semantic == "no_match" && !octipus_models::js::trim(stderr).is_empty())
    {
        ExitInterpretation {
            outcome: "error",
            semantic: Some("error"),
        }
    } else {
        ExitInterpretation {
            outcome: "expected_nonzero",
            semantic: Some(semantic),
        }
    }
}

/// `interpretExit(command, exitCode, stderr)`.
#[must_use]
pub fn interpret_exit(command: &str, exit_code: i64, stderr: &str) -> ExitInterpretation {
    if exit_code == 0 {
        return ExitInterpretation::OK;
    }
    let (bin, arg1, flags) = head_command(command);
    if bin.is_empty() {
        return ExitInterpretation::ERROR;
    }
    if bin == "git" {
        let sub = arg1.unwrap_or_default();
        return match git_subcommand(&sub, exit_code) {
            // `git diff` exits 1 for changes only with --exit-code.
            Some(_)
                if sub == "diff" && exit_code == 1 && !flags.iter().any(|f| f == "--exit-code") =>
            {
                ExitInterpretation::ERROR
            }
            Some(semantic) => labelled(semantic, stderr),
            None => ExitInterpretation::ERROR,
        };
    }
    simple(&bin, exit_code).map_or(ExitInterpretation::ERROR, |s| labelled(s, stderr))
}

#[cfg(test)]
mod tests {
    use super::interpret_exit;

    #[test]
    fn labels_normal_nonzero_exits() {
        assert_eq!(
            interpret_exit("/usr/bin/grep x y", 1, "").semantic,
            Some("no_match")
        );
        assert_eq!(interpret_exit("grep x y", 1, "denied").outcome, "error");
        assert_eq!(interpret_exit("git diff", 1, "").outcome, "error");
        assert_eq!(
            interpret_exit("git -C . diff --exit-code", 1, "").semantic,
            Some("has_changes")
        );
        assert_eq!(interpret_exit("grep foo x | head", 1, "").outcome, "error");
    }
}
