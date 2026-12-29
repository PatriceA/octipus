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
//! The save re-indexes the note natively (deferred, as Node's). A space
//! to-do's line is written through this front's live document hub
//! ([`LineWriter`]); without one the tick is owed.
//!
//! Also here: [`heal`] and [`heal_space`] (`healNoteLines`, the owed ticks
//! made on `GET /notes/{id}`) and [`from_note`] (`makeTodosFromNote`, the
//! `todos_from_note` tool).

use std::collections::HashSet;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};

use octipus_models::content::Content;
use regress::Regex;
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::pipeline::{Failure, js_trim};
use crate::routes::notes::{js_ws, utf16_len};
use crate::routes::notes_space::LineWriter;
use crate::routes::notes_write::{self, MARKER, Refused, SaveInput, Scope, text};

/// One task line (`NoteTaskLine`), byte offsets into the body.
struct TaskLine<'a> {
    /// 0-based line number.
    line: usize,
    from: usize,
    to: usize,
    /// Where the box's inside (` ` or `x`) is.
    boxed: usize,
    checked: bool,
    /// The text after the box, without the marker, trimmed.
    text: &'a str,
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

/// JavaScript's `.` stops at `\r`, U+2028 and U+2029.
fn js_dots(s: &str) -> bool {
    !s.contains(['\r', '\u{2028}', '\u{2029}'])
}

/// The list marker of `LIST_LINE` / `TASK_LINE`,
/// `^[ \t]*(?:>[ \t]*)*(?:[-*+]|\d+[.)])[ \t]+`: where the text after it
/// starts.
fn list_prefix(line: &str) -> Option<usize> {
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
    (after > i).then_some(after)
}

/// `TASK_LINE` on one line (no `\n`): (offset of the box's inside, the
/// text after `]`). A line holding a character `.` stops at is no task line.
fn task_line(line: &str) -> Option<(usize, &str)> {
    let b = line.as_bytes();
    let after = list_prefix(line)?;
    if b.get(after) != Some(&b'[') {
        return None;
    }
    let boxed = after + 1;
    if !matches!(b.get(boxed), Some(b' ' | b'x' | b'X')) || b.get(boxed + 1) != Some(&b']') {
        return None;
    }
    let rest = &line[boxed + 2..];
    js_dots(rest).then_some((boxed, rest))
}

/// `linesOf`: every line of `body` outside fenced code, as (line number,
/// offset, text).
fn lines_of(body: &str) -> Vec<(usize, usize, &str)> {
    let mut out = vec![];
    let mut open: Option<&str> = None;
    let mut from = 0;
    for (n, line) in body.split('\n').enumerate() {
        let f = fence(line);
        if let Some(kind) = open {
            if f == Some(kind) {
                open = None;
            }
        } else if f.is_some() {
            open = f;
        } else {
            out.push((n, from, line));
        }
        from += line.len() + 1;
    }
    out
}

/// `noteTaskLines`: the task lines of `body`, fenced code left out.
fn task_lines(body: &str) -> Vec<TaskLine<'_>> {
    lines_of(body)
        .into_iter()
        .filter_map(|(n, from, line)| {
            let (boxed, rest) = task_line(line)?;
            let tail = marker_tail(rest);
            Some(TaskLine {
                line: n,
                from,
                to: from + line.len(),
                boxed: from + boxed,
                checked: line.as_bytes()[boxed] != b' ',
                text: js_trim(tail.map_or(rest, |(at, _)| &rest[..at])),
                anchor: tail.map(|(_, a)| a),
            })
        })
        .collect()
}

/// `TODO_MARKER_TAIL` taken off `line` (unchanged when it has none).
fn strip_marker(line: &str) -> &str {
    marker_tail(line).map_or(line, |(at, _)| &line[..at])
}

/// `anchorLine`: line `line` marked as the to-do `anchor`; a list item or
/// plain line becomes an unticked task line first. `None` for an empty,
/// fenced, heading or already marked line.
fn anchor_line(body: &str, line: usize, anchor: &str) -> Option<String> {
    let (_, from, entry) = lines_of(body).into_iter().find(|(n, ..)| *n == line)?;
    if js_trim(entry).is_empty() || heading(entry) || marker_tail(entry).is_some() {
        return None;
    }
    let trimmed = entry.trim_end_matches([' ', '\t']);
    let text = if task_line(trimmed).is_some() {
        trimmed.to_owned()
    } else if let Some(at) = list_prefix(entry).filter(|_| js_dots(entry)) {
        let item = &entry[at..];
        if js_trim(item).is_empty() {
            return None;
        }
        format!("{}[ ] {}", &entry[..at], js_trim_end(item))
    } else {
        let indent = trimmed.len() - trimmed.trim_start_matches([' ', '\t']).len();
        format!("{}- [ ] {}", &trimmed[..indent], &trimmed[indent..])
    };
    let end = from + entry.len();
    Some(format!(
        "{}{text} {MARKER}{anchor}{}",
        &body[..from],
        &body[end..]
    ))
}

/// `/^[ \t]*#{1,6}[ \t]/`.
fn heading(line: &str) -> bool {
    let rest = line.trim_start_matches([' ', '\t']);
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    (1..=6).contains(&hashes) && rest[hashes..].starts_with([' ', '\t'])
}

/// `String.prototype.trimEnd`.
fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(js_ws)
}

/// `TODO_TITLE_MAX`.
const TITLE_MAX: usize = 500;

/// The patterns of `todoTitleFromLine`, in its order.
static TITLE: LazyLock<Option<[Regex; 6]>> = LazyLock::new(|| {
    let re = |p: &str| Regex::new(p).ok();
    Some([
        re(r"^[ \t]*(?:>[ \t]*)*(?:[-*+]|\d+[.)])[ \t]+(?:\[[ xX]\][ \t]*)?")?,
        re(r"^[ \t]*#{1,6}[ \t]+")?,
        re(r"\[\[([^\]|]*)\|([^\]]*)\]\]")?,
        re(r"\[\[([^\]]*)\]\]")?,
        re(r"!?\[([^\]]*)\]\([^)]*\)")?,
        re(r"(\*\*|__|~~|`)(.+?)\1")?,
    ])
});

/// `s.replace(re, …)`: every match (`global`) or the first, replaced by
/// the capture `f` names (`None`: nothing).
fn replace(
    re: &Regex,
    s: &str,
    global: bool,
    f: impl Fn(&regress::Match) -> Option<std::ops::Range<usize>>,
) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in re.find_iter(s) {
        let r = m.range();
        out.push_str(&s[last..r.start]);
        if let Some(g) = f(&m) {
            out.push_str(&s[g]);
        }
        last = r.end;
        if !global {
            break;
        }
    }
    out.push_str(&s[last..]);
    out
}

/// `todoTitleFromLine`: a line's text as a to-do title (empty when nothing
/// is left).
pub(super) fn title_from_line(text: &str) -> Result<String, Failure> {
    let [prefix, head, aliased, wiki, link, emphasis] = TITLE
        .as_ref()
        .ok_or_else(|| Failure::internal("the to-do title patterns do not compile"))?;
    let s = strip_marker(text);
    let s = replace(prefix, s, false, |_| None);
    let s = replace(head, &s, false, |_| None);
    let s = replace(aliased, &s, true, |m| m.group(2));
    let s = replace(wiki, &s, true, |m| m.group(1));
    let s = replace(link, &s, true, |m| m.group(1));
    let s = replace(emphasis, &s, true, |m| m.group(2));
    // `.replace(/\s+/g, ' ').trim()`.
    let s = s
        .split(js_ws)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let plain = s.as_str();
    if utf16_len(plain) <= TITLE_MAX {
        return Ok(plain.to_owned());
    }
    let cut = octipus_models::js::utf16_to_byte(plain, TITLE_MAX - 1);
    Ok(format!("{}…", js_trim_end(&plain[..cut])))
}

/// `newTodoAnchor`: 8 random lowercase letters and digits (the random bytes
/// of a v4 uuid, `% 36` as Node's).
pub(super) fn new_anchor() -> String {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let bytes = uuid::Uuid::new_v4().into_bytes();
    [0, 1, 2, 3, 4, 5, 9, 10]
        .iter()
        .map(|&i| char::from(ALPHABET[usize::from(bytes[i]) % 36]))
        .collect()
}

/// `setAnchoredChecked`: the body with the first line carrying `anchor`
/// ticked or unticked; `None` when none does or it already reads so.
pub(crate) fn set_anchored_checked(body: &str, anchor: &str, checked: bool) -> Option<String> {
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
pub(crate) fn normalize_markers(body: &str, linked: &HashSet<String>) -> String {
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
        let kept = strip_marker(&next[from..to]).len();
        next.replace_range(from + kept..to, "");
    }
    next
}

/// `changedAnchors`: the anchored lines whose tick changed from `before`
/// to `after` (an anchor counts once, by its first line; one that only
/// appears or only disappears changes nothing).
pub(crate) fn changed_anchors(before: &str, after: &str) -> Vec<(String, bool)> {
    let states = |body| {
        let mut out: Vec<(&str, bool)> = vec![];
        for t in task_lines(body) {
            if let Some(a) = t.anchor
                && !out.iter().any(|(seen, _)| *seen == a)
            {
                out.push((a, t.checked));
            }
        }
        out
    };
    let was = states(before);
    states(after)
        .into_iter()
        .filter(|(a, now)| was.iter().any(|(b, prior)| b == a && prior != now))
        .map(|(a, now)| (a.to_owned(), now))
        .collect()
}

/// Who a reconciled to-do is attributed to (`TickActor`): the user, and
/// whom they act for.
#[derive(Clone, Copy)]
pub(crate) struct Who<'a> {
    pub(crate) user: &'a str,
    pub(crate) on_behalf_of: Option<&'a str>,
}

/// Where [`reconcile`] finds the to-dos (`contentRepos(principal)`).
pub(crate) enum TaskScope<'a> {
    /// `ownerPrincipal(owner)`: the owner's personal to-dos.
    Personal { owner: &'a str },
    /// `memberPrincipal(who, space)`: the request's member in the space.
    Space(&'a crate::pipeline::Principal),
}

/// `reconcileNoteTasks`: the to-dos of the anchored lines a write ticked
/// or unticked follow. Never fails the write (logged, as Node's).
/// Boxed: a to-do's write ticks its lines through a save, which reconciles.
pub(crate) fn reconcile<'a>(
    state: Option<&'a crate::AppState>,
    db: &'a PgPool,
    at: TaskScope<'a>,
    note_id: &'a str,
    (before, after): (&'a str, &'a str),
    who: Who<'a>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        let changed = changed_anchors(before, after);
        if changed.is_empty() {
            return;
        }
        if let Err(err) = reconcile_in(state, db, at, note_id, &changed, who).await {
            tracing::warn!(%err, note_id, "The to-dos of a note were not reconciled with its lines");
        }
    })
}

async fn reconcile_in(
    state: Option<&crate::AppState>,
    db: &PgPool,
    at: TaskScope<'_>,
    note_id: &str,
    changed: &[(String, bool)],
    who: Who<'_>,
) -> Result<(), Failure> {
    let anchors: Vec<&str> = changed.iter().map(|(a, _)| a.as_str()).collect();
    let links: Vec<(String, String)> = sqlx::query_as(
        "SELECT task_id::text, anchor FROM task_note_links
          WHERE note_id = $1::uuid AND anchor = ANY($2::text[])",
    )
    .bind(note_id)
    .bind(&anchors)
    .fetch_all(db)
    .await?;
    if links.is_empty() {
        return Ok(());
    }
    let space = match at {
        TaskScope::Space(p) => match state {
            Some(state) => super::space::SpaceScope::of(state, p).await?,
            None => return Err(Failure::internal("space reconcile without state")),
        },
        TaskScope::Personal { .. } => None,
    };
    let user = match at {
        TaskScope::Personal { owner } => owner,
        TaskScope::Space(_) => who.user,
    };
    let gateway = state.and_then(crate::AppState::gateway);
    let scope = super::tool::Scope {
        db,
        user,
        ws: space.as_ref().map(|s| s.id.as_str()),
        admin: false,
        tz: None,
        hub: gateway.map(|g| g.hub().as_ref()),
        space: space.as_ref(),
        gateway: gateway.map(AsRef::as_ref),
    };
    let actor = match who.on_behalf_of {
        Some(of) => json!({ "kind": "user", "id": who.user, "onBehalfOf": of }),
        None => json!({ "kind": "user", "id": who.user }),
    };
    for (task_id, anchor) in links {
        let Some(&(_, checked)) = changed.iter().find(|(a, _)| *a == anchor) else {
            continue;
        };
        let task = match scope.find(&task_id).await {
            Ok(Some(task)) => task,
            Ok(None) => continue,
            Err(f) => return Err(super::write::fail(f)),
        };
        let status = text(&task, "status");
        // A deleted (archived) to-do is not brought back by a tick.
        if status == "archived"
            || (checked && status == "done")
            || (!checked && super::tool::is_active(status))
        {
            continue;
        }
        let mut patch = Map::new();
        if checked {
            patch.insert("status".into(), "done".into());
            patch.insert(
                "completedAt".into(),
                chrono::Utc::now()
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                    .into(),
            );
        } else {
            patch.insert("status".into(), "open".into());
            patch.insert("completedAt".into(), Value::Null);
        }
        let updated = match scope.update(&task_id, patch, None).await {
            Ok(Some(row)) => row,
            Ok(None) => continue,
            Err(f) => {
                tracing::warn!(err = %f.message(), task_id, note_id, "A to-do did not follow its note line");
                continue;
            }
        };
        let details = json!({
            "taskId": task_id, "op": if checked { "complete" } else { "update" },
            "change": ["status"], "actor": actor, "runId": Value::Null,
        });
        let written = sqlx::query(
            "INSERT INTO audit_log (user_id, action, resource_type, resource_id, session_id, details)
             VALUES ($1::uuid, 'task_mutated', 'task', $2, NULL, $3::jsonb)",
        )
        .bind(text(&updated, "userId"))
        .bind(&task_id)
        .bind(details.to_string())
        .execute(db)
        .await;
        if let Err(err) = written {
            tracing::warn!(%err, task_id, note_id, "A to-do did not follow its note line");
        }
    }
    Ok(())
}

/// Where a to-do's note lines are ([`sync`]).
pub(super) enum Lines<'a> {
    /// A personal to-do: its owner's notes.
    Personal,
    /// A space to-do: the space's notes, through this front's hub; None
    /// without a live document hub (the tick is owed, made when the note is next
    /// opened or refreshed).
    Space(Option<&'a LineWriter>),
}

/// `syncNoteLines(principal, task, checked)`: each line the to-do was made
/// from follows, in its owner's note scope or the space's. Never fails the
/// write; what cannot be written now is owed.
pub(super) async fn sync(db: &PgPool, task: &Value, checked: bool, place: Lines<'_>) {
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
    for (note, anchor, pending) in links {
        let wrote = if let Lines::Space(writer) = &place {
            match writer {
                Some(w) => w
                    .write(db, &note, |body| {
                        set_anchored_checked(body, &anchor, checked)
                    })
                    .await
                    .map(|_| ()),
                None => Err(Failure::internal("the space's live notes are Node's")),
            }
        } else {
            let scope = Scope {
                user: owner,
                ws: None,
            };
            write_body(db, scope, &note, |body| {
                set_anchored_checked(body, &anchor, checked)
            })
            .await
            .map(|_| ())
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

/// `writeNoteBody(scope, note, change, { mirror: true })`: read, change,
/// save conditional on the sha read; a race reads again (five tries, as
/// Node's). Whether it wrote: a note gone, or a change that leaves the body
/// as it is (`None`), writes nothing.
async fn write_body(
    db: &PgPool,
    scope: Scope<'_>,
    note_id: &str,
    change: impl Fn(&str) -> Option<String>,
) -> Result<bool, Failure> {
    for attempt in 0.. {
        let Some(note) = notes_write::note_by_id(db, scope, note_id).await? else {
            return Ok(false);
        };
        let body = text(&note, "body");
        let Some(mut next) = change(body).filter(|next| next != body) else {
            return Ok(false);
        };
        // `NoteService.save` takes stray markers off their lines first.
        if next.contains(MARKER) {
            next = normalize_markers(&next, &anchors_of(db, note_id).await?);
        }
        let tags = note["tags"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        let saved = notes_write::save_with(
            db,
            scope,
            SaveInput {
                id: Some(note_id),
                title: text(&note, "title"),
                body: Some(&next),
                tags,
                if_sha: Some(text(&note, "bodySha256")),
                defer_index: true,
                // Only ticks and marks: the text is what the note holds.
                carries: Content::unprotected(),
                ..SaveInput::default()
            },
            // A to-do's own tick (or new marks) needs no reconcile back.
            notes_write::TaskSync {
                skip: true,
                ..notes_write::TaskSync::default()
            },
        )
        .await?;
        match saved {
            Ok(_) => return Ok(true),
            Err(Refused::Stale(_)) if attempt < 4 => {}
            Err(_) => return Err(Failure::internal(format!("Note {note_id} was not written"))),
        }
    }
    Ok(false)
}

/// `anchorsOfNote`: the anchors of a note's lines that are to-dos.
pub(crate) async fn anchors_of(db: &PgPool, note_id: &str) -> Result<HashSet<String>, Failure> {
    let known: Vec<String> = sqlx::query_scalar(
        "SELECT anchor FROM task_note_links WHERE note_id = $1::uuid AND anchor IS NOT NULL",
    )
    .bind(note_id)
    .fetch_all(db)
    .await?;
    Ok(known.into_iter().collect())
}

/// `healNoteLines(scope, note, user)`: make the ticks a note's lines are
/// owed by their to-dos and clear them. Called by a native
/// `GET /notes/{id}` before the note is read. Never fails the read.
pub(crate) async fn heal(db: &PgPool, scope: Scope<'_>, note_id: &str) {
    // `/^[0-9a-f-]{36}$/i`.
    if note_id.len() != 36 || !note_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return;
    }
    let owed: Vec<(String, String, bool)> = match sqlx::query_as(
        "SELECT task_id::text, anchor, pending_checked FROM task_note_links
          WHERE note_id = $1::uuid AND anchor IS NOT NULL AND pending_checked IS NOT NULL",
    )
    .bind(note_id)
    .fetch_all(db)
    .await
    {
        Ok(owed) => owed,
        Err(err) => {
            tracing::warn!(%err, note_id, "The owed ticks of a note were not made");
            return;
        }
    };
    if owed.is_empty() {
        return;
    }
    for (task, anchor, checked) in owed {
        // Set when the reader's scope finds the note (`write_body` reads it).
        let seen = AtomicBool::new(false);
        let made = match write_body(db, scope, note_id, |body| {
            seen.store(true, Ordering::Relaxed);
            set_anchored_checked(body, &anchor, checked)
        })
        .await
        {
            // Cleared whether or not a line was found, as Node's, but only
            // by a reader who found the note: a 404 leaves the debt alone.
            // Deviation: Node's `healNoteLines` clears it on any read.
            Ok(_) if seen.load(Ordering::Relaxed) => set_pending(db, &task, note_id, None)
                .await
                .map_err(Failure::from),
            Ok(_) => return,
            Err(err) => Err(err),
        };
        if let Err(err) = made {
            tracing::warn!(%err, note_id, task_id = task, "An owed note line tick is still owed");
        }
    }
}

/// [`heal`] in a space: the owed ticks written through the live document
/// hub as the reader (`writeNoteBody(scope, note, …, { mirror: true })`).
/// Never fails the read; a reader whose scope misses the note leaves the
/// debt alone (as [`heal`]).
pub(crate) async fn heal_space(db: &PgPool, lines: &LineWriter, note_id: &str) {
    if note_id.len() != 36 || !note_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        return;
    }
    let owed: Vec<(String, String, bool)> = match sqlx::query_as(
        "SELECT task_id::text, anchor, pending_checked FROM task_note_links
          WHERE note_id = $1::uuid AND anchor IS NOT NULL AND pending_checked IS NOT NULL",
    )
    .bind(note_id)
    .fetch_all(db)
    .await
    {
        Ok(owed) => owed,
        Err(err) => {
            tracing::warn!(%err, note_id, "The owed ticks of a note were not made");
            return;
        }
    };
    if owed.is_empty() {
        return;
    }
    match lines.read(db, note_id).await {
        Ok(Some(_)) => {}
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(?err, note_id, "The owed ticks of a note were not made");
            return;
        }
    }
    for (task, anchor, checked) in owed {
        let made = match lines
            .write(db, note_id, |body| {
                set_anchored_checked(body, &anchor, checked)
            })
            .await
        {
            Ok(_) => set_pending(db, &task, note_id, None)
                .await
                .map_err(Failure::from),
            Err(err) => Err(err),
        };
        if let Err(err) = made {
            tracing::warn!(
                ?err,
                note_id,
                task_id = task,
                "An owed note line tick is still owed"
            );
        }
    }
}

/// A line `makeTodosFromNote` makes a to-do of.
pub(super) struct Candidate {
    pub(super) line: usize,
    pub(super) text: String,
    pub(super) checked: bool,
}

/// The task lines of `body` that are no to-do here yet (a marker without a
/// link here may become one): the unticked ones, or the `wanted` lines.
pub(super) fn candidates(
    body: &str,
    known: &HashSet<String>,
    wanted: Option<&HashSet<i64>>,
) -> Vec<Candidate> {
    task_lines(body)
        .into_iter()
        .filter(|l| !l.anchor.is_some_and(|a| known.contains(a)))
        .filter(|l| {
            wanted.map_or(!l.checked, |w| {
                i64::try_from(l.line).is_ok_and(|n| w.contains(&n))
            })
        })
        .map(|l| Candidate {
            line: l.line,
            text: l.text.to_owned(),
            checked: l.checked,
        })
        .collect()
}

/// The change `makeTodosFromNote` writes: markers meaning nothing here come
/// off, then each made to-do (`made`: its candidate's line, its anchor)
/// marks its own line when that still reads the same, else the first
/// unmarked unused line that does (lines may have moved; two equal lines
/// stay two).
pub(super) fn mark(
    body: &str,
    known: &HashSet<String>,
    made: &[(usize, String)],
    lines: &[Candidate],
) -> String {
    let unknown: Vec<(usize, usize)> = task_lines(body)
        .into_iter()
        .filter(|l| {
            l.anchor
                .is_some_and(|a| !known.contains(a) && !made.iter().any(|(_, m)| m == a))
        })
        .map(|l| (l.from, l.to))
        .collect();
    let mut next = body.to_owned();
    for (from, to) in unknown.into_iter().rev() {
        let kept = strip_marker(&next[from..to]).len();
        next.replace_range(from + kept..to, "");
    }
    let current: Vec<(usize, bool, String)> = task_lines(&next)
        .into_iter()
        .map(|l| (l.line, l.anchor.is_some(), l.text.to_owned()))
        .collect();
    let mut used = HashSet::new();
    for (line, anchor) in made {
        let seen = lines
            .iter()
            .find(|c| c.line == *line)
            .map(|c| c.text.as_str());
        let free =
            |l: &&(usize, bool, String)| !l.1 && !used.contains(&l.0) && Some(l.2.as_str()) == seen;
        let at = current
            .iter()
            .filter(free)
            .find(|l| l.0 == *line)
            .or_else(|| current.iter().find(free))
            .map(|l| l.0);
        let Some(at) = at else { continue };
        used.insert(at);
        if let Some(marked) = anchor_line(&next, at, anchor) {
            next = marked;
        }
    }
    next
}

/// `writeNoteBody` of [`mark`] in the caller's note scope.
pub(super) async fn write_marks(
    db: &PgPool,
    scope: Scope<'_>,
    note_id: &str,
    change: impl Fn(&str) -> String,
) -> Result<bool, Failure> {
    write_body(db, scope, note_id, |body| Some(change(body))).await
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

    #[test]
    fn changed_anchors_counts_first_lines_and_both_sides() {
        let before = "- [ ] a ^todo-abc123\n- [x] b ^todo-def456\n- [ ] gone ^todo-ghi789";
        let after = "- [x] a ^todo-abc123\n- [x] b ^todo-def456\n- [ ] new ^todo-jkl012\n- [ ] a ^todo-abc123";
        assert_eq!(
            changed_anchors(before, after),
            [("abc123".to_owned(), true)]
        );
        // The first line of a copied anchor is the one that counts.
        assert_eq!(
            changed_anchors(
                "- [ ] a ^todo-abc123",
                "- [ ] a ^todo-abc123\n- [x] a ^todo-abc123"
            ),
            []
        );
        assert_eq!(
            changed_anchors("- [x] a ^todo-abc123", "```\n- [ ] a ^todo-abc123\n```"),
            []
        );
    }

    #[test]
    fn from_note_helpers_follow_note_todos() {
        // Cases checked against src/shared/note-todos.ts under Node 26.
        let body = "# Head\n- [ ] Buy **milk** ^todo-zzz999\n  * plain item  \ntext line\t\n```\n- [ ] fenced\n```\n> 1) [x] [[Page|alias]] and [[Other]] ![img](u) `code`\n- \n## Heading\n- [ ] done ^todo-abc123";
        let lines: Vec<_> = task_lines(body)
            .into_iter()
            .map(|l| (l.line, l.text, l.checked, l.anchor))
            .collect();
        assert_eq!(
            lines,
            [
                (1, "Buy **milk**", false, Some("zzz999")),
                (
                    7,
                    "[[Page|alias]] and [[Other]] ![img](u) `code`",
                    true,
                    None
                ),
                (10, "done", false, Some("abc123")),
            ]
        );
        let marked = |at: &str, with: &str| Some(body.replacen(at, with, 1));
        assert_eq!(
            anchor_line(body, 2, "qqqqqq"),
            marked("  * plain item  \n", "  * [ ] plain item ^todo-qqqqqq\n")
        );
        assert_eq!(
            anchor_line(body, 3, "qqqqqq"),
            marked("text line\t\n", "- [ ] text line ^todo-qqqqqq\n")
        );
        assert_eq!(
            anchor_line(body, 7, "qqqqqq"),
            marked("`code`\n", "`code` ^todo-qqqqqq\n")
        );
        for n in [0, 1, 5, 8, 9, 10, 11, 99] {
            assert_eq!(anchor_line(body, n, "qqqqqq"), None, "line {n}");
        }
        for (line, title) in [
            ("Buy **milk**", "Buy milk"),
            (
                "[[Page|alias]] and [[Other]] ![img](u) `code`",
                "alias and Other img code",
            ),
            ("  a\u{a0}\u{3000}b  ", "a b"),
            ("__x__ ~~y~~ *z*", "x y *z*"),
            ("x ^todo-abc123", "x"),
            ("# not stripped mid", "not stripped mid"),
            ("- [ ] nested", "nested"),
        ] {
            assert_eq!(title_from_line(line).unwrap(), title, "{line:?}");
        }
        assert_eq!(
            title_from_line(&"a".repeat(600)).unwrap(),
            format!("{}…", "a".repeat(499))
        );
        assert_eq!(
            title_from_line(&format!("{}  bb", "é".repeat(499))).unwrap(),
            format!("{}…", "é".repeat(499))
        );
        let anchor = new_anchor();
        assert!(
            anchor.len() == 8
                && anchor
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
            "{anchor}"
        );
    }

    #[test]
    fn marks_go_to_lines_that_still_read_the_same() {
        let known: HashSet<String> = ["abc123".to_owned()].into();
        let before = "- [ ] a\n- [ ] b ^todo-zzz999\n- [x] done ^todo-abc123\n- [ ] a";
        let all = candidates(before, &known, None);
        assert_eq!(
            all.iter()
                .map(|c| (c.line, c.text.as_str()))
                .collect::<Vec<_>>(),
            [(0, "a"), (1, "b"), (3, "a")]
        );
        let wanted: HashSet<i64> = [2, 3].into();
        // A to-do's own line is skipped even when asked for.
        assert_eq!(
            candidates(before, &known, Some(&wanted))
                .iter()
                .map(|c| c.line)
                .collect::<Vec<_>>(),
            [3]
        );
        let made: Vec<(usize, String)> = vec![
            (0, "aaaaaa".into()),
            (1, "bbbbbb".into()),
            (3, "cccccc".into()),
        ];
        // A line inserted on top: each mark finds its text again, equal lines stay two.
        let now = format!("new\n{before}");
        assert_eq!(
            mark(&now, &known, &made, &all),
            "new\n- [ ] a ^todo-aaaaaa\n- [ ] b ^todo-bbbbbb\n- [x] done ^todo-abc123\n- [ ] a ^todo-cccccc"
        );
        // A line edited meanwhile is left unmarked.
        assert_eq!(
            mark(&before.replace("- [ ] b", "- [ ] B"), &known, &made, &all),
            "- [ ] a ^todo-aaaaaa\n- [ ] B\n- [x] done ^todo-abc123\n- [ ] a ^todo-cccccc"
        );
    }

    #[test]
    fn titles_preserve_the_limit_and_trim_only_when_truncated() {
        for n in [499, 500] {
            let title = "é".repeat(n);
            assert_eq!(title_from_line(&title).unwrap(), title);
        }
        assert_eq!(
            title_from_line(&"é".repeat(501)).unwrap(),
            format!("{}…", "é".repeat(499))
        );
        assert_eq!(
            title_from_line(&format!("{} tail", "a".repeat(498))).unwrap(),
            format!("{}…", "a".repeat(498))
        );
        assert_eq!(title_from_line("** **").unwrap(), "");
    }

    #[test]
    fn selected_lines_ignore_invalid_indexes_and_marks_do_not_move_to_changed_text() {
        let known = HashSet::new();
        let before = "- [ ] first\n- [x] second\n- [ ] third";
        let wanted = [-1, 0, 0, 2, i64::MAX].into();
        let lines = candidates(before, &known, Some(&wanted));
        assert_eq!(
            lines.iter().map(|line| line.line).collect::<Vec<_>>(),
            [0, 2]
        );
        let made = [(0, "aaaaaa".into()), (2, "cccccc".into())];
        let changed = "- [ ] FIRST\n- [x] second\n- [ ] third";
        let marked = mark(changed, &known, &made, &lines);
        assert_eq!(
            marked,
            "- [ ] FIRST\n- [x] second\n- [ ] third ^todo-cccccc"
        );
        assert_eq!(mark(&marked, &known, &made, &lines), marked);
        assert!(candidates(before, &known, Some(&HashSet::new())).is_empty());
    }
}
