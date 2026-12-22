//! Port of `shared/custom-tool.ts` and the wrapper of `lowering/custom-tool.ts`:
//! a freeform tool as a function of one string.

use floway_json::{Json, json, parse};

use crate::error::TranslateError;
use crate::ir::input::CustomToolFormat;

/// `requireKnownCustomToolFormat`.
pub(crate) fn require_known(format: Option<&CustomToolFormat>) -> Result<Option<&CustomToolFormat>, TranslateError> {
    match format {
        Some(CustomToolFormat::Unrecognized(_)) => Err(TranslateError::input(
            "Cannot translate an unrecognized custom tool format.",
        )),
        format => Ok(format),
    }
}

/// `buildCustomToolInputSchema`. A grammar becomes a hint in the description.
pub(crate) fn input_schema(format: Option<&CustomToolFormat>) -> Result<Json, TranslateError> {
    let description = match require_known(format)? {
        Some(CustomToolFormat::Grammar { definition, syntax }) if !definition.is_empty() => {
            let syntax = match syntax.as_str() {
                "lark" => "Lark grammar".to_owned(),
                "regex" => "Regex".to_owned(),
                "" => "Grammar".to_owned(),
                syntax => format!("Grammar ({syntax})"),
            };
            Some(format!("{syntax}: {definition}"))
        }
        _ => None,
    };
    Ok(json!({
        "type": "object",
        "additionalProperties": false,
        "required": json!(["input"]),
        "properties": json!({
            "input": json!({ "type": "string", "description"?: description }),
        }),
    }))
}

/// `unwrapCustomToolInput`. What is not wrapped is the input itself.
pub(crate) fn unwrap_input(wrapped: &str) -> String {
    parse(wrapped)
        .ok()
        .and_then(|value| value.get("input").and_then(Json::as_str).map(str::to_owned))
        .unwrap_or_else(|| wrapped.to_owned())
}
