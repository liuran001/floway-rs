//! What lets a conversation return to its target as the target wrote it.
//!
//! A source protocol cannot state everything a target's turn holds, such as
//! signed reasoning. So a translated turn carries a sidecar: the target's own
//! turn, sealed by the caller's codec. When the client sends the turn back
//! unchanged, which the sidecar's digest shows, the target gets its own turn
//! again. Text the client's turn holds anyway is referred to, not repeated.
//!
//! Clients keep sidecars in their histories, so the format is fixed: either
//! implementation reads what the other wrote.

mod digest;
mod references;
mod sidecar;
mod text_groups;

use std::collections::HashMap;
use std::sync::Arc;

use floway_json::Json;

pub(crate) use digest::{Digest, TurnMaterials, digest_of};
pub(crate) use references::{EmittedField, FieldKind, FragmentId, ReadField, References};
pub(crate) use sidecar::{LazySchema, SidecarOccurrence, restore_turn};
pub use sidecar::{SidecarCodec, SidecarValue};
pub(crate) use text_groups::{TextPlacements, group_texts};

use crate::Protocol;
use crate::error::TranslateError;

/// A step into a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Key {
    Field(&'static str),
    Index(usize),
}

pub(crate) type Path = Vec<Key>;

/// `[..]` of field names and indices.
macro_rules! at {
    ($($key:expr),* $(,)?) => { ::std::vec![$($crate::round_trip::Key::from($key)),*] };
}
pub(crate) use at;

impl From<&'static str> for Key {
    fn from(field: &'static str) -> Self {
        Self::Field(field)
    }
}

impl From<usize> for Key {
    fn from(index: usize) -> Self {
        Self::Index(index)
    }
}

pub(crate) fn value_at<'j>(value: &'j Json, path: &[Key]) -> Option<&'j Json> {
    path.iter().try_fold(value, |value, key| match key {
        Key::Field(field) => value.get(field),
        Key::Index(index) => value.as_array()?.get(*index),
    })
}

/// Where the fields of a turn are, in the order they are visited.
pub(crate) type Fields<F> = Vec<(Path, F)>;

/// `createRoundTripCoordinator`: what the reader of the target's stream leaves
/// for the writer of the source's.
pub(crate) struct RoundTrip {
    pub references: References,
    source: Protocol,
    target: Protocol,
    codec: Arc<dyn SidecarCodec>,
    /// The target's own turn, by choice.
    turns: HashMap<usize, (Json, Fields<ReadField>)>,
}

impl RoundTrip {
    pub(crate) fn new(source: Protocol, target: Protocol, codec: Arc<dyn SidecarCodec>) -> Self {
        Self {
            references: References::default(),
            source,
            target,
            codec,
            turns: HashMap::new(),
        }
    }

    pub(crate) fn assistant_turn(&mut self, choice: usize, turn: Json, fields: Fields<ReadField>) {
        self.turns.insert(choice, (turn, fields));
    }

    /// The sidecar of the turn the source's writer has written as `turn`.
    pub(crate) fn encode_sidecar(
        &mut self,
        choice: usize,
        digest: Digest,
        turn: &Json,
        emitted: &Fields<EmittedField>,
        placements: &TextPlacements,
    ) -> Result<String, TranslateError> {
        let (native, fields) = self
            .turns
            .get(&choice)
            .ok_or_else(|| TranslateError::stream(format!("Missing native assistant turn for choice {choice}")))?;
        let emitted = references::emitted_placements(turn, emitted, placements)?;
        let (native, hashes) = self.references.refer(native, fields, &emitted)?;
        let sidecar = sidecar::envelope(self.source, self.target, native, hashes, digest);
        Ok(self.codec.encode(sidecar)?)
    }
}
