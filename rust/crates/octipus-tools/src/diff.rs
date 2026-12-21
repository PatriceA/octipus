//! `computeLineDiff` (src/shared/diff.ts): the UI-only line diff a file
//! tool attaches to its result for the work stream.

const CONTEXT: usize = 3;
const MAX_PATCH_LINES: usize = 200;
const LCS_PRODUCT_BUDGET: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineDiff {
    /// Unified-style patch: each line starts with `+`, `-` or a space.
    pub patch: String,
    pub added: usize,
    pub removed: usize,
    /// The patch was capped at 200 lines.
    pub truncated: bool,
}

#[allow(clippy::many_single_char_names)] // the names of Node's lcsDiff
fn lcs_diff<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(char, &'a str)> {
    let (n, m) = (a.len(), b.len());
    // dp[i][j] = LCS length of a[i..] and b[j..], flattened.
    let w = m + 1;
    let mut dp = vec![0u32; (n + 1) * w];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * w + j] = if a[i] == b[j] {
                dp[(i + 1) * w + j + 1] + 1
            } else {
                dp[(i + 1) * w + j].max(dp[i * w + j + 1])
            };
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push((' ', a[i]));
            i += 1;
            j += 1;
        } else if dp[(i + 1) * w + j] >= dp[i * w + j + 1] {
            out.push(('-', a[i]));
            i += 1;
        } else {
            out.push(('+', b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| ('-', *l)));
    out.extend(b[j..].iter().map(|l| ('+', *l)));
    out
}

/// Line diff of `before` → `after`, as Node's `computeLineDiff` with its defaults.
#[must_use]
pub fn compute_line_diff(before: &str, after: &str) -> LineDiff {
    let a: Vec<&str> = if before.is_empty() {
        Vec::new()
    } else {
        before.split('\n').collect()
    };
    let b: Vec<&str> = if after.is_empty() {
        Vec::new()
    } else {
        after.split('\n').collect()
    };
    let mut start = 0;
    while start < a.len() && start < b.len() && a[start] == b[start] {
        start += 1;
    }
    let (mut end_a, mut end_b) = (a.len(), b.len());
    while end_a > start && end_b > start && a[end_a - 1] == b[end_b - 1] {
        end_a -= 1;
        end_b -= 1;
    }
    let (mid_a, mid_b) = (&a[start..end_a], &b[start..end_b]);
    let ops: Vec<(char, &str)> = if mid_a.len() * mid_b.len() > LCS_PRODUCT_BUDGET {
        mid_a
            .iter()
            .map(|l| ('-', *l))
            .chain(mid_b.iter().map(|l| ('+', *l)))
            .collect()
    } else {
        lcs_diff(mid_a, mid_b)
    };
    let added = ops.iter().filter(|(t, _)| *t == '+').count();
    let removed = ops.iter().filter(|(t, _)| *t == '-').count();
    let prefix = a[start.saturating_sub(CONTEXT)..start]
        .iter()
        .map(|l| (' ', *l));
    let suffix = a[end_a..(end_a + CONTEXT).min(a.len())]
        .iter()
        .map(|l| (' ', *l));
    let mut all: Vec<(char, &str)> = prefix.chain(ops).chain(suffix).collect();
    let truncated = all.len() > MAX_PATCH_LINES;
    all.truncate(MAX_PATCH_LINES);
    let mut patch = all
        .iter()
        .map(|(t, l)| format!("{t}{l}"))
        .collect::<Vec<_>>()
        .join("\n");
    if truncated {
        patch.push_str("\n… (diff truncated)");
    }
    LineDiff {
        patch,
        added,
        removed,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_new_file_and_cap() {
        let d = compute_line_diff("a\nb\nc\nd\ne\nf\ng\nh", "a\nb\nc\nd\nX\nf\ng\nh");
        assert_eq!(d.patch, " b\n c\n d\n-e\n+X\n f\n g\n h");
        assert_eq!((d.added, d.removed, d.truncated), (1, 1, false));
        let d = compute_line_diff("", "x\ny");
        assert_eq!(d.patch, "+x\n+y");
        let big = (0..300)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let d = compute_line_diff("", &big);
        assert!(d.truncated && d.patch.ends_with("\n… (diff truncated)"));
        assert_eq!(d.added, 301);
    }
}
