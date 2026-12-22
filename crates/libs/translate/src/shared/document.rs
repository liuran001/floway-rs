//! Port of `shared/document.ts`: a document for a target without documents.

use floway_json::Json;

use crate::error::TranslateError;
use crate::ir::input::{Document, Media};

pub(crate) const CLOSE_TAG: &str = "</document>";

pub(crate) fn opening(document: &Document) -> String {
    let mut out = "<document>".to_owned();
    for (tag, value) in [("title", &document.title), ("context", &document.context)] {
        if let Some(value) = value.as_ref().and_then(Json::as_str) {
            let value = value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            out.push_str(&format!("\n<{tag}>{value}</{tag}>"));
        }
    }
    out
}

pub(crate) fn image<'d>(image: &'d Media, transformations: Option<&Json>) -> Result<&'d Media, TranslateError> {
    if transformations.is_some_and(|transformations| transformations.get("oversized_image").is_some()) {
        return Err(TranslateError::input(
            "Cannot translate document image transformations to this protocol.",
        ));
    }
    Ok(image)
}
