//! How to find out whether an upstream answers for a model. The TypeScript
//! implementation does not have this.

use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};
use floway_upstream_shared::model::UpstreamModel;
use serde::Serialize;

/// What a model is asked for when it is tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrialKind {
    Chat,
    Completion,
    /// Makes a real image, which costs more than the others.
    Image,
    Embedding,
    Rerank,
    Transcription,
    Decision,
}

impl TrialKind {
    /// `None` for a model that is served by nothing this knows a small request
    /// for, such as one that only edits images.
    pub fn of(model: &UpstreamModel) -> Option<Self> {
        let has = |endpoint| model.endpoints.has(endpoint);
        match model.kind {
            ModelKind::Generation => {
                let makes_images = has(ModelEndpoint::OpenaiImagesGenerations)
                    || has(ModelEndpoint::GeminiGenerateContent) && model.supports_image_output();
                if model.supports_text_output() && model.endpoints.has_chat() {
                    Some(Self::Chat)
                } else if makes_images {
                    Some(Self::Image)
                } else {
                    has(ModelEndpoint::OpenaiCompletions).then_some(Self::Completion)
                }
            }
            ModelKind::Embedding => has(ModelEndpoint::OpenaiEmbeddings).then_some(Self::Embedding),
            ModelKind::Rerank => has(ModelEndpoint::Rerank).then_some(Self::Rerank),
            ModelKind::Transcription => has(ModelEndpoint::OpenaiAudioTranscriptions).then_some(Self::Transcription),
            ModelKind::Decision => has(ModelEndpoint::Decision).then_some(Self::Decision),
        }
    }
}
