//! Port of `composition`: reads a request in one protocol and writes it in
//! another, and the response the other way.

mod call_ids;
mod tool_names;

pub(crate) use call_ids::{PendingCall, assign_call_ids};
pub(crate) use tool_names::{ToolNames, allocate_tool_names};

use floway_json::Json;

use crate::error::TranslateError;
use crate::ir::input::{AssistantItem, ClientItem, InputTurn, RequestHeader};

/// The turns of a request, one after another.
pub(crate) struct Reading<'p> {
    pub request: RequestHeader,
    pub turns: Vec<TurnSlot<'p>>,
}

type Turns<'p> = Box<dyn FnOnce() -> Result<Vec<InputTurn>, TranslateError> + 'p>;

pub(crate) enum TurnSlot<'p> {
    Client(Turns<'p>),
    Assistant {
        /// As the source's protocol states it, for its sidecar.
        turn: Json,
        turns: Turns<'p>,
        call_ids: Vec<Option<String>>,
    },
}

/// A stretch of a conversation on its way to the target.
#[derive(Debug, Clone)]
pub(crate) enum Piece {
    Client(Vec<ClientItem>),
    Assistant(Vec<AssistantItem>),
    Restored(RestoredTurn),
}

/// A turn that comes from the target and returns to it as it was.
#[derive(Debug, Clone)]
pub(crate) struct RestoredTurn {
    pub turn: Json,
    /// The ids the source knows the turn's calls by.
    pub source_call_ids: Vec<Option<String>>,
}

/// `resolveReading`. Client turns that meet become one.
pub(crate) fn resolve(
    slots: Vec<TurnSlot<'_>>,
    restore: impl Fn(&Json) -> Result<Option<Json>, TranslateError>,
) -> Result<Vec<Piece>, TranslateError> {
    let mut pieces = Vec::new();
    let append = |turns: Vec<InputTurn>, pieces: &mut Vec<Piece>| {
        for turn in turns {
            match (pieces.last_mut(), turn) {
                (Some(Piece::Client(items)), InputTurn::Client(more)) => items.extend(more),
                (_, InputTurn::Client(items)) => pieces.push(Piece::Client(items)),
                (_, InputTurn::Assistant(items)) => pieces.push(Piece::Assistant(items)),
            }
        }
    };
    for slot in slots {
        match slot {
            TurnSlot::Client(turns) => append(turns()?, &mut pieces),
            TurnSlot::Assistant { turn, turns, call_ids } => match restore(&turn)? {
                Some(turn) => pieces.push(Piece::Restored(RestoredTurn {
                    turn,
                    source_call_ids: call_ids,
                })),
                None => append(turns()?, &mut pieces),
            },
        }
    }
    Ok(pieces)
}

/// Turns the target's writer groups into messages of its own, or a turn that is
/// one already.
pub(crate) enum Segment {
    Turns {
        turns: Vec<Piece>,
        /// Nothing precedes them, so what they open with may become the
        /// request's instructions.
        leading: bool,
    },
    Restored(Json),
}

/// `segmentTurns`.
pub(crate) fn segment(pieces: Vec<Piece>) -> Vec<Segment> {
    let mut segments = Vec::new();
    for piece in pieces {
        match (piece, segments.last_mut()) {
            (Piece::Restored(restored), _) => segments.push(Segment::Restored(restored.turn)),
            (piece, Some(Segment::Turns { turns, .. })) => turns.push(piece),
            (piece, last) => {
                let leading = last.is_none();
                segments.push(Segment::Turns {
                    turns: vec![piece],
                    leading,
                });
            }
        }
    }
    segments
}
