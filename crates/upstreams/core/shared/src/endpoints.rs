//! Port of `upstreams/core/shared/src/endpoints.ts`.

use serde::{Deserialize, Serialize};

use crate::error::ValidationError;

/// `MODEL_KINDS`, in declaration order.
pub const MODEL_KINDS: [ModelKind; 5] = [
    ModelKind::Generation,
    ModelKind::Embedding,
    ModelKind::Rerank,
    ModelKind::Transcription,
    ModelKind::Decision,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelKind {
    Generation,
    Embedding,
    Rerank,
    Transcription,
    Decision,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Generation => "generation",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::Transcription => "transcription",
            Self::Decision => "decision",
        }
    }
}

/// `parseModelKind(value, label)`; the error reads `<label> is invalid: <JSON>`.
pub fn parse_model_kind(value: &serde_json::Value, label: &str) -> Result<ModelKind, ValidationError> {
    value
        .as_str()
        .and_then(|text| MODEL_KINDS.into_iter().find(|kind| kind.as_str() == text))
        .ok_or_else(|| ValidationError(format!("{label} is invalid: {value}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_known_kinds_and_reports_the_rest() {
        for kind in MODEL_KINDS {
            assert_eq!(parse_model_kind(&json!(kind.as_str()), "k"), Ok(kind));
        }
        assert_eq!(
            parse_model_kind(&json!("chat"), "model_aliases.kind for a")
                .unwrap_err()
                .0,
            r#"model_aliases.kind for a is invalid: "chat""#
        );
        assert_eq!(parse_model_kind(&json!(1), "k").unwrap_err().0, "k is invalid: 1");
    }
}
