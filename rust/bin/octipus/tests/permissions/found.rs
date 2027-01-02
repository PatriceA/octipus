//! What the calls found, and checks it against what is expected.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::expected::{MEANT, PUBLIC, UNPROVEN};
use super::seed::MARK;

#[derive(Default)]
pub struct Found {
    /// Every answer, for reading.
    pub all: String,
    /// Status and error text (or none) per operation and person.
    answers: BTreeMap<String, BTreeMap<String, BTreeSet<(u16, String)>>>,
    wrong: Vec<(String, String, String)>,
}

/// What this person must not see. Carol reads the shared space.
fn hidden_from(who: &str) -> &'static str {
    match who {
        "alice" => "\u{0}",
        "carol" => "alice-private own",
        _ => MARK,
    }
}

/// The error in an answer, or how it begins. Many old routes send an error with
/// status 200.
fn error_of(text: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let text = value["error"].as_str().unwrap_or(text);
    text.chars().take(40).collect()
}

/// Each health check has its own address, with and without a last slash.
fn public(operation: &str) -> bool {
    operation.starts_with("GET /api/health/") || PUBLIC.iter().any(|(o, _)| *o == operation)
}

impl Found {
    /// With what another part found.
    pub fn add(&mut self, other: Self) {
        self.all += &other.all;
        self.wrong.extend(other.wrong);
        for (operation, people) in other.answers {
            let mine = self.answers.entry(operation).or_default();
            for (who, answers) in people {
                mine.entry(who).or_default().extend(answers);
            }
        }
    }

    pub fn answer(
        &mut self,
        who: &str,
        operation: &str,
        url: &str,
        space: Option<&str>,
        (status, text): &(u16, String),
    ) {
        if operation.starts_with("WS ") && text.is_empty() {
            return;
        }
        writeln!(
            self.all,
            "{who} {operation} {status} {url} {space:?} {text:.400}"
        )
        .unwrap();
        self.answers
            .entry(operation.into())
            .or_default()
            .entry(who.into())
            .or_default()
            .insert((*status, error_of(text)));
        if let Some(at) = text.find(hidden_from(who)) {
            let near: String = text[at..].chars().take(200).collect();
            self.wrong.push((
                who.into(),
                operation.into(),
                format!("sees \"{near}\" ({status} {url} in {space:?})"),
            ));
        }
        if who == "nobody" && (200..300).contains(status) && !public(operation) {
            self.wrong.push((
                who.into(),
                operation.into(),
                format!("gets {status}: {text:.200}"),
            ));
        }
        if *status == 0 && !operation.starts_with("WS ") {
            self.wrong
                .push((who.into(), operation.into(), format!("no answer: {text}")));
        }
    }

    pub fn changes(
        &mut self,
        who: &str,
        operation: &str,
        before: &mut BTreeMap<String, String>,
        after: BTreeMap<String, String>,
    ) {
        for (table, now) in &after {
            if before.get(table) != Some(now) {
                self.wrong.push((
                    who.into(),
                    operation.into(),
                    format!("changes {table}: {:?} -> {now}", before.get(table)),
                ));
            }
        }
        *before = after;
    }

    pub fn check(&self) {
        let mut out = String::new();
        let meant =
            |who: &str, operation: &str| MEANT.iter().any(|(w, o, _)| *w == who && *o == operation);
        for (who, operation, what) in &self.wrong {
            if !meant(who, operation) {
                writeln!(out, "{who} {operation} {what}").unwrap();
            }
        }
        for (who, operation, _) in MEANT {
            if !self
                .wrong
                .iter()
                .any(|(w, o, _)| w == who && o == operation)
            {
                writeln!(out, "MEANT needs no {who} {operation}").unwrap();
            }
        }
        // A refusal proves something only where the owner gets another answer.
        let mut used = BTreeSet::new();
        for (operation, who) in &self.answers {
            let (Some(alice), Some(bob)) = (who.get("alice"), who.get("bob")) else {
                continue;
            };
            let only_admins = bob.iter().any(|(status, _)| *status == 403);
            if !operation.contains('{') || only_admins || !alice.is_subset(bob) {
                continue;
            }
            let path = operation.split_once(' ').unwrap().1;
            let entry = UNPROVEN
                .iter()
                .find(|(start, _)| operation.starts_with(start) || path.starts_with(start));
            match entry {
                Some((start, _)) => {
                    used.insert(*start);
                }
                None => {
                    writeln!(
                        out,
                        "proves nothing: {operation}: owner {alice:?}, stranger {bob:?}"
                    )
                    .unwrap();
                }
            }
        }
        for (start, _) in UNPROVEN.iter().filter(|(start, _)| !used.contains(start)) {
            writeln!(out, "UNPROVEN needs no {start}").unwrap();
        }
        assert!(out.is_empty(), "\n{out}");
    }
}
