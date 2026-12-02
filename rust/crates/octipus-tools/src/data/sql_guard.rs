//! Read-only SQL admission control (`src/core/data/sql-guard.ts`): the
//! lexical outer check that a statement is a single read. The inner guard is
//! the server: every query runs in a read-only transaction.

/// Statement keywords a read-only query may start with.
const ALLOWED_HEADS: [&str; 6] = ["select", "with", "explain", "show", "table", "values"];

/// Keywords that make a statement a write, a DDL or a session mutation,
/// matched as whole words after strings, comments and quoted identifiers are
/// blanked. `analyze` is allowed back only after EXPLAIN.
const FORBIDDEN: [&str; 39] = [
    "insert",
    "update",
    "delete",
    "merge",
    "drop",
    "alter",
    "create",
    "truncate",
    "grant",
    "revoke",
    "copy",
    "call",
    "do",
    "execute",
    "prepare",
    "deallocate",
    "vacuum",
    "analyze",
    "reindex",
    "cluster",
    "refresh",
    "checkpoint",
    "lock",
    "set",
    "reset",
    "discard",
    "begin",
    "commit",
    "rollback",
    "savepoint",
    "listen",
    "notify",
    "unlisten",
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "lo_import",
    "lo_export",
];

/// `blankSqlLiterals` over characters: comments, single- and dollar-quoted
/// strings and double-quoted identifiers become spaces (newlines kept), the
/// rest lowercased. One output char per input char, so an index in the
/// result is an index in `query`'s chars.
#[must_use]
pub fn blank_sql_literals(query: &[char]) -> Vec<char> {
    let n = query.len();
    let mut out: Vec<char> = query.to_vec();
    let blank = |out: &mut Vec<char>, from: usize, to: usize| {
        for c in out.iter_mut().take(to.min(n)).skip(from) {
            if *c != '\n' {
                *c = ' ';
            }
        }
    };
    let at = |k: usize, s: &str| {
        s.chars()
            .enumerate()
            .all(|(j, c)| query.get(k + j) == Some(&c))
    };
    let find = |from: usize, needle: &[char]| {
        (from..n).find(|&k| query.get(k..k + needle.len()) == Some(needle))
    };

    let mut i = 0;
    while i < n {
        if at(i, "--") {
            let stop = find(i, &['\n']).unwrap_or(n);
            blank(&mut out, i, stop);
            i = stop;
            continue;
        }
        if at(i, "/*") {
            // Block comments nest in Postgres.
            let mut depth = 1;
            let mut k = i + 2;
            while k < n && depth > 0 {
                if at(k, "/*") {
                    depth += 1;
                    k += 2;
                } else if at(k, "*/") {
                    depth -= 1;
                    k += 2;
                } else {
                    k += 1;
                }
            }
            blank(&mut out, i, k);
            i = k;
            continue;
        }
        let ch = query[i];
        if ch == '\'' || ch == '"' {
            let mut k = i + 1;
            while k < n {
                if query[k] == ch {
                    // A doubled quote is an escaped quote.
                    if query.get(k + 1) == Some(&ch) {
                        k += 2;
                        continue;
                    }
                    k += 1;
                    break;
                }
                k += 1;
            }
            blank(&mut out, i, k);
            i = k;
            continue;
        }
        if ch == '$'
            && let Some(len) = dollar_tag(&query[i..])
        {
            let marker = &query[i..i + len];
            let stop = find(i + len, marker).map_or(n, |e| e + len);
            blank(&mut out, i, stop);
            i = stop;
            continue;
        }
        i += 1;
    }
    out.into_iter().map(lower).collect()
}

/// `/^\$(?:[A-Za-z_][A-Za-z0-9_]*)?\$/`: the tag's length.
fn dollar_tag(s: &[char]) -> Option<usize> {
    let mut k = 1;
    if s.get(k)
        .is_some_and(|c| c.is_ascii_alphabetic() || *c == '_')
    {
        k += 1;
        while s
            .get(k)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
        {
            k += 1;
        }
    }
    (s.get(k) == Some(&'$')).then_some(k + 1)
}

/// `toLowerCase` per char, keeping one char per char.
// ponytail: a char whose lowercase is several chars (`İ`) stays as is; JS
// lengthens the string there. Only ASCII matters to the scan.
fn lower(c: char) -> char {
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

fn is_word(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'
}

/// `(^|[^a-z0-9_])word([^a-z0-9_]|$)` over the scan.
fn has_word(scan: &[char], word: &str) -> bool {
    let w: Vec<char> = word.chars().collect();
    (0..=scan.len().saturating_sub(w.len())).any(|i| {
        scan.get(i..i + w.len()) == Some(&w[..])
            && (i == 0 || !is_word(scan[i - 1]))
            && scan.get(i + w.len()).is_none_or(|c| !is_word(*c))
    })
}

/// `assertReadOnlyQuery`: the statement, trailing semicolon stripped, or
/// the `SqlGuardError` message.
///
/// # Errors
/// A message written for a model that has to fix its own call.
pub fn assert_read_only_query(query: &str) -> Result<String, String> {
    let trim = octipus_models::js::trim;
    if trim(query).is_empty() {
        return Err("Query is empty".into());
    }
    let chars: Vec<char> = query.chars().collect();
    let scan = blank_sql_literals(&chars);

    let semi = scan.iter().position(|c| *c == ';');
    if let Some(s) = semi {
        let rest: String = scan[s + 1..].iter().collect();
        if !trim(&rest).is_empty() {
            return Err(
                "Only one statement per call — remove everything after the first semicolon".into(),
            );
        }
    }

    // `/[a-z_]+/.exec(scan.trim())`: the first run anywhere, not anchored.
    let text: String = scan.iter().collect();
    let trimmed = trim(&text);
    let head: String = trimmed
        .chars()
        .skip_while(|c| !(c.is_ascii_lowercase() || *c == '_'))
        .take_while(|c| c.is_ascii_lowercase() || *c == '_')
        .collect();
    if !ALLOWED_HEADS.contains(&head.as_str()) {
        let got = if head.is_empty() {
            "nothing recognisable".to_owned()
        } else {
            head.to_uppercase()
        };
        return Err(format!(
            "Read-only queries only: the statement must start with {} (got {got})",
            ALLOWED_HEADS.join(", ").to_uppercase()
        ));
    }

    let is_explain = head == "explain";
    for word in FORBIDDEN {
        if is_explain && word == "analyze" {
            continue;
        }
        if has_word(&scan, word) {
            return Err(format!(
                "Read-only queries only: {} is not allowed. Use SELECT / WITH / EXPLAIN / SHOW.",
                word.to_uppercase()
            ));
        }
    }

    Ok(match semi {
        None => trim(query).to_owned(),
        Some(s) => trim(&chars[..s].iter().collect::<String>()).to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cases from src/core/data/data.test.ts.
    #[test]
    fn guard_matches_node() {
        assert_eq!(assert_read_only_query("SELECT 1;").unwrap(), "SELECT 1");
        assert_eq!(
            assert_read_only_query("  with x as (select 1) select * from x  ").unwrap(),
            "with x as (select 1) select * from x"
        );
        assert_eq!(
            assert_read_only_query("select 'delete' as \"update\" -- drop\n").unwrap(),
            "select 'delete' as \"update\" -- drop"
        );
        assert_eq!(
            assert_read_only_query("select $$ insert $$, $t$ drop $t$ /* a /* b */ c */").unwrap(),
            "select $$ insert $$, $t$ drop $t$ /* a /* b */ c */"
        );
        assert!(assert_read_only_query("EXPLAIN ANALYZE SELECT 1").is_ok());
        let err = |q: &str| assert_read_only_query(q).unwrap_err();
        assert_eq!(err("  "), "Query is empty");
        assert_eq!(
            err("select 1; select 2"),
            "Only one statement per call — remove everything after the first semicolon"
        );
        assert_eq!(
            err("insert into t values (1)"),
            "Read-only queries only: the statement must start with SELECT, WITH, EXPLAIN, SHOW, TABLE, VALUES (got INSERT)"
        );
        assert_eq!(
            err("123"),
            "Read-only queries only: the statement must start with SELECT, WITH, EXPLAIN, SHOW, TABLE, VALUES (got nothing recognisable)"
        );
        assert_eq!(
            err("with d as (delete from t returning *) select * from d"),
            "Read-only queries only: DELETE is not allowed. Use SELECT / WITH / EXPLAIN / SHOW."
        );
        assert_eq!(
            err("select pg_read_file('/etc/passwd')"),
            "Read-only queries only: PG_READ_FILE is not allowed. Use SELECT / WITH / EXPLAIN / SHOW."
        );
        assert_eq!(
            err("analyze t"),
            "Read-only queries only: the statement must start with SELECT, WITH, EXPLAIN, SHOW, TABLE, VALUES (got ANALYZE)"
        );
        assert!(assert_read_only_query("select set_config_x from t").is_ok());
        // Unterminated literal blanks to the end.
        assert!(assert_read_only_query("select 'abc; drop").is_ok());
    }
}
