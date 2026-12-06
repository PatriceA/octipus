//! y-protocols awareness wire codec. Ownership and visibility are hub concerns.

use crate::wire::{Reader, write_uint};
use serde_json::{Map, Value};

/// A cursor state; null removes the client at the supplied logical clock.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub client_id: u64,
    pub clock: u64,
    pub state: Option<Map<String, Value>>,
}

/// Decode the entire frame; reject scalar/array states and trailing data.
///
/// # Errors
/// Returns an error for truncated numbers/strings, invalid UTF-8/JSON or a
/// state that is neither an object nor null.
pub fn decode(bytes: &[u8]) -> Result<Vec<Entry>, String> {
    let mut reader = Reader::new(bytes);
    let mut entries = Vec::new();
    for _ in 0..reader.uint()? {
        let client_id = reader.uint()?;
        let clock = reader.uint()?;
        let value: Value = serde_json::from_str(reader.string()?).map_err(|e| e.to_string())?;
        let state = match value {
            Value::Null => None,
            Value::Object(state) => Some(state),
            _ => return Err("awareness state is neither an object nor null".into()),
        };
        entries.push(Entry {
            client_id,
            clock,
            state,
        });
    }
    if !reader.done() {
        return Err("awareness update has trailing bytes".into());
    }
    Ok(entries)
}

/// Encode entries for y-protocols applyAwarenessUpdate.
///
/// # Errors
/// Rejects client ids or clocks beyond JavaScript's safe integer range.
pub fn encode(entries: &[Entry]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    write_uint(&mut bytes, entries.len() as u64);
    for entry in entries {
        if entry.client_id > 9_007_199_254_740_991 || entry.clock > 9_007_199_254_740_991 {
            return Err("awareness update carries a number past 2^53".into());
        }
        write_uint(&mut bytes, entry.client_id);
        write_uint(&mut bytes, entry.clock);
        let state = entry
            .state
            .clone()
            .map_or(Value::Null, Value::Object)
            .to_string();
        write_uint(&mut bytes, state.len() as u64);
        bytes.extend_from_slice(state.as_bytes());
    }
    Ok(bytes)
}
