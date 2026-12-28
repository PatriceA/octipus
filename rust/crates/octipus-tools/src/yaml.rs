//! YAML from anybody. `yaml-rust2` goes one call deeper for each nested list
//! or map, which ends the whole program when there are many, and copies what an
//! anchor holds for each alias, so a few lines may stand for gigabytes.

use std::collections::HashMap;

use yaml_rust2::parser::{Event, Parser};

const DEPTH_MAX: usize = 200;
/// The most bytes of values once each alias is written out.
const SIZE_MAX: usize = 32 << 20;

/// Whether `text` can be loaded within limits. What is no YAML is left to the
/// loader to refuse.
#[must_use]
pub fn fits(text: &str) -> bool {
    let mut parser = Parser::new_from_str(text);
    // What each open list or map holds so far, below that the whole.
    let mut open = vec![(0, 0_usize)];
    let mut anchors: HashMap<usize, usize> = HashMap::new();
    while let Ok((event, _)) = parser.next_token() {
        let (anchor, size) = match event {
            Event::StreamEnd => break,
            Event::SequenceStart(anchor, _) | Event::MappingStart(anchor, _) => {
                open.push((anchor, 0));
                if open.len() > DEPTH_MAX {
                    return false;
                }
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => open.pop().unwrap_or_default(),
            Event::Scalar(value, _, anchor, _) => (anchor, value.len()),
            Event::Alias(id) => (0, anchors.get(&id).copied().unwrap_or(0)),
            _ => continue,
        };
        // A value takes some space of its own too.
        let size = size.saturating_add(32);
        if anchor > 0 {
            anchors.insert(anchor, size);
        }
        if let Some((_, whole)) = open.last_mut() {
            *whole = whole.saturating_add(size);
            if *whole > SIZE_MAX {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_or_growing_yaml_does_not_fit() {
        assert!(fits("a: &a [1, 2]\nb: *a\nc:\n  - d: x\n"));
        assert!(fits("a: ["));
        assert!(!fits(&"- ".repeat(20_000)));
        assert!(!fits(&"[".repeat(250)));
        let mut grows = "a0: &a0 xxxxxxxxxx\n".to_owned();
        for i in 1..12 {
            let before = vec![format!("*a{}", i - 1); 10].join(", ");
            grows.push_str(&format!("a{i}: &a{i} [{before}]\n"));
        }
        assert!(!fits(&grows));
    }
}
