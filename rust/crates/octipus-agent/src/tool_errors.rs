//! What kind of failure a tool's error text describes: recorded with every
//! call (the text itself never is) and, in the `recovery` experiment, what
//! decides whether the same call may run again.

use octipus_models::{ToolCall, ToolSpec};
use serde_json::Value;

/// The kind of a failed tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// A permission, policy or approval said no.
    Denied,
    /// A skill or tool that does not exist or is not the agent's.
    InvalidReference,
    InvalidArguments,
    NotFound,
    /// The file system said no. Unlike [`Self::Denied`] the agent may fix it.
    FileAccess,
    /// A codemode script that threw.
    Script,
    /// A timeout, a dropped connection, a rate limit: may pass by itself.
    Transient,
    /// Refused here, without running.
    NotRun,
    Other,
}

impl ErrorClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Denied => "denied",
            Self::InvalidReference => "invalid_reference",
            Self::InvalidArguments => "invalid_arguments",
            Self::NotFound => "not_found",
            Self::FileAccess => "file_access",
            Self::Script => "script",
            Self::Transient => "transient",
            Self::NotRun => "not_run",
            Self::Other => "other",
        }
    }

    // ponytail: read from the text, as tools fail with a `String`; a typed
    // tool error would replace the phrase lists. An unknown text is `Other`,
    // which changes nothing.
    /// The class of a tool's error text.
    #[must_use]
    pub fn of(error: &str) -> Self {
        let head: String = error.chars().take(400).collect::<String>().to_lowercase();
        let any = |phrases: &[&str]| phrases.iter().any(|p| head.contains(p));
        if head.starts_with("not run:") {
            Self::NotRun
        } else if head.starts_with("script failed (") {
            if head.starts_with("script failed (timeout") {
                Self::Transient
            } else {
                Self::Script
            }
        } else if ["eacces:", "eperm:"].iter().any(|c| head.starts_with(c))
            || any(&["(os error 13)", "(os error 1)"])
        {
            Self::FileAccess
        } else if any(&[
            "permission denied",
            "denied by",
            "was denied",
            "not allowed",
            "not permitted",
            "requires approval",
            "read-only turn",
            "plan mode",
        ]) {
            Self::Denied
        } else if any(&[
            "unknown skill",
            "assigned to the agent role",
            "no directory bundle",
            "unknown tool",
            "tool not found",
            "is not available on this backend",
        ]) {
            Self::InvalidReference
        } else if any(&[
            "missing required",
            "must be a string",
            "must be strings",
            "must be a non-empty string",
            "expected skill_id",
            "unknown argument",
            "use a relative skill path",
            "only packaged python",
        ]) {
            Self::InvalidArguments
        } else if any(&["no such file", "not found", "does not exist", "enoent"]) {
            Self::NotFound
        } else if any(&[
            "timed out",
            "timeout",
            "temporarily unavailable",
            "connection reset",
            "econnreset",
            "rate limit",
            "too many requests",
            "service unavailable",
        ]) {
            Self::Transient
        } else {
            Self::Other
        }
    }

    /// The call fails again however often it is repeated, whatever else
    /// succeeds in between.
    pub(crate) const fn permanent(self) -> bool {
        matches!(
            self,
            Self::Denied | Self::InvalidReference | Self::InvalidArguments
        )
    }

    /// The call fails again unless something else changed first. Not a
    /// script: what it waited for may have changed by itself.
    pub(crate) const fn deterministic(self) -> bool {
        self.permanent() || matches!(self, Self::NotFound | Self::FileAccess)
    }
}

/// Reads without an effect, which may run a second time after a transient
/// failure. Nothing else is ever repeated without the model asking.
pub(crate) fn safe_read(name: &str) -> bool {
    matches!(
        name,
        "filesystem__read_file"
            | "filesystem__list_directory"
            | "filesystem__search_files"
            | "list_tools"
            | "describe_tool"
            | "list_skills"
            | "read_skill_resource"
    )
}

/// The tools that only serve registered skills.
pub(crate) fn skill_tool(name: &str) -> bool {
    matches!(
        name,
        "get_skill" | "read_skill_resource" | "run_skill_script"
    )
}

/// What is wrong with `call` that is certain before it runs: a missing
/// argument, or a skill path the skill tools always reject.
pub(crate) fn invalid_call(call: &ToolCall, spec: &ToolSpec) -> Option<String> {
    let Some(args) = call.arguments.as_object() else {
        return Some(format!("{} expects one argument object.", call.name));
    };
    let missing: Vec<&str> = spec
        .parameters
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|k| args.get(*k).is_none_or(Value::is_null))
        .collect();
    if !missing.is_empty() {
        return Some(format!(
            "{} is missing required arguments: {}.",
            call.name,
            missing.join(", ")
        ));
    }
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    match call.name.as_str() {
        "run_skill_script" if text("script").is_some_and(|s| !is_bundle_path(s, true)) => Some(
            "run_skill_script: 'script' must be the relative path of a .py file packaged with the skill, not a command or a file of the task.".into(),
        ),
        "read_skill_resource" if text("path").is_some_and(|s| !is_bundle_path(s, false)) => Some(
            "read_skill_resource: 'path' must be relative to the skill's own bundle, not a file of the task.".into(),
        ),
        _ => None,
    }
}

fn is_bundle_path(path: &str, script: bool) -> bool {
    let p = std::path::Path::new(path);
    !p.is_absolute()
        && !path.contains("..")
        && (!script || p.extension().is_some_and(|e| e == "py"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classes_follow_the_tools_own_messages() {
        for (text, class) in [
            ("Permission denied for shell.run: no", ErrorClass::Denied),
            (
                "Skill script execution is unavailable in plan mode.",
                ErrorClass::Denied,
            ),
            (
                "Script execution requires this skill to be assigned to the agent role.",
                ErrorClass::InvalidReference,
            ),
            ("Unknown skill 'x'. For files", ErrorClass::InvalidReference),
            (
                "skill_id and path must be strings.",
                ErrorClass::InvalidArguments,
            ),
            (
                "No such file or directory (os error 2)",
                ErrorClass::NotFound,
            ),
            (
                "EACCES: permission denied, open '/w/a'",
                ErrorClass::FileAccess,
            ),
            ("Permission denied (os error 13)", ErrorClass::FileAccess),
            (
                "Script failed (script, 2 tool calls): Error: No such file",
                ErrorClass::Script,
            ),
            (
                "Script failed (timeout, 1 tool call): x",
                ErrorClass::Transient,
            ),
            ("request timed out", ErrorClass::Transient),
            ("Not run: this exact call", ErrorClass::NotRun),
            ("boom", ErrorClass::Other),
        ] {
            assert_eq!(ErrorClass::of(text), class, "{text}");
        }
    }

    #[test]
    fn invalid_calls_are_known_before_they_run_and_valid_skill_use_passes() {
        let check = |name: &str, required: Value, args: Value| {
            let spec = ToolSpec {
                name: name.into(),
                description: String::new(),
                parameters: json!({"required": required}),
                strict: false,
            };
            let call = ToolCall {
                id: "c".into(),
                name: name.into(),
                arguments: args,
            };
            invalid_call(&call, &spec)
        };
        let script = |s: &str| {
            check(
                "run_skill_script",
                json!(["skill_id", "script"]),
                json!({"skill_id": "s", "script": s}),
            )
        };
        assert!(script("scripts/render.py").is_none());
        assert!(script("my scripts/render.py").is_none());
        for bad in ["cat README.md", "/abs/x.py", "../x.py"] {
            assert!(script(bad).is_some(), "{bad}");
        }
        let read = |p: &str| {
            check(
                "read_skill_resource",
                json!(["skill_id", "path"]),
                json!({"skill_id": "s", "path": p}),
            )
        };
        assert!(read("schemas/a.json").is_none() && read("examples").is_none());
        assert!(read("/work/README.md").is_some());
        assert!(
            check("t", json!(["a", "b"]), json!({"a": 1, "b": null}))
                .unwrap()
                .contains("arguments: b.")
        );
        assert!(check("t", json!([]), json!([1])).is_some());
        assert!(check("t", json!(null), json!({})).is_none());
    }
}
