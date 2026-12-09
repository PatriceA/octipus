//! A personal to-do's status reaching the note line it was made from
//! (`syncNoteLines` of src/core/tasks/note-links.ts over the pure line
//! helpers of src/shared/note-todos.ts).
//!
//! A to-do moved between done and not done ticks or unticks every line it
//! was made from: the note is read, the line's box flipped and the note
//! saved through [`notes_write::save`] conditional on the sha read (read
//! again on a race, as `writeNoteBody`). A write that fails is owed
//! (`pending_checked`), Node's own fallback, made when the note is next
//! opened (`healNoteLines`).
//!
//! While an embedding model is configured the save would re-index the
//! note, which Rust cannot (the notes routes hand such saves to Node): the
//! tick is owed instead, and the HTTP PATCH goes to Node
//! ([`super::to_node`]). Space to-dos never reach here (`node_scope`).

use std::collections::HashSet;

use serde_json::Value;
use sqlx::PgPool;

use crate::pipeline::Failure;
use crate::routes::knowledge::embedding_on;
use crate::routes::notes_write::{self, MARKER, Refused, SaveInput, Scope, text};

/// One task line (`NoteTaskLine`), byte offsets into the body.
struct TaskLine<'a> {
    from: usize,
    to: usize,
    /// Where the box's inside (` ` or `x`) is.
    boxed: usize,
    checked: bool,
    anchor: Option<&'a str>,
}

/// `FENCE`: `^[ \t]*(```|~~~)`, the fence's kind.
fn fence(line: &str) -> Option<&'static str> {
    let rest = line.trim_start_matches([' ', '\t']);
    ["```", "~~~"].into_iter().find(|f| rest.starts_with(f))
}

/// `TODO_MARKER_TAIL` on `text`: (where the match starts, the anchor).
fn marker_tail(text: &str) -> Option<(usize, &str)> {
    let end = text.trim_end_matches([' ', '\t']);
    let anchor_from = end
        .char_indices()
        .rev()
        .find(|&(_, c)| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .map_or(0, |(i, c)| i + c.len_utf8());
    let anchor = &end[anchor_from..];
    let head = end[..anchor_from].strip_suffix("^todo-")?;
    if !(6..=16).contains(&anchor.len()) {
        return None;
    }
    let start = head.trim_end_matches([' ', '\t']).len();
    (start < head.len()).then_some((start, anchor))
}

/// `TASK_LINE` on one line (no `\n`): (offset of the box's inside, the
/// text after `]`). JavaScript's `.` stops at `\r`, U+2028 and U+2029, so a
/// line holding one is no task line.
fn task_line(line: &str) -> Option<(usize, &str)> {
    let b = line.as_bytes();
    let skip = |mut i: usize| {
        while matches!(b.get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    };
    let mut i = skip(0);
    while b.get(i) == Some(&b'>') {
        i = skip(i + 1);
    }
    match b.get(i)? {
        b'-' | b'*' | b'+' => i += 1,
        c if c.is_ascii_digit() => {
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if !matches!(b.get(i), Some(b'.' | b')')) {
                return None;
            }
            i += 1;
        }
        _ => return None,
    }
    let after = skip(i);
    if after == i || b.get(after) != Some(&b'[') {
        return None;
    }
    let boxed = after + 1;
    if !matches!(b.get(boxed), Some(b' ' | b'x' | b'X')) || b.get(boxed + 1) != Some(&b']') {
        return None;
    }
    let rest = &line[boxed + 2..];
    if rest.contains(['\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((boxed, rest))
}

/// `noteTaskLines`: the task lines of `body`, fenced code left out.
fn task_lines(body: &str) -> Vec<TaskLine<'_>> {
    let mut out = vec![];
    let mut open: Option<&str> = None;
    let mut from = 0;
    for line in body.split('\n') {
        let f = fence(line);
        if let Some(kind) = open {
            if f == Some(kind) {
                open = None;
            }
        } else if f.is_some() {
            open = f;
        } else if let Some((boxed, rest)) = task_line(line) {
            out.push(TaskLine {
                from,
                to: from + line.len(),
                boxed: from + boxed,
                checked: line.as_bytes()[boxed] != b' ',
                anchor: marker_tail(rest).map(|(_, a)| a),
            });
        }
        from += line.len() + 1;
    }
    out
}

/// `setAnchoredChecked`: the body with the first line carrying `anchor`
/// ticked or unticked; `None` when none does or it already reads so.
fn set_anchored_checked(body: &str, anchor: &str, checked: bool) -> Option<String> {
    let t = task_lines(body)
        .into_iter()
        .find(|l| l.anchor == Some(anchor))?;
    if t.checked == checked {
        return None;
    }
    let mark = if checked { "x" } else { " " };
    Some(format!(
        "{}{mark}{}",
        &body[..t.boxed],
        &body[t.boxed + 1..]
    ))
}

/// `normalizeMarkers`: a marker not in `linked`, and every copy after a
/// marker's first line, comes off its line.
fn normalize_markers(body: &str, linked: &HashSet<String>) -> String {
    if !body.contains(MARKER) {
        return body.to_owned();
    }
    let mut seen = HashSet::new();
    let drop: Vec<(usize, usize)> = task_lines(body)
        .into_iter()
        .filter_map(|t| {
            let a = t.anchor?;
            (!linked.contains(a) || !seen.insert(a)).then_some((t.from, t.to))
        })
        .collect();
    let mut next = body.to_owned();
    for (from, to) in drop.into_iter().rev() {
        let line = &next[from..to];
        let kept = task_line(line)
            .and_then(|(boxed, rest)| marker_tail(rest).map(|(at, _)| boxed + 2 + at))
            .map_or(line.len(), |cut| cut);
        next.replace_range(from + kept..to, "");
    }
    next
}

/// `syncNoteLines(principal, task, checked)` of a personal to-do: each
/// line it was made from follows, in its owner's note scope. Never fails
/// the write; what cannot be written now is owed.
pub(super) async fn sync(db: &PgPool, task: &Value, checked: bool) {
    let (Some(id), Some(owner)) = (
        task.get("id").and_then(Value::as_str),
        task.get("userId").and_then(Value::as_str),
    ) else {
        return;
    };
    let links: Vec<(String, String, Option<bool>)> = match sqlx::query_as(
        "SELECT note_id::text, anchor, pending_checked FROM task_note_links WHERE task_id = $1::uuid AND anchor IS NOT NULL",
    )
    .bind(id)
    .fetch_all(db)
    .await
    {
        Ok(links) => links,
        Err(err) => {
            tracing::warn!(%err, task_id = id, "The note lines of a to-do were not synced");
            return;
        }
    };
    if links.is_empty() {
        return;
    }
    // Unknown capability state: owed, as with an embedding model.
    let writable = !embedding_on(db).await.unwrap_or(true);
    for (note, anchor, pending) in links {
        let wrote = if writable {
            write_line(db, owner, &note, &anchor, checked).await
        } else {
            Err(Failure::internal(
                "the note's re-index needs an embedding model",
            ))
        };
        let result = match wrote {
            Ok(()) if pending.is_some() => set_pending(db, id, &note, None).await,
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!(%err, task_id = id, note_id = note, "A linked note line could not follow its to-do now; it is owed and made when the note is next opened");
                set_pending(db, id, &note, Some(checked)).await
            }
        };
        if let Err(err) = result {
            tracing::error!(%err, task_id = id, "The owed tick of a note line was not recorded");
        }
    }
}

/// `setPending(task, note, checked)`.
async fn set_pending(
    db: &PgPool,
    task: &str,
    note: &str,
    checked: Option<bool>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE task_note_links SET pending_checked = $3 WHERE task_id = $1::uuid AND note_id = $2::uuid",
    )
    .bind(task)
    .bind(note)
    .bind(checked)
    .execute(db)
    .await
    .map(|_| ())
}

/// `writeNoteBody(personalNoteScope(owner), note, …, { mirror: true })`:
/// read, flip, save conditional on the sha read; a race reads again (five
/// tries, as Node's). A note gone or a line that already reads so writes
/// nothing.
async fn write_line(
    db: &PgPool,
    owner: &str,
    note_id: &str,
    anchor: &str,
    checked: bool,
) -> Result<(), Failure> {
    let scope = Scope {
        user: owner,
        ws: None,
    };
    for attempt in 0.. {
        let Some(note) = notes_write::note_by_id(db, scope, note_id).await? else {
            return Ok(());
        };
        let body = text(&note, "body");
        let Some(mut next) = set_anchored_checked(body, anchor, checked) else {
            return Ok(());
        };
        // `NoteService.save` takes stray markers off their lines first.
        if next.contains(MARKER) {
            let known: Vec<String> = sqlx::query_scalar(
                "SELECT anchor FROM task_note_links WHERE note_id = $1::uuid AND anchor IS NOT NULL",
            )
            .bind(note_id)
            .fetch_all(db)
            .await?;
            next = normalize_markers(&next, &known.into_iter().collect());
        }
        let tags = note["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let saved = notes_write::save(
            db,
            scope,
            SaveInput {
                id: Some(note_id),
                title: text(&note, "title"),
                body: Some(&next),
                tags,
                if_sha: Some(text(&note, "bodySha256")),
                defer_index: true,
                ..SaveInput::default()
            },
        )
        .await?;
        match saved {
            Ok(_) => return Ok(()),
            Err(Refused::Stale(_)) if attempt < 4 => {}
            Err(_) => return Err(Failure::internal(format!("Note {note_id} was not written"))),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_helpers_follow_note_todos() {
        // Cases checked against src/shared/note-todos.ts under Node 26.
        assert_eq!(task_lines("- [ ] é ^todo-abc123")[0].anchor, Some("abc123"));
        let body = "# Plan\n- [ ] call ^todo-abc123\n```\n- [ ] fenced ^todo-abc123\n```\n> 2) [x] quoted ^todo-def456  ";
        assert_eq!(
            set_anchored_checked(body, "abc123", true).as_deref(),
            Some(
                "# Plan\n- [x] call ^todo-abc123\n```\n- [ ] fenced ^todo-abc123\n```\n> 2) [x] quoted ^todo-def456  "
            )
        );
        assert_eq!(set_anchored_checked(body, "abc123", false), None);
        assert_eq!(
            set_anchored_checked(body, "def456", false).as_deref(),
            Some(
                "# Plan\n- [ ] call ^todo-abc123\n```\n- [ ] fenced ^todo-abc123\n```\n> 2) [ ] quoted ^todo-def456  "
            )
        );
        assert_eq!(set_anchored_checked(body, "zzz999", true), None);
        // Not task lines: no box space, `\r`, a short or long anchor, no space before.
        for line in [
            "-[ ] a ^todo-abc123",
            "- [ ] a ^todo-abc123\r",
            "- [ ] a ^todo-abc12",
            "- [ ] a ^todo-abcdefghijklmnopq",
            "- [ ] a^todo-abc123",
            "1 [ ] a ^todo-abc123",
            "- [ ] aé^todo-abc123",
        ] {
            assert!(
                task_lines(line).first().and_then(|t| t.anchor).is_none(),
                "{line:?}"
            );
        }
        assert_eq!(
            task_lines("12. [X] b\t^todo-abcdef\t")[0].anchor,
            Some("abcdef")
        );
        let linked: HashSet<String> = ["abc123".to_owned()].into();
        assert_eq!(
            normalize_markers(
                "- [ ] a ^todo-abc123\n- [x] b ^todo-abc123 \n- [ ] c  ^todo-ghi789\nplain ^todo-ghi789",
                &linked
            ),
            "- [ ] a ^todo-abc123\n- [x] b\n- [ ] c\nplain ^todo-ghi789"
        );
        assert_eq!(normalize_markers("no markers", &linked), "no markers");
    }
}
