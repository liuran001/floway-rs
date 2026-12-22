//! Port of `upstreams/vertex/runtime/src/endpoints.ts`.

use floway_json::string::encode_uri_component;

use crate::config::VertexUpstreamConfig;
use crate::model_id::VertexModelId;

/// <https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed#global-multi-region-and-regional-endpoints>
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/f48a849913537142498b8d42eb4dd8f9a20196be/packages/vertex-sdk/src/client.ts>
const MULTI_REGIONS: [&str; 2] = ["us", "eu"];

fn location_url(config: &VertexUpstreamConfig, version: &str) -> String {
    let VertexUpstreamConfig {
        project_id, location, ..
    } = config;
    let host = match location.as_str() {
        "global" => "aiplatform.googleapis.com".to_owned(),
        _ if MULTI_REGIONS.contains(&location.as_str()) => format!("aiplatform.{location}.rep.googleapis.com"),
        _ => format!("{location}-aiplatform.googleapis.com"),
    };
    format!("https://{host}/{version}/projects/{project_id}/locations/{location}")
}

/// `@` separates a Claude model from the date of its snapshot. It may stand in
/// a path, so it is sent as written.
/// <https://platform.claude.com/docs/en/build-with-claude/claude-models-on-google-cloud/google-managed#api-model-ids>
fn model_path_segment(model: &str) -> String {
    encode_uri_component(model).replace("%40", "@")
}

/// `vertexGeminiUrl`; the action comes with its query.
/// <https://docs.cloud.google.com/vertex-ai/docs/reference/rest/v1/projects.locations.publishers.models/streamGenerateContent>
pub fn gemini_url(config: &VertexUpstreamConfig, upstream_model_id: &str, action: &str) -> String {
    let VertexModelId { publisher, model } = VertexModelId::split(upstream_model_id);
    let base = location_url(config, "v1");
    let publisher = encode_uri_component(publisher.unwrap_or("google"));
    let model = model_path_segment(model);
    format!("{base}/publishers/{publisher}/models/{model}:{action}")
}

/// `vertexAnthropicMessagesUrl`. The model of a message is in the path, while
/// tokens are counted by one fixed model that reads it from the body.
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/f48a849913537142498b8d42eb4dd8f9a20196be/packages/vertex-sdk/src/client.ts>
pub fn anthropic_messages_url(config: &VertexUpstreamConfig, model: &str) -> String {
    let (base, model) = (location_url(config, "v1"), model_path_segment(model));
    format!("{base}/publishers/anthropic/models/{model}:streamRawPredict")
}

/// `vertexAnthropicCountTokensUrl`.
pub fn anthropic_count_tokens_url(config: &VertexUpstreamConfig) -> String {
    let base = location_url(config, "v1");
    format!("{base}/publishers/anthropic/models/count-tokens:rawPredict")
}

/// <https://docs.cloud.google.com/vertex-ai/generative-ai/docs/migrate/openai/auth-and-credentials>
pub fn openai_chat_completions_url(config: &VertexUpstreamConfig) -> String {
    format!("{}/endpoints/openapi/chat/completions", location_url(config, "v1"))
}

/// Decisions belong to the location, and only v1beta1 has them; the model is in
/// the body.
/// <https://github.com/googleapis/js-genai/blob/74ac6ca148de5e7fa5f68b415a052e8a596c9234/src/gaos/google-genai.ts#L278-L286>
/// <https://github.com/googleapis/js-genai/blob/74ac6ca148de5e7fa5f68b415a052e8a596c9234/src/gaos/funcs/decisions-create.ts#L95>
pub fn decisions_url(config: &VertexUpstreamConfig) -> String {
    format!("{}/decisions", location_url(config, "v1beta1"))
}
