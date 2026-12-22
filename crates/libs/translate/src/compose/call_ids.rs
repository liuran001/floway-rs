//! Port of `composition/request/call-ids.ts`.

use std::collections::HashSet;

use super::{Piece, RestoredTurn};
use crate::error::TranslateError;
use crate::ir::input::{AnsweredCall, AssistantItem, ClientItem};
use crate::shared::utf16_prefix;

#[derive(Debug, Clone)]
pub(crate) struct PendingCall {
    pub name: String,
    pub call_id: Option<String>,
    /// See [`AnsweredCall::wire_id`].
    pub wire_id: Option<String>,
    /// See [`AnsweredCall::legacy`].
    pub legacy: bool,
}

struct Allocator {
    /// Every id the conversation states, so that none made up here meets one
    /// that comes later.
    claimed: HashSet<String>,
    allocated: usize,
    max_length: Option<usize>,
}

impl Allocator {
    fn allocate(&mut self, name: &str) -> String {
        loop {
            self.allocated += 1;
            let suffix = format!("_call_{}", self.allocated);
            let id = match self.max_length {
                Some(max) => format!("{}{suffix}", utf16_prefix(name, max.saturating_sub(suffix.len()))),
                None => format!("{name}{suffix}"),
            };
            if self.claimed.insert(id.clone()) {
                return id;
            }
        }
    }
}

/// `assignCallIds`: gives every call an id and every result the id of the call
/// it answers. A result without an id answers the oldest open call of its name,
/// or of any name when it states none.
pub(crate) fn assign_call_ids(
    pieces: &mut [Piece],
    restored_calls: impl Fn(&RestoredTurn) -> Result<Vec<PendingCall>, TranslateError>,
    max_generated_length: Option<usize>,
) -> Result<(), TranslateError> {
    let mut ids = Allocator {
        claimed: HashSet::new(),
        allocated: 0,
        max_length: max_generated_length,
    };
    let mut restored = Vec::new();
    for piece in &*pieces {
        match piece {
            Piece::Restored(turn) => {
                let calls = restored_calls(turn)?;
                ids.claimed.extend(calls.iter().filter_map(|call| call.call_id.clone()));
                restored.push(calls);
            }
            Piece::Client(items) => ids.claimed.extend(items.iter().filter_map(|item| match item {
                ClientItem::ToolResult(result) => result.call_id.clone(),
                _ => None,
            })),
            Piece::Assistant(items) => ids.claimed.extend(items.iter().filter_map(|item| match item {
                AssistantItem::Call(call) => call.call_id.clone(),
                _ => None,
            })),
        }
    }

    let mut restored = restored.into_iter();
    let mut pending = Vec::<AnsweredCall>::new();
    let mut order = 0..;
    for piece in pieces {
        match piece {
            Piece::Restored(_) => {
                for call in restored.next().unwrap_or_default() {
                    pending.push(AnsweredCall {
                        order: order.next().unwrap_or_default(),
                        call_id: call.call_id.unwrap_or_else(|| ids.allocate(&call.name)),
                        name: call.name,
                        restored: true,
                        wire_id: call.wire_id,
                        legacy: call.legacy,
                    });
                }
            }
            Piece::Client(items) => {
                for item in items {
                    let ClientItem::ToolResult(result) = item else { continue };
                    let answered = answer(&mut pending, result.call_id.as_deref(), result.name.as_deref())?;
                    result.call_id = Some(answered.call_id.clone());
                    result.answered = Some(Box::new(answered));
                }
            }
            Piece::Assistant(items) => {
                for item in items {
                    let AssistantItem::Call(call) = item else { continue };
                    let call_id = call.call_id.take().unwrap_or_else(|| ids.allocate(&call.name));
                    call.call_id = Some(call_id.clone());
                    pending.push(AnsweredCall {
                        order: order.next().unwrap_or_default(),
                        name: call.name.clone(),
                        call_id,
                        restored: false,
                        wire_id: None,
                        legacy: false,
                    });
                }
            }
        }
    }
    Ok(())
}

fn answer(
    pending: &mut Vec<AnsweredCall>,
    call_id: Option<&str>,
    name: Option<&str>,
) -> Result<AnsweredCall, TranslateError> {
    let index = match (call_id, name) {
        (Some(call_id), _) => pending.iter().position(|call| call.call_id == call_id),
        (None, Some(name)) => pending.iter().position(|call| call.name == name),
        (None, None) => Some(0),
    };
    let Some(index) = index else {
        return Err(TranslateError::input(match (call_id, name) {
            (Some(call_id), _) => {
                format!(
                    "Cannot translate a tool result answering '{call_id}': no call of this conversation states that id."
                )
            }
            (None, Some(name)) => format!("Cannot translate a tool result that answers no call (name: {name})."),
            (None, None) => "Cannot translate a tool result that answers no call (name: unstated).".to_owned(),
        }));
    };
    if index >= pending.len() {
        return Err(TranslateError::input(
            "Cannot translate a tool result that answers no call.",
        ));
    }
    Ok(pending.remove(index))
}
