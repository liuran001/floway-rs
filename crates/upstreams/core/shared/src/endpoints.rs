//! Port of `upstreams/core/shared/src/endpoints.ts`.

use std::collections::HashMap;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// One endpoint a model may be served by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModelEndpoint {
    /// OpenAI text completions, passthrough only: never translated to or from
    /// the four conversational endpoints below.
    OpenaiCompletions,
    OpenaiChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
    /// Streaming and `countTokens` included.
    GeminiGenerateContent,
    OpenaiEmbeddings,
    OpenaiImagesGenerations,
    OpenaiImagesEdits,
    Rerank,
    OpenaiAudioTranscriptions,
    Decision,
}

use ModelEndpoint::*;

/// `MODEL_ENDPOINT_KEYS`.
pub const MODEL_ENDPOINTS: [ModelEndpoint; 11] = [
    OpenaiCompletions,
    OpenaiChatCompletions,
    OpenaiResponses,
    AnthropicMessages,
    GeminiGenerateContent,
    OpenaiEmbeddings,
    OpenaiImagesGenerations,
    OpenaiImagesEdits,
    Rerank,
    OpenaiAudioTranscriptions,
    Decision,
];

impl ModelEndpoint {
    pub fn as_str(self) -> &'static str {
        match self {
            OpenaiCompletions => "openaiCompletions",
            OpenaiChatCompletions => "openaiChatCompletions",
            OpenaiResponses => "openaiResponses",
            AnthropicMessages => "anthropicMessages",
            GeminiGenerateContent => "geminiGenerateContent",
            OpenaiEmbeddings => "openaiEmbeddings",
            OpenaiImagesGenerations => "openaiImagesGenerations",
            OpenaiImagesEdits => "openaiImagesEdits",
            Rerank => "rerank",
            OpenaiAudioTranscriptions => "openaiAudioTranscriptions",
            Decision => "decision",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        MODEL_ENDPOINTS.into_iter().find(|endpoint| endpoint.as_str() == name)
    }
}

/// `ModelEndpoints`: the endpoints a model is served by. In JSON an object
/// with an empty object for each. Sub-paths (`/messages/count_tokens`,
/// `/responses/compact`) follow their base endpoint.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct ModelEndpoints(u16);

impl ModelEndpoints {
    pub const NONE: Self = Self(0);

    pub const fn of(endpoints: &[ModelEndpoint]) -> Self {
        let (mut set, mut at) = (0, 0);
        while at < endpoints.len() {
            set |= 1 << endpoints[at] as u16;
            at += 1;
        }
        Self(set)
    }

    pub const fn has(self, endpoint: ModelEndpoint) -> bool {
        self.0 & Self::of(&[endpoint]).0 != 0
    }

    pub fn insert(&mut self, endpoint: ModelEndpoint) {
        self.0 |= Self::of(&[endpoint]).0;
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    const fn meets(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    pub fn iter(self) -> impl Iterator<Item = ModelEndpoint> {
        MODEL_ENDPOINTS.into_iter().filter(move |endpoint| self.has(*endpoint))
    }

    /// A conversational endpoint, translatable to the others.
    pub const fn has_chat(self) -> bool {
        self.meets(Self::of(&[
            OpenaiChatCompletions,
            OpenaiResponses,
            AnthropicMessages,
            GeminiGenerateContent,
        ]))
    }

    pub const fn has_text_generation(self) -> bool {
        self.has(OpenaiCompletions) || self.has_chat()
    }

    pub const fn has_image(self) -> bool {
        self.meets(Self::of(&[OpenaiImagesGenerations, OpenaiImagesEdits]))
    }

    /// `kindForEndpoints`: a mixed set takes the first match, while dispatch
    /// still looks at each endpoint.
    pub const fn kind(self) -> ModelKind {
        if self.has(OpenaiEmbeddings) {
            ModelKind::Embedding
        } else if self.has(Rerank) {
            ModelKind::Rerank
        } else if self.has(OpenaiAudioTranscriptions) {
            ModelKind::Transcription
        } else if self.has(Decision) {
            ModelKind::Decision
        } else {
            ModelKind::Generation
        }
    }
}

impl std::fmt::Debug for ModelEndpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

impl FromIterator<ModelEndpoint> for ModelEndpoints {
    fn from_iter<I: IntoIterator<Item = ModelEndpoint>>(endpoints: I) -> Self {
        let mut set = Self::NONE;
        endpoints.into_iter().for_each(|endpoint| set.insert(endpoint));
        set
    }
}

impl Serialize for ModelEndpoints {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let empty = serde_json::Map::new();
        serializer.collect_map(self.iter().map(|endpoint| (endpoint.as_str(), &empty)))
    }
}

impl<'de> Deserialize<'de> for ModelEndpoints {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = HashMap::<String, IgnoredAny>::deserialize(deserializer)?;
        Ok(map.keys().filter_map(|name| ModelEndpoint::from_name(name)).collect())
    }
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
