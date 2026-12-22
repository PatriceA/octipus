//! Node's POSIX `path` functions on strings (`path.resolve`, `relative`,
//! `dirname`, `basename`) and `isInside` (src/security/workspace-fs.ts).
//! Paths stay `String`s: the tools take and return them as JSON strings, and
//! the arithmetic must give the same text Node gives.

/// `process.cwd()`, `/` when unreadable.
fn cwd() -> String {
    std::env::current_dir().map_or_else(|_| "/".to_owned(), |p| p.to_string_lossy().into_owned())
}

/// `path.resolve(...segments)`: the rightmost absolute segment wins, the
/// rest are joined onto it, `.`/`..`/empty components are normalised, and a
/// relative result is anchored on the working directory. No trailing slash.
#[must_use]
pub fn resolve(segments: &[&str]) -> String {
    let mut joined = String::new();
    for seg in segments.iter().rev() {
        if seg.is_empty() {
            continue;
        }
        joined = if joined.is_empty() {
            (*seg).to_owned()
        } else {
            format!("{seg}/{joined}")
        };
        if seg.starts_with('/') {
            return normalize(&joined);
        }
    }
    normalize(&format!("{}/{joined}", cwd()))
}

fn normalize(abs: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in abs.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `path.relative(from, to)` on resolved paths.
#[must_use]
pub fn relative(from: &str, to: &str) -> String {
    let from = resolve(&[from]);
    let to = resolve(&[to]);
    if from == to {
        return String::new();
    }
    let a: Vec<&str> = from.split('/').filter(|s| !s.is_empty()).collect();
    let b: Vec<&str> = to.split('/').filter(|s| !s.is_empty()).collect();
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: Vec<&str> = vec![".."; a.len() - common];
    out.extend_from_slice(&b[common..]);
    out.join("/")
}

/// `isInside(parent, child)`: `child` is `parent` or under it, by segments.
#[must_use]
pub fn is_inside(parent: &str, child: &str) -> bool {
    let r = relative(parent, child);
    r.is_empty() || (r != ".." && !r.starts_with("../") && !r.starts_with('/'))
}

/// `path.dirname` of an absolute, normalised path.
#[must_use]
pub fn dirname(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) | None => "/",
        Some(i) => &p[..i],
    }
}

/// `path.basename` of an absolute, normalised path.
#[must_use]
pub fn basename(p: &str) -> &str {
    p.rfind('/').map_or(p, |i| &p[i + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_node_path() {
        assert_eq!(resolve(&["/a/b", "../c/./d//"]), "/a/c/d");
        assert_eq!(resolve(&["/a", "/x", "y"]), "/x/y");
        assert_eq!(resolve(&["/.."]), "/");
        assert_eq!(resolve(&["/a", ""]), "/a");
        assert_eq!(relative("/a", "/a/b/c"), "b/c");
        assert_eq!(relative("/a/b", "/a"), "..");
        assert_eq!(relative("/a/b", "/c"), "../../c");
        assert_eq!(relative("/a", "/a"), "");
        assert!(is_inside("/a", "/a/foo"));
        assert!(!is_inside("/a/foo", "/a/foobar"));
        assert!(!is_inside("/a/b", "/a"));
        assert_eq!(dirname("/a/b"), "/a");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(basename("/a/b.txt"), "b.txt");
    }
}
