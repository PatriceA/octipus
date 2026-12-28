//! Yjs v1 document state for space notes, matching the Node hub's body text.
//!
//! The host-driven hub enforces peer membership, epochs, text-only admission,
//! resource limits and cursor ownership. Its host supplies scoped database
//! operations and gateway delivery; callers authorize external writers. The
//! gateway owner drives maintenance and shutdown. No public route flips here.

pub mod awareness;
#[cfg(test)]
mod hostile;
pub mod hub;
pub mod text_merge;
pub mod wire;

use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, GetString, OffsetKind, Options, ReadTxn, StateVector, Text, Transact, Update};

/// A malformed Yjs update or state vector, or a failed update integration.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A v1 wire value could not be decoded.
    #[error("Invalid Yjs wire value: {0}")]
    Decode(#[from] yrs::encoding::read::Error),
    /// Decoded content could not be integrated.
    #[error("Yjs update could not be applied: {0}")]
    Apply(#[from] yrs::error::UpdateError),
    /// A peer attempted to write non-text content.
    #[error("{0}")]
    Invalid(String),
    /// A peer exceeded the text or encoded-state limit.
    #[error("{0}")]
    TooLarge(String),
    /// The note is too large for Yjs UTF-16 offsets.
    #[error("Document offset exceeds the Yjs range: {0}")]
    Offset(#[from] std::num::TryFromIntError),
}

// Preserve Node Math.floor(1.4 * max), including binary-float rounding at
// boundaries such as 45 -> 62. Input is bounded by the hub configuration.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn state_limit(max: u32) -> usize {
    (1.4 * f64::from(max)).floor() as usize
}

/// An in-memory note document. Persistence and epoch ownership belong to its hub.
pub struct Document {
    doc: Doc,
}

impl Document {
    /// Seed a fresh history from a stored note, normalizing line endings as Node does.
    #[must_use]
    pub fn new(body: &str) -> Self {
        // Browser Y.Text indices count UTF-16 code units, not UTF-8 bytes.
        let doc = Doc::with_options(Options {
            offset_kind: OffsetKind::Utf16,
            ..Options::default()
        });
        let text = doc.get_or_insert_text("body");
        let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
        if !normalized.is_empty() {
            text.insert(&mut doc.transact_mut(), 0, &normalized);
        }
        Self { doc }
    }

    pub(crate) fn client_id(&self) -> u64 {
        self.doc.client_id().get()
    }

    /// Current plain text, including all integrated peer edits.
    #[must_use]
    pub fn body(&self) -> String {
        let txn = self.doc.transact();
        txn.get_text("body")
            .map_or_else(String::new, |text| text.get_string(&txn))
    }

    /// Full v1 state accepted by Y.applyUpdate in Node and browsers.
    #[must_use]
    pub fn state(&self) -> Vec<u8> {
        self.doc
            .transact()
            .encode_state_as_update_v1(&StateVector::default())
    }

    /// A v1 state vector accepted by Y.encodeStateAsUpdate.
    #[must_use]
    pub fn state_vector(&self) -> Vec<u8> {
        self.doc.transact().state_vector().encode_v1()
    }

    /// Encode only changes missing from a peer's v1 state vector.
    ///
    /// # Errors
    /// Returns an error when the vector cannot be decoded. The hub may choose to
    /// send full state for a bad reconnect vector, matching Node's fallback.
    pub fn update_since(&self, vector: &[u8]) -> Result<Vec<u8>, Error> {
        let mut reader = wire::Reader::new(vector);
        let count = reader.uint().map_err(Error::Invalid)?;
        for _ in 0..count {
            reader.uint().map_err(Error::Invalid)?;
            reader.clock().map_err(Error::Invalid)?;
        }
        let vector = StateVector::decode_v1(vector)?;
        Ok(self.doc.transact().encode_state_as_update_v1(&vector))
    }

    /// Validate a peer update on a copy before admitting it.
    ///
    /// # Errors
    /// Refuses non-text content, malformed updates and text/state beyond limits.
    pub fn checked_update(&mut self, bytes: &[u8], max_bytes: usize) -> Result<Vec<u8>, Error> {
        if let Some(problem) = wire::text_only_update_problem(bytes) {
            return Err(Error::Invalid(format!("The update was refused: {problem}")));
        }
        let mut copy = Self::new("");
        copy.apply_update(&self.state())?;
        copy.apply_update(bytes)?;
        if copy.body().len() > max_bytes {
            return Err(Error::TooLarge(format!(
                "A space note holds at most {max_bytes} bytes"
            )));
        }
        let max_state = state_limit(u32::try_from(max_bytes)?);
        if copy.state().len() > max_state {
            return Err(Error::TooLarge(format!(
                "The note's editing state would pass {max_state} bytes"
            )));
        }
        let mut txn = self.doc.transact_mut();
        txn.apply_update(Update::decode_v1(bytes)?)?;
        Ok(txn.encode_update_v1())
    }

    /// Apply a writer's merged text using minimal UTF-16 splices in one transaction.
    ///
    /// # Errors
    /// Returns an error when the offsets exceed Yjs' u32 range.
    pub fn replace_text(&mut self, next: &str) -> Result<Vec<u8>, Error> {
        let edits = text_merge::text_edits(&self.body(), next)?;
        let text = self.doc.get_or_insert_text("body");
        let mut txn = self.doc.transact_mut();
        for edit in edits.into_iter().rev() {
            if edit.remove != 0 {
                text.remove_range(&mut txn, edit.index, edit.remove);
            }
            if !edit.insert.is_empty() {
                text.insert(&mut txn, edit.index, &edit.insert);
            }
        }
        Ok(txn.encode_update_v1())
    }

    /// Integrate an admitted v1 update. Duplicates are idempotent and dependencies
    /// arriving out of order remain pending until their predecessors arrive.
    ///
    /// # Errors
    /// Returns a decode or integration error. Callers must log/refuse these at the
    /// gateway boundary; this function never suppresses failures.
    pub fn apply_update(&mut self, update: &[u8]) -> Result<(), Error> {
        let update = Update::decode_v1(update)?;
        self.doc.transact_mut().apply_update(update)?;
        Ok(())
    }
}
