//! Line-first three-way merge, refined to whitespace tokens in conflicting
//! regions. Hunt–McIlroy LCS tie choices follow Node's node-diff3.

use std::collections::{BTreeSet, HashMap};

#[derive(Clone, Copy)]
struct Link {
    a: usize,
    b: usize,
    prev: Option<usize>,
}
#[derive(Clone, Copy)]
struct Hunk {
    old: usize,
    old_len: usize,
    new: usize,
    new_len: usize,
    side: usize,
}

/// Equal lines are compared each with each, and every comparison is kept. This
/// is enough for about two thousand empty lines between two changes.
const LINKS_MAX: usize = 4_000_000;

/// Everything between what both begin and end with, as one change.
fn whole(a: &[&str], b: &[&str], prefix: usize, side: usize) -> Vec<Hunk> {
    let ends = a[prefix..].iter().rev().zip(b[prefix..].iter().rev());
    let suffix = ends.take_while(|(x, y)| x == y).count();
    vec![Hunk {
        old: prefix,
        old_len: a.len() - prefix - suffix,
        new: prefix,
        new_len: b.len() - prefix - suffix,
        side,
    }]
}

fn set_candidate<'a>(
    r: usize,
    c: usize,
    candidates: &mut Vec<usize>,
    nodes: &[Link],
    free: &mut HashMap<&'a str, BTreeSet<usize>>,
    b: &[&'a str],
) {
    if candidates.get(r).copied() == Some(c) {
        return;
    }
    if let Some(old) = candidates.get(r).copied() {
        let j = nodes[old].b;
        if j != 0 {
            free.entry(b[j - 1]).or_default().insert(j - 1);
        }
    }
    let j = nodes[c].b;
    if j != 0 {
        free.entry(b[j - 1]).or_default().remove(&(j - 1));
    }
    if r == candidates.len() {
        candidates.push(c);
    } else {
        candidates[r] = c;
    }
}

// Keep the conventional LCS candidate notation used by the Node oracle.
#[allow(clippy::many_single_char_names)]
fn hunks(a: &[&str], b: &[&str], side: usize) -> Vec<Hunk> {
    let mut nodes = vec![Link {
        a: 0,
        b: 0,
        prev: None,
    }];
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    for i in 0..prefix {
        nodes.push(Link {
            a: i + 1,
            b: i + 1,
            prev: Some(nodes.len() - 1),
        });
    }
    let mut free: HashMap<&str, BTreeSet<usize>> = HashMap::new();
    for (j, value) in b.iter().enumerate().skip(prefix) {
        free.entry(value).or_default().insert(j);
    }
    let mut candidates = vec![nodes.len() - 1];
    for (i, item) in a.iter().enumerate().skip(prefix) {
        if nodes.len() > LINKS_MAX {
            return whole(a, b, prefix, side);
        }
        let mut r = 0;
        let mut c = candidates[0];
        let mut k = 0;
        loop {
            let after = nodes[candidates[r]].b.max(k);
            let Some(j) = free
                .get(item)
                .and_then(|set| set.range(after..).next())
                .copied()
            else {
                break;
            };
            let s = candidates.partition_point(|n| nodes[*n].b < j + 1) - 1;
            let new = nodes.len();
            nodes.push(Link {
                a: i + 1,
                b: j + 1,
                prev: Some(candidates[s]),
            });
            set_candidate(r, c, &mut candidates, &nodes, &mut free, b);
            r = s + 1;
            c = new;
            if r == candidates.len() {
                break;
            }
            k = j + 1;
        }
        set_candidate(r, c, &mut candidates, &nodes, &mut free, b);
    }
    let mut result = Vec::new();
    let mut tail_a = a.len();
    let mut tail_b = b.len();
    let mut cursor = candidates.last().copied();
    while let Some(index) = cursor {
        let link = nodes[index];
        if tail_a != link.a || tail_b != link.b {
            result.push(Hunk {
                old: link.a,
                old_len: tail_a - link.a,
                new: link.b,
                new_len: tail_b - link.b,
                side,
            });
        }
        tail_a = link.a.saturating_sub(1);
        tail_b = link.b.saturating_sub(1);
        cursor = link.prev;
    }
    result.reverse();
    result
}

fn lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

fn tokens(text: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut previous = None;
    for (at, ch) in text.char_indices() {
        // JavaScript \\s includes BOM, but not U+0085.
        let white = ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}');
        let kind = if ch == '\n' {
            0
        } else if white {
            1
        } else {
            2
        };
        if let Some(prev) = previous
            && (kind != prev || kind == 0)
        {
            result.push(&text[start..at]);
            start = at;
        }
        previous = Some(kind);
    }
    if start < text.len() {
        result.push(&text[start..]);
    }
    result
}

fn merge_lists(base: &[&str], current: &[&str], next: &[&str], refine: bool) -> Option<String> {
    let min = base.len().min(current.len()).min(next.len());
    let prefix = (0..min)
        .take_while(|i| base[*i] == current[*i] && base[*i] == next[*i])
        .count()
        .saturating_sub(1);
    let suffix = (0..min - prefix)
        .take_while(|i| {
            base[base.len() - 1 - i] == current[current.len() - 1 - i]
                && base[base.len() - 1 - i] == next[next.len() - 1 - i]
        })
        .count()
        .saturating_sub(1);
    let mut out = base[..prefix].concat();
    let b = &base[prefix..base.len() - suffix];
    let sides = [
        &next[prefix..next.len() - suffix],
        &current[prefix..current.len() - suffix],
    ];
    let mut hs = hunks(b, sides[0], 0);
    hs.extend(hunks(b, sides[1], 1));
    hs.sort_by_key(|h| h.old);
    let mut at = 0;
    let mut i = 0;
    while i < hs.len() {
        let first = i;
        let start = hs[i].old;
        let mut end = start + hs[i].old_len;
        out.push_str(&b[at..start].concat());
        i += 1;
        while i < hs.len() && hs[i].old <= end {
            end = end.max(hs[i].old + hs[i].old_len);
            i += 1;
        }
        if i == first + 1 {
            let h = hs[first];
            out.push_str(&sides[h.side][h.new..h.new + h.new_len].concat());
        } else {
            let mut bounds = [(usize::MAX, 0, usize::MAX, 0); 2];
            for h in &hs[first..i] {
                let v = &mut bounds[h.side];
                v.0 = v.0.min(h.new);
                v.1 = v.1.max(h.new + h.new_len);
                v.2 = v.2.min(h.old);
                v.3 = v.3.max(h.old + h.old_len);
            }
            let mut regions = Vec::new();
            for side in 0..2 {
                let (lo, hi, old_lo, old_hi) = bounds[side];
                let lo = lo.checked_sub(old_lo.checked_sub(start)?)?;
                let hi = hi.checked_add(end.checked_sub(old_hi)?)?;
                regions.push(sides[side].get(lo..hi)?);
            }
            if regions[0] == regions[1] {
                out.push_str(&regions[0].concat());
            } else if refine {
                let old = b[start..end].concat();
                let a = regions[0].concat();
                let c = regions[1].concat();
                let lists = [tokens(&old), tokens(&c), tokens(&a)];
                if lists.iter().any(|l| l.len() > 4000) {
                    return None;
                }
                out.push_str(&merge_lists(&lists[0], &lists[1], &lists[2], false)?);
            } else {
                return None;
            }
        }
        at = end;
    }
    out.push_str(&b[at..].concat());
    out.push_str(&base[base.len() - suffix..].concat());
    Some(out)
}

/// Combine a writer's change with live text. None means a conflicting change.
#[must_use]
pub fn merge3(base: &str, current: &str, next: &str) -> Option<String> {
    if next == base || next == current {
        return Some(current.to_owned());
    }
    if current == base {
        return Some(next.to_owned());
    }
    merge_lists(&lines(base), &lines(current), &lines(next), true)
}

/// One splice at UTF-16 offsets into the original text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    pub index: u32,
    pub remove: u32,
    pub insert: String,
}

/// Minimal line hunks, trimmed without splitting surrogate pairs.
///
/// # Errors
/// Returns an error when a document's UTF-16 offsets exceed the Yjs u32 limit.
pub fn text_edits(current: &str, target: &str) -> Result<Vec<Edit>, std::num::TryFromIntError> {
    let a = lines(current);
    let b = lines(target);
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = (0..a.len().min(b.len()) - prefix)
        .take_while(|i| a[a.len() - 1 - i] == b[b.len() - 1 - i])
        .count();
    let mut offset = a[..prefix].concat().encode_utf16().count();
    let a = &a[prefix..a.len() - suffix];
    let b = &b[prefix..b.len() - suffix];
    let mut result = Vec::new();
    let mut at = 0;
    for h in hunks(a, b, 0) {
        offset += a[at..h.old].concat().encode_utf16().count();
        at = h.old;
        let removed = a[h.old..h.old + h.old_len].concat();
        let added = b[h.new..h.new + h.new_len].concat();
        let prefix: usize = removed
            .chars()
            .zip(added.chars())
            .take_while(|(x, y)| x == y)
            .map(|(ch, _)| ch.len_utf8())
            .sum();
        let suffix: usize = removed[prefix..]
            .chars()
            .rev()
            .zip(added[prefix..].chars().rev())
            .take_while(|(x, y)| x == y)
            .map(|(ch, _)| ch.len_utf8())
            .sum();
        result.push(Edit {
            index: u32::try_from(offset + removed[..prefix].encode_utf16().count())?,
            remove: u32::try_from(
                removed[prefix..removed.len() - suffix]
                    .encode_utf16()
                    .count(),
            )?,
            insert: added[prefix..added.len() - suffix].to_owned(),
        });
    }
    Ok(result)
}
