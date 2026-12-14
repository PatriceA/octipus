//! The transforms (src/core/artifacts/toolbox/transforms/*.ts): pure
//! functions over the data bus value they are fed (`ctx.input`) and, for
//! `diff`, the source's previous snapshot (`ctx.previousInput`).

use std::cmp::Ordering;

use octipus_models::js;
use serde_json::{Map, Value, json};

use super::{Params, js_get, js_keys, js_str, json_path, locale_compare};

pub(super) fn run(
    id: &str,
    p: &Params,
    input: Option<&Value>,
    previous: Option<&Value>,
) -> Result<Option<Value>, String> {
    match id {
        "art_transform_diff" => diff(p, input, previous).map(Some),
        "art_transform_filter" => filter(p, input).map(Some),
        "art_transform_group_count" => group_count(p, input).map(Some),
        "art_transform_jsonpath" => jsonpath(p, input),
        "art_transform_sort" => sort(p, input).map(Some),
        "art_transform_top_n" => top_n(p, input).map(Some),
        _ => Err(format!("toolbox: \"{id}\" is not a transform")),
    }
}

fn array<'a>(input: Option<&'a Value>, tool: &str) -> Result<&'a Vec<Value>, String> {
    match input {
        Some(Value::Array(a)) => Ok(a),
        _ => Err(format!("art_transform_{tool}: input must be an array")),
    }
}

/// A dotted-path parameter that JavaScript requires truthy (`if (!params.x)`).
fn required_path<'a>(
    p: &'a Params,
    key: &str,
    tool: &str,
    missing: &str,
) -> Result<&'a str, String> {
    match p.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s),
        Some(v) if js::truthy(v) => Err("path.split is not a function".into()),
        _ => Err(format!("art_transform_{tool}: {missing}")),
    }
}

// ── diff ─────────────────────────────────────────────────────────────

fn diff(p: &Params, input: Option<&Value>, previous: Option<&Value>) -> Result<Value, String> {
    let current = array(input, "diff")?;
    let key_path = match p.get("key") {
        None | Some(Value::Null) => "id",
        Some(Value::String(s)) => s,
        Some(_) => return Err("path.split is not a function".into()),
    };
    let omit = p.get("omitUnchanged").is_some_and(js::truthy);
    let result = |added: Vec<Value>, removed, changed, unchanged: Vec<Value>, has: bool| {
        let mut o = Map::new();
        o.insert("added".into(), Value::Array(added));
        o.insert("removed".into(), Value::Array(removed));
        o.insert("changed".into(), Value::Array(changed));
        // ponytail: an omitted `unchanged` is a missing key; Node keeps an
        // `undefined` property (seen only by a json_tree of the whole result).
        if !omit {
            o.insert("unchanged".into(), Value::Array(unchanged));
        }
        o.insert("hasPrevious".into(), Value::Bool(has));
        Value::Object(o)
    };
    let Some(Value::Array(previous)) = previous else {
        return Ok(result(current.clone(), vec![], vec![], vec![], false));
    };
    let by_key = |rows: &[Value]| -> Vec<(String, Value)> {
        // A `Map`: the first insertion fixes the position, the last value wins.
        let mut out: Vec<(String, Value)> = Vec::new();
        for row in rows {
            if let Some(k) = id_of(row, key_path) {
                match out.iter_mut().find(|(e, _)| *e == k) {
                    Some(slot) => slot.1 = row.clone(),
                    None => out.push((k, row.clone())),
                }
            }
        }
        out
    };
    let (prev, cur) = (by_key(previous), by_key(current));
    let (mut added, mut changed, mut unchanged) = (vec![], vec![], vec![]);
    for (k, after) in &cur {
        match prev.iter().find(|(e, _)| e == k) {
            None => added.push(after.clone()),
            Some((_, before)) if !same_shape(before, after, key_path) => {
                changed.push(json!({ "before": before, "after": after }));
            }
            Some(_) => unchanged.push(after.clone()),
        }
    }
    let removed = prev
        .iter()
        .filter(|(k, _)| !cur.iter().any(|(c, _)| c == k))
        .map(|(_, v)| v.clone())
        .collect();
    Ok(result(added, removed, changed, unchanged, true))
}

/// `idOf`: the key's string, or its JSON for any other value.
fn id_of(row: &Value, key_path: &str) -> Option<String> {
    match crate::source::apply_json_path(row, key_path)? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        v => Some(js::stringify(v)),
    }
}

/// `sameShape`: rows equal apart from the key's top-level field.
fn same_shape(a: &Value, b: &Value, key_path: &str) -> bool {
    match (a, b) {
        // Two objects from JSON are never `===`; compare their JSON.
        (Value::Object(_) | Value::Array(_), Value::Object(_) | Value::Array(_)) => {
            let top = key_path.split('.').next().unwrap_or("");
            js::stringify(&without_key(a, top)) == js::stringify(&without_key(b, top))
        }
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

/// `withoutKey`: the row itself when it lacks `top`, else `{ ...rest }`.
fn without_key(row: &Value, top: &str) -> Value {
    if js_get(row, top).is_none() {
        return row.clone();
    }
    let mut rest = Map::new();
    match row {
        Value::Object(o) => {
            for k in js_keys(o) {
                if k != top {
                    rest.insert(k.clone(), o[k].clone());
                }
            }
        }
        Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                if i.to_string() != top {
                    rest.insert(i.to_string(), v.clone());
                }
            }
        }
        _ => {}
    }
    Value::Object(rest)
}

// ── filter ───────────────────────────────────────────────────────────

const OPS: [&str; 6] = ["eq", "neq", "in", "gt", "lt", "contains"];

fn filter(p: &Params, input: Option<&Value>) -> Result<Value, String> {
    let w = p.get("where").filter(|w| js::truthy(w));
    let field = w.and_then(|w| w.get("field")).and_then(Value::as_str);
    let (Some(w), Some(field)) = (w, field) else {
        return Err("art_transform_filter: `where.field` is required".into());
    };
    let op = match w.get("op") {
        Some(Value::String(op)) if OPS.contains(&op.as_str()) => op.as_str(),
        other => {
            let shown = match other {
                None => "undefined".to_owned(),
                Some(v) => js_str(v)?,
            };
            return Err(format!(
                "art_transform_filter: unknown op \"{shown}\" (use {})",
                OPS.join("|")
            ));
        }
    };
    let rows = array(input, "filter")?;
    let expected = w.get("value");
    Ok(Value::Array(
        rows.iter()
            .filter(|row| matches(json_path(Some(row), field), op, expected))
            .cloned()
            .collect(),
    ))
}

/// `===` between two values from JSON (objects are never identical).
fn strict_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(Value::Number(x)), Some(Value::Number(y))) => x.as_f64() == y.as_f64(),
        (Some(Value::Object(_) | Value::Array(_)), _)
        | (_, Some(Value::Object(_) | Value::Array(_))) => false,
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

fn matches(actual: Option<&Value>, op: &str, expected: Option<&Value>) -> bool {
    let nums = || Some((actual?.as_f64()?, expected?.as_f64()?));
    match op {
        "eq" => strict_eq(actual, expected),
        "neq" => !strict_eq(actual, expected),
        // `includes` (SameValueZero): `undefined` is never an element of JSON.
        "in" => match expected {
            Some(Value::Array(a)) => {
                actual.is_some() && a.iter().any(|e| strict_eq(actual, Some(e)))
            }
            _ => false,
        },
        "gt" => nums().is_some_and(|(a, e)| a > e),
        "lt" => nums().is_some_and(|(a, e)| a < e),
        "contains" => match (actual, expected) {
            (Some(Value::String(a)), Some(Value::String(e))) => a.contains(e.as_str()),
            _ => false,
        },
        _ => false,
    }
}

// ── group_count ──────────────────────────────────────────────────────

fn group_count(p: &Params, input: Option<&Value>) -> Result<Value, String> {
    let by = required_path(p, "by", "group_count", "`by` is required")?;
    let rows = array(input, "group_count")?;
    let mut counts: Vec<(String, u64)> = Vec::new();
    for row in rows {
        for k in fan_out(row, by) {
            if k.is_null() {
                continue;
            }
            let key = js_str(k)?;
            match counts.iter_mut().find(|(e, _)| *e == key) {
                Some(slot) => slot.1 += 1,
                None => counts.push((key, 1)),
            }
        }
    }
    counts.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| locale_compare(&a.0, &b.0, false))
    });
    if let Some(top) = p.get("top").and_then(Value::as_f64).filter(|t| *t > 0.0) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // positive
        counts.truncate(top.floor() as usize);
    }
    Ok(Value::Array(
        counts
            .into_iter()
            .map(|(key, count)| json!({ "key": key, "count": count }))
            .collect(),
    ))
}

/// `resolveWithFanout`: a dotted path where a `[]` suffix spreads an array.
fn fan_out<'a>(root: &'a Value, path: &str) -> Vec<&'a Value> {
    let mut frontier = vec![root];
    for part in path.split('.') {
        let (key, fan) = part.strip_suffix("[]").map_or((part, false), |k| (k, true));
        let mut next = vec![];
        for item in frontier {
            let v = match item {
                Value::Null => continue,
                _ if key.is_empty() => Some(item),
                Value::Array(a) => crate::render::array_index(key, a.len()).and_then(|i| a.get(i)),
                Value::Object(o) => o.get(key),
                _ => None,
            };
            match v {
                Some(Value::Array(a)) if fan => next.extend(a.iter()),
                Some(v) => next.push(v),
                None => {}
            }
        }
        frontier = next;
    }
    frontier
}

// ── jsonpath, sort, top_n ────────────────────────────────────────────

fn jsonpath(p: &Params, input: Option<&Value>) -> Result<Option<Value>, String> {
    let path = required_path(p, "path", "jsonpath", "missing `path`")?;
    Ok(json_path(input, path).cloned())
}

fn sort(p: &Params, input: Option<&Value>) -> Result<Value, String> {
    let by = required_path(p, "by", "sort", "`by` is required")?;
    let rows = array(input, "sort")?;
    let desc = p.get("dir").and_then(Value::as_str) == Some("desc");
    // The comparator's reads, once per row: a number, and `String(v ?? '')`.
    let keys = rows
        .iter()
        .map(|row| {
            let v = json_path(Some(row), by);
            let s = match v {
                None | Some(Value::Null) => String::new(),
                Some(v) => js_str(v)?,
            };
            Ok((v.and_then(Value::as_f64), s))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut order: Vec<usize> = (0..rows.len()).collect();
    // ponytail: a stable merge sort, as V8's TimSort; the two only differ for
    // a comparator that mixes numbers and strings inconsistently.
    order.sort_by(|&a, &b| {
        let o = match (keys[a].0, keys[b].0) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            _ => locale_compare(&keys[a].1, &keys[b].1, false),
        };
        if desc { o.reverse() } else { o }
    });
    Ok(Value::Array(
        order.into_iter().map(|i| rows[i].clone()).collect(),
    ))
}

fn top_n(p: &Params, input: Option<&Value>) -> Result<Value, String> {
    let n = p.get("n").and_then(Value::as_f64).filter(|n| *n >= 1.0);
    let Some(n) = n else {
        return Err("art_transform_top_n: `n` must be a positive number".into());
    };
    let rows = array(input, "top_n")?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // ≥ 1
    let n = n.floor() as usize;
    Ok(Value::Array(rows.iter().take(n).cloned().collect()))
}

#[cfg(test)]
#[allow(clippy::needless_pass_by_value)]
mod tests {
    use super::*;

    fn params(v: Value) -> Params {
        v.as_object().cloned().unwrap()
    }

    fn t(id: &str, p: Value, input: Value) -> Result<Option<Value>, String> {
        run(id, &params(p), Some(&input), None)
    }

    #[test]
    fn diff_against_the_previous_snapshot() {
        let prev = json!([{"id": 1, "t": "a"}, {"id": 2, "t": "b"}, {"id": 3, "t": "c"}]);
        let cur = json!([{"id": 1, "t": "a"}, {"id": 2, "t": "B"}, {"id": 4, "t": "d"}]);
        let out = run(
            "art_transform_diff",
            &Params::new(),
            Some(&cur),
            Some(&prev),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            json!({
                "added": [{"id": 4, "t": "d"}],
                "removed": [{"id": 3, "t": "c"}],
                "changed": [{"before": {"id": 2, "t": "b"}, "after": {"id": 2, "t": "B"}}],
                "unchanged": [{"id": 1, "t": "a"}],
                "hasPrevious": true
            })
        );
        let first = t(
            "art_transform_diff",
            json!({"omitUnchanged": true}),
            cur.clone(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            first,
            json!({"added": cur, "removed": [], "changed": [], "hasPrevious": false})
        );
        assert!(run("art_transform_diff", &Params::new(), None, None).is_err());
    }

    #[test]
    fn filter_ops() {
        let rows = json!([{"s": "open", "n": 3, "t": "a bug"}, {"s": "closed", "n": 1}, {"n": 5}]);
        let f = |w: Value| {
            t("art_transform_filter", json!({"where": w}), rows.clone())
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            f(json!({"field": "s", "op": "eq", "value": "open"}))
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            f(json!({"field": "s", "op": "neq", "value": "open"}))
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            f(json!({"field": "s", "op": "eq"}))
                .as_array()
                .unwrap()
                .len(),
            1,
            "undefined === undefined"
        );
        assert_eq!(
            f(json!({"field": "n", "op": "gt", "value": 2}))
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            f(json!({"field": "n", "op": "in", "value": [1, 5]}))
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            f(json!({"field": "t", "op": "contains", "value": "bug"}))
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            t(
                "art_transform_filter",
                json!({"where": {"field": "s", "op": "like"}}),
                rows.clone()
            )
            .unwrap_err(),
            "art_transform_filter: unknown op \"like\" (use eq|neq|in|gt|lt|contains)"
        );
        assert!(t("art_transform_filter", json!({}), rows).is_err());
    }

    #[test]
    fn group_count_fans_out_and_ranks() {
        let rows = json!([
            {"labels": [{"name": "bug"}, {"name": "ui"}]},
            {"labels": [{"name": "bug"}]},
            {"labels": [{"name": "api"}, {"name": null}]}
        ]);
        let out = t(
            "art_transform_group_count",
            json!({"by": "labels[].name", "top": 2}),
            rows,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            json!([{"key": "bug", "count": 2}, {"key": "api", "count": 1}])
        );
    }

    #[test]
    fn jsonpath_sort_and_top_n() {
        assert_eq!(
            t(
                "art_transform_jsonpath",
                json!({"path": "a.1"}),
                json!({"a": [1, 2]})
            )
            .unwrap(),
            Some(json!(2))
        );
        assert_eq!(
            t(
                "art_transform_jsonpath",
                json!({"path": "a.9"}),
                json!({"a": []})
            )
            .unwrap(),
            None
        );
        let rows = json!([{"v": 2, "n": "b"}, {"v": 10, "n": "a"}, {"v": 1, "n": "C"}]);
        let by = |by: &str, dir: &str| {
            t(
                "art_transform_sort",
                json!({"by": by, "dir": dir}),
                rows.clone(),
            )
            .unwrap()
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["v"].as_i64().unwrap())
            .collect::<Vec<_>>()
        };
        assert_eq!(by("v", "asc"), [1, 2, 10]);
        assert_eq!(by("v", "desc"), [10, 2, 1]);
        assert_eq!(by("n", "asc"), [10, 2, 1]);
        assert_eq!(
            t("art_transform_top_n", json!({"n": 2.7}), rows.clone())
                .unwrap()
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(t("art_transform_top_n", json!({"n": 0}), rows).is_err());
    }
}
