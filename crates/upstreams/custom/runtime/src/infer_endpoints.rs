//! What a listed model without a stated kind is, by its id. Port of
//! `upstreams/custom/runtime/src/infer-endpoints.ts`.

use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints};

/// Words in the ids of the embedding models of OpenAI, Voyage, Cohere, Mistral
/// and those people run themselves.
const EMBEDDING_WORDS: [&str; 9] = [
    "embed",
    "embedding",
    "embeddings",
    "bge",
    "e5",
    "gte",
    "uae",
    "nomic",
    "voyage",
];

/// OpenAI's `whisper-*` and `*-transcribe-*`.
/// <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L36236-L36277>
const TRANSCRIPTION_WORDS: [&str; 2] = ["whisper", "transcribe"];

/// `inferEndpointsFromModelId`. `None` leaves the model to the endpoints of
/// its upstream. Of image models only `gpt-image` is known; operators state
/// the others.
pub fn infer_endpoints(id: &str) -> Option<ModelEndpoints> {
    let id = id.to_lowercase();
    let has_word = |words: &[&str]| id.split(['/', '_', '-', '.']).any(|word| words.contains(&word));
    if has_word(&EMBEDDING_WORDS) {
        return Some(ModelEndpoints::of(&[ModelEndpoint::OpenaiEmbeddings]));
    }
    if id == "gpt-image" || id.starts_with("gpt-image-") {
        return Some(ModelEndpoints::of(&[
            ModelEndpoint::OpenaiImagesGenerations,
            ModelEndpoint::OpenaiImagesEdits,
        ]));
    }
    has_word(&TRANSCRIPTION_WORDS).then(|| ModelEndpoints::of(&[ModelEndpoint::OpenaiAudioTranscriptions]))
}
