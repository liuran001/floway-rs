//! Port of `upstreams/azure/runtime/src/endpoint.ts`.

use anyhow::Result;
use floway_json::string::{encode_uri_component, trim};
use floway_upstream_shared::ValidationError;
use floway_upstream_shared::model_config::non_empty_string_field;
use serde_json::Value;
use url::Url;

const OPENAI_HOST_SUFFIX: &str = ".openai.azure.com";
const SERVICES_HOST_SUFFIX: &str = ".services.ai.azure.com";

fn without_slashes(text: &str) -> &str {
    text.trim_end_matches('/')
}

/// Whether `path` is the root of a Foundry project,
/// `/^\/api\/projects\/[^/]+$/`.
fn is_project_root(path: &str) -> bool {
    path.strip_prefix("/api/projects/")
        .is_some_and(|project| !project.is_empty() && !project.contains('/'))
}

fn is_anthropic_base(path: &str) -> bool {
    matches!(path, "/anthropic" | "/anthropic/v1" | "/anthropic/v1/messages")
}

/// `azureEndpointField`.
pub fn endpoint_field(value: Option<&Value>) -> Result<String, ValidationError> {
    const LABEL: &str = "azure upstream config: endpoint";
    let malformed = |reason: &str| Err(ValidationError(format!("Malformed {LABEL}: {reason}")));
    if value.is_none() {
        return malformed("is required");
    }
    let text = non_empty_string_field(value, LABEL)?;
    let text = without_slashes(trim(&text));
    let parsed = Url::parse(text).ok();
    let parsed = parsed.filter(|url| matches!(url.scheme(), "http" | "https") && !text.contains(['?', '#']));
    let Some(url) = parsed else {
        return malformed("must be an http(s) URL without query or fragment");
    };
    let host = url.host_str().unwrap_or_default();
    let is_azure = [OPENAI_HOST_SUFFIX, SERVICES_HOST_SUFFIX]
        .iter()
        .any(|suffix| host.strip_suffix(suffix).is_some_and(|name| !name.is_empty()));
    if url.scheme() != "https" || !is_azure {
        return malformed("must be an https Azure URL on *.openai.azure.com or *.services.ai.azure.com");
    }
    let path = without_slashes(url.path());
    if !path.is_empty() && !is_project_root(path) && !path.ends_with("/openai/v1") && !is_anthropic_base(path) {
        return malformed(
            "must be an Azure resource root, a Foundry project endpoint, an OpenAI v1 URL ending in /openai/v1, an /anthropic URL, an /anthropic/v1 URL, or an /anthropic/v1/messages URL",
        );
    }
    Ok(text.to_owned())
}

/// `azureOpenAiV1Url`.
pub fn openai_v1_url(endpoint: &str, path: &str) -> Result<String> {
    let mut url = Url::parse(without_slashes(endpoint))?;
    let own = without_slashes(url.path()).to_owned();
    let base = if own.ends_with("/openai/v1") {
        own
    } else if is_project_root(&own) {
        format!("{own}/openai/v1")
    } else {
        "/openai/v1".to_owned()
    };
    url.set_path(&base);
    Ok(format!("{}{path}", without_slashes(url.as_str())))
}

/// `azureResourceRootUrl`. Decisions are served by the resource, not under its
/// OpenAI API.
/// <https://learn.microsoft.com/en-us/azure/foundry/foundry-models/how-to/use-foundry-models-microsoft-decision>
pub fn resource_root_url(endpoint: &str) -> Result<String> {
    let mut url = Url::parse(without_slashes(endpoint))?;
    url.set_path("");
    Ok(without_slashes(url.as_str()).to_owned())
}

/// `azureAnthropicBaseUrl`. Anthropic's API belongs to the resource, whichever
/// of its endpoints is configured.
pub fn anthropic_base_url(endpoint: &str) -> Result<String> {
    let mut url = Url::parse(without_slashes(endpoint))?;
    let host = url.host_str().unwrap_or_default();
    if let Some(name) = host.strip_suffix(OPENAI_HOST_SUFFIX) {
        let host = format!("{name}{SERVICES_HOST_SUFFIX}");
        url.set_host(Some(&host))?;
    }
    url.set_path("/anthropic");
    Ok(without_slashes(url.as_str()).to_owned())
}

/// `azureDeploymentScopedOpenAIAudioTranscriptionUrl`. The deployment is in the
/// path, so the form has no `model`. This version of the route serves Whisper
/// and the GPT models alike.
/// <https://github.com/Azure/azure-rest-api-specs/blob/b0a48bcbffead733affe03944ef09f5e8d12f8c8/specification/cognitiveservices/OpenAI.Inference/models/audio/audio_transcription.tsp#L119-L126>
/// <https://github.com/Azure/azure-rest-api-specs/blob/928047803788f7377fa003a26ba2bdc2e0fcccc0/specification/cognitiveservices/OpenAI.Inference/routes/audio_transcription.tsp#L19-L49>
pub fn transcription_url(endpoint: &str, deployment: &str) -> Result<String> {
    let mut url = Url::parse(endpoint)?;
    let deployment = encode_uri_component(deployment);
    url.set_path(&format!("/openai/deployments/{deployment}/audio/transcriptions"));
    url.set_query(Some("api-version=2025-04-01-preview"));
    url.set_fragment(None);
    Ok(url.into())
}
