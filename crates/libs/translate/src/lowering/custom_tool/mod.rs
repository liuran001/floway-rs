//! Port of `lowering/custom-tool.ts`: freeform tools as functions of one
//! string, for upstreams that know no others.

mod chat;
mod responses;

use std::collections::HashSet;

pub use chat::{ChatRestorer, lower_chat_custom_tools};
use floway_json::string::length;
use floway_json::{Json, Unspiller, json};
pub use responses::{ResponsesRestorer, lower_responses_custom_tools};

use crate::error::TranslateError;
use crate::ir::input::CustomToolFormat;
use crate::shared::{kind, present, utf16_prefix};

const LONGEST_NAME: usize = 64;

fn wrap_input(input: &Json, path: &str, unspiller: &mut Unspiller<'_>) -> Result<String, TranslateError> {
    let input = input.as_text().ok_or_else(|| not_a_string(path))?;
    Ok(json!({ "input": unspiller.text(input)? }).stringify()?)
}

fn not_a_string(path: &str) -> TranslateError {
    TranslateError::input_at(format!("Invalid type for '{path}': expected a string."), path)
}

/// The `name` of what is declared, called or selected at `path`.
fn name<'j>(stated: Option<&'j Json>, path: &str) -> Result<&'j str, TranslateError> {
    let name = stated.and_then(|stated| stated.get("name")).and_then(Json::as_str);
    name.ok_or_else(|| not_a_string(&format!("{path}.name")))
}

/// `grammar` is where the protocol states one's syntax and definition.
fn read_format<'j>(
    format: Option<&'j Json>,
    grammar: impl FnOnce(&'j Json) -> Option<&'j Json>,
    path: &str,
) -> Result<Option<CustomToolFormat>, TranslateError> {
    let Some(format) = present(format) else { return Ok(None) };
    if format.as_object().is_none() {
        let message = format!("Invalid type for '{path}': expected an object.");
        return Err(TranslateError::input_at(message, path));
    }
    let known = match kind(format) {
        "text" => Some(CustomToolFormat::Text),
        "grammar" => grammar(format).and_then(|grammar| {
            let field = |key: &str| grammar.get(key).and_then(Json::as_str).map(str::to_owned);
            Some(CustomToolFormat::Grammar {
                definition: field("definition")?,
                syntax: field("syntax")?,
            })
        }),
        _ => None,
    };
    known.map(Some).ok_or_else(|| {
        let message = format!("Cannot lower an unrecognized custom tool format at '{path}'.");
        TranslateError::input_at(message, path)
    })
}

/// `allocateLoweredCustomToolName`: the tool's own name, unless a function has
/// it.
fn allocate_name(name: &str, functions: Option<&HashSet<String>>, taken: &mut HashSet<String>) -> String {
    let allocated = match functions.is_some_and(|functions| functions.contains(name)) {
        false => name.to_owned(),
        true => (2u64..)
            .map(|suffix| {
                let ending = format!("_{suffix}");
                utf16_prefix(name, LONGEST_NAME - length(&ending)) + &ending
            })
            .find(|candidate| !taken.contains(candidate))
            .expect("some number is free"),
    };
    taken.insert(allocated.clone());
    allocated
}
