//! Port of `lowering`: states what only some upstreams of a protocol know in
//! terms that all of them do.

pub(crate) mod agent_message;
pub(crate) mod standalone_tool_output;

use floway_json::{Json, ObjectExt, Text, json};

use crate::shared::kind;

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
