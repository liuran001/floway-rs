//! Port of `gemini-generate-content/part.ts`.

use floway_json::JsonObject;

/// The content a part carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartKind {
    Text,
    InlineData,
    FunctionCall,
    FunctionResponse,
    FileData,
    ExecutableCode,
    CodeExecutionResult,
    ToolCall,
    ToolResponse,
}

/// The one list of content-bearing fields, so that no reader of parts can
/// silently drop one.
const DATA_FIELDS: [(&str, PartKind); 9] = [
    ("text", PartKind::Text),
    ("inlineData", PartKind::InlineData),
    ("functionCall", PartKind::FunctionCall),
    ("functionResponse", PartKind::FunctionResponse),
    ("fileData", PartKind::FileData),
    ("executableCode", PartKind::ExecutableCode),
    ("codeExecutionResult", PartKind::CodeExecutionResult),
    ("toolCall", PartKind::ToolCall),
    ("toolResponse", PartKind::ToolResponse),
];

/// Readers must refuse these parts, since coercing them would lose data.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PartError {
    #[error("Gemini generateContent part sets conflicting content fields: {0}.")]
    Conflicting(String),
    #[error("Gemini generateContent part has no recognized content. Keys present: {0}.")]
    Unrecognized(String),
}

pub fn has_part_data(part: &JsonObject) -> bool {
    DATA_FIELDS.iter().any(|(field, _)| part.contains_key(*field))
}

/// What the part carries, or `None` when it only carries a thought signature.
/// A part may be nothing else.
/// <https://github.com/googleapis/js-genai/blob/ca5690c0999f499f69bb69ea6187ef29d26ddfef/test/unit/types_test.ts#L125-L140>
pub fn part_kind(part: &JsonObject) -> Result<Option<PartKind>, PartError> {
    let present: Vec<_> = DATA_FIELDS
        .iter()
        .filter(|(field, _)| part.contains_key(*field))
        .collect();
    match present[..] {
        [(_, kind)] => Ok(Some(*kind)),
        [] if part.contains_key("thoughtSignature") => Ok(None),
        [] if part.is_empty() => Err(PartError::Unrecognized("(none)".to_owned())),
        [] => {
            let keys: Vec<_> = part.keys().map(String::as_str).collect();
            Err(PartError::Unrecognized(keys.join(", ")))
        }
        _ => {
            let fields: Vec<_> = present.iter().map(|(field, _)| *field).collect();
            Err(PartError::Conflicting(fields.join(", ")))
        }
    }
}
