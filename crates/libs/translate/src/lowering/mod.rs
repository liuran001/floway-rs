//! Port of `lowering`: states what only some upstreams of a protocol know in
//! terms that all of them do.

pub(crate) mod agent_message;
mod custom_tool;
pub(crate) mod standalone_tool_output;

pub use agent_message::lower_agent_messages;
pub use custom_tool::{ChatRestorer, ResponsesRestorer, lower_chat_custom_tools, lower_responses_custom_tools};
use floway_json::{Json, ObjectExt, Text, json};
pub use standalone_tool_output::lower_standalone_tool_outputs;

use crate::error::TranslateError;
use crate::shared::{array, kind};

/// `LoweringStreamRestorer`: turns the events of an upstream that got a lowered
/// request into those of one that got the client's.
pub trait StreamRestorer: Send {
    /// Adds what `event` comes to to `out`.
    fn push(&mut self, event: Json, out: &mut Vec<Json>);
    /// Adds what is left when the stream ends.
    fn flush(&mut self, out: &mut Vec<Json>);
}

/// The payload with what `content` makes of the items `is_lowered` accepts as
/// messages of the user, or `None` if there is no such item.
fn as_user_messages(
    payload: &Json,
    is_lowered: impl Fn(&Json) -> bool,
    content: impl Fn(&Json, usize) -> Result<Vec<Json>, TranslateError>,
) -> Result<Option<Json>, TranslateError> {
    let input = array(payload, "input");
    let Some(fields) = payload.as_object().filter(|_| input.iter().any(&is_lowered)) else {
        return Ok(None);
    };
    let input = input.iter().enumerate().map(|(index, item)| match is_lowered(item) {
        true => Ok(json!({ "type": "message", "role": "user", "content": content(item, index)? })),
        false => Ok(item.clone()),
    });
    let input: Result<Vec<Json>, TranslateError> = input.collect();
    let mut lowered = fields.clone();
    lowered.set("input", input?);
    Ok(Some(lowered.into()))
}

/// Adds text to a message's content, to the text it ends in if there is one.
fn push_text(content: &mut Vec<Json>, text: impl Into<Text>) {
    let text = text.into();
    if let Some(last) = content.last_mut().filter(|part| kind(part) == "input_text") {
        let joined = last
            .get("text")
            .and_then(Json::as_text)
            .map(|last| Text::concat([last, &text]));
        if let (Some(part), Some(joined)) = (last.as_object_mut(), joined) {
            part.set("text", joined);
        }
        return;
    }
    content.push(json!({ "type": "input_text", "text": text }));
}
