//! Hostile input for the tests of everything that reads data from outside
//! (docs/plans/heavy-testing.md, step 5): valid samples cut, mixed, repeated
//! and changed. A reader may refuse it, but not panic, hang or overflow the
//! stack. `PROPTEST_CASES` sets how many inputs each reader gets.

use std::fmt::Debug;
use std::time::{Duration, Instant};

use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::{Index, select};
use proptest::test_runner::{Config, TestCaseError, TestRunner};
use serde_json::Value;

/// Pull requests run this many inputs for each reader, the night many more.
const CASES: u32 = 48;
/// The most characters of a repeated piece: enough for a stack overflow or
/// quadratic time to show, in an unoptimized build too.
const LONG: usize = 100_000;
/// The time one input may take in an unoptimized build on a busy machine.
const LIMIT: Duration = Duration::from_secs(5);

/// Give `read` generated input; its answer does not matter.
///
/// # Panics
/// It panicked or took too long. The message holds the smallest such input.
pub fn check<S: Strategy>(input: S, read: impl Fn(S::Value))
where
    S::Value: Debug,
{
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(CASES);
    let config = Config {
        cases,
        failure_persistence: None,
        max_shrink_iters: 2_000,
        max_shrink_time: 20_000,
        ..Config::default()
    };
    // A stack overflow ends the process without a message: with this, its
    // input is the last one in the file.
    let last = std::env::var_os("HOSTILE_LAST");
    let result = TestRunner::new(config).run(&input, |input| {
        if let Some(file) = &last {
            let _ = std::fs::write(file, format!("{input:?}"));
        }
        let start = Instant::now();
        read(input);
        let took = start.elapsed();
        if took > LIMIT {
            return Err(TestCaseError::fail(format!("took {took:?}")));
        }
        Ok(())
    });
    if let Err(error) = result {
        let text: String = error.to_string().chars().take(4_000).collect();
        panic!("{text}");
    }
}

/// Text from pieces the reader knows, from `samples` and from anything.
pub fn text(pieces: &[&'static str], samples: &[&str]) -> impl Strategy<Value = String> + use<> {
    let mut known: Vec<String> = pieces.iter().map(|p| (*p).to_owned()).collect();
    known.extend(["", " ", "\n", "\0", "\u{feff}", "é", "\u{1f600}", "-1", "0"].map(Into::into));
    let samples: Vec<String> = samples.iter().map(|s| (*s).to_owned()).collect();
    let starts = if samples.is_empty() {
        vec![String::new()]
    } else {
        samples
    };
    let piece = prop_oneof![
        6 => select(known.clone()),
        1 => "\\PC{0,8}",
        1 => any::<char>().prop_map(String::from),
    ]
    .boxed();
    let mixed = vec(piece.clone(), 0..40).prop_map(|p| p.concat());
    // As deep as it goes, and out again.
    let nested = (select(known.clone()), 1..=LONG).prop_map(|(open, long)| {
        let close = closing(&open);
        let times = long / (open.len() + close.len()).max(1);
        format!("{}{}", open.repeat(times), close.repeat(times))
    });
    // One piece or two, again and again, between a start and an end.
    let repeated = (
        select(known.clone()),
        vec(piece.clone(), 1..3),
        piece.clone(),
        1..=LONG,
    )
        .prop_map(|(start, one, end, long)| {
            let one = one.concat();
            let times = long / one.len().max(1);
            format!("{start}{}{end}", one.repeat(times))
        });
    let changed = (
        select(starts),
        vec((any::<Index>(), 0..30_usize, piece), 1..6),
    )
        .prop_map(|(mut text, changes)| {
            for (at, cut, new) in changes {
                let ends: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                let from = at.index(ends.len() + 1);
                let byte = |n: usize| ends.get(n).copied().unwrap_or(text.len());
                let range = byte(from)..byte(from + cut);
                text.replace_range(range, &new);
            }
            text
        });
    prop_oneof![3 => mixed, 2 => repeated, 1 => nested, 3 => changed]
}

/// What ends the tag or bracket `open` begins.
fn closing(open: &str) -> String {
    if let Some(tag) = open.strip_prefix('<').filter(|_| open.ends_with('>')) {
        let name = tag.split([' ', '>']).next().unwrap_or_default();
        return format!("</{name}>");
    }
    match open.trim_end().chars().last() {
        Some('(') => ")",
        Some('[') => "]",
        Some('{') => "}",
        _ => "",
    }
    .to_owned()
}

/// Bytes: samples cut, changed and doubled, and anything.
pub fn bytes(samples: Vec<Vec<u8>>) -> impl Strategy<Value = Vec<u8>> {
    let edits = vec((any::<Index>(), 0..12_usize, vec(any::<u8>(), 0..9)), 0..6);
    let changed = (select(samples), edits, any::<Index>(), any::<bool>()).prop_map(
        |(mut data, changes, end, whole)| {
            for (at, cut, new) in changes {
                let from = at.index(data.len() + 1);
                let to = (from + cut).min(data.len());
                data.splice(from..to, new);
            }
            if !whole {
                data.truncate(end.index(data.len() + 1));
            }
            data
        },
    );
    prop_oneof![4 => changed, 1 => vec(any::<u8>(), 0..400)]
}

/// Any JSON, with the names and values a reader knows.
pub fn json(known: &[&'static str]) -> impl Strategy<Value = Value> + use<> {
    let mut words: Vec<String> = known.iter().map(|w| (*w).to_owned()).collect();
    words.extend(["", "x", "é\u{1f600}", "\0", "../..", "-1", "1e999"].map(Into::into));
    let word = select(words);
    let number = prop_oneof![
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        select(vec![0_i64, 1, -1, 2_147_483_648, 9_007_199_254_740_993]).prop_map(Value::from),
    ];
    let leaf = prop_oneof![
        1 => Just(Value::Null),
        1 => any::<bool>().prop_map(Value::from),
        2 => number,
        4 => word.clone().prop_map(Value::from),
        1 => (word.clone(), 1..5_000_usize).prop_map(|(w, n)| Value::from(w.repeat(n))),
    ];
    leaf.prop_recursive(4, 40, 6, move |inner| {
        prop_oneof![
            1 => vec(inner.clone(), 0..5).prop_map(Value::from),
            3 => vec((word.clone(), inner), 0..6)
                .prop_map(|fields| Value::Object(fields.into_iter().collect())),
        ]
    })
}

/// Valid `samples` with some of their values changed for others or left out.
pub fn changed_json(samples: Vec<Value>) -> impl Strategy<Value = Value> {
    let changes = vec(
        (any::<Index>(), prop::option::weighted(0.8, json(&[]))),
        1..5,
    );
    (select(samples), changes).prop_map(|(mut value, changes)| {
        for (at, new) in changes {
            let mut left = at.index(count(&value));
            change(&mut value, &mut left, new.as_ref());
        }
        value
    })
}

fn count(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(count).sum(),
        Value::Object(fields) => fields.values().map(count).sum(),
        _ => 0,
    }
}

/// Change the `left`th value of `value`, counted in order; whether it is done.
fn change(value: &mut Value, left: &mut usize, new: Option<&Value>) -> bool {
    if *left == 0 {
        *value = new.cloned().unwrap_or_default();
        return true;
    }
    *left -= 1;
    match value {
        Value::Array(items) => {
            for i in 0..items.len() {
                if *left == 0 && new.is_none() {
                    items.remove(i);
                    return true;
                }
                if change(&mut items[i], left, new) {
                    return true;
                }
            }
        }
        Value::Object(fields) => {
            let names: Vec<String> = fields.keys().cloned().collect();
            for name in names {
                if *left == 0 && new.is_none() {
                    fields.remove(&name);
                    return true;
                }
                if change(&mut fields[&name], left, new) {
                    return true;
                }
            }
        }
        _ => {}
    }
    false
}

#[cfg(test)]
mod tests {
    use std::panic::catch_unwind;

    use super::*;

    #[test]
    fn a_bad_reader_is_found() {
        let samples = ["{\"a\": [1, 2]}"];
        let bad = || {
            check(text(&["<", "</"], &samples), |t| {
                assert!(!t.contains("<</"));
            });
        };
        assert!(catch_unwind(bad).is_err());
        let cut = || {
            check(bytes(vec![vec![1; 20]]), |b| {
                assert!(b.is_empty() || b[b.len() - 1] < 9);
            });
        };
        assert!(catch_unwind(cut).is_err());
    }

    #[test]
    fn samples_lose_and_change_values() {
        let sample = serde_json::json!({"a": [1, {"b": 2}], "c": "d"});
        let (mut lost, mut other) = (false, false);
        for at in 0..count(&sample) {
            let mut without = sample.clone();
            assert!(change(&mut without, &mut at.clone(), None));
            lost |= without.get("c").is_none();
            let mut with = sample.clone();
            assert!(change(&mut with, &mut at.clone(), Some(&Value::from(7))));
            other |= with["a"][1]["b"] == 7;
        }
        assert!(lost && other);
    }
}
