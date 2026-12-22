//! The model lists. Which one a request gets depends on what its client says
//! it is, never on the path: Codex, Claude Code, Pi, OMP, TypeSafe and Gemini
//! have formats of their own, and everyone else gets the models as OpenAI and
//! Anthropic list them at once. Port of `gateway/data-plane/src/models/http.ts`.

mod gemini;
mod omp;
mod pi;

use std::borrow::Cow;
use std::sync::Arc;

use anyhow::{Context as _, Error, Result};
use axum::response::Response;
use floway_gateway_agent_setup::{
    DEFAULT_AGENT_SETUP_PROVIDER, is_agent_setup_provider, normalize_agent_setup_endpoint,
};
use floway_gateway_catalog::load_models;
use floway_gateway_contracts::public_models::{PublicModel, PublicModelsResponse};
use floway_gateway_runtime::{ApiKeyCaller, DebugError, encoded_json_response, header_text, query_parameter};
use floway_json::string::is_js_whitespace;
use floway_json::{Json, json};
use floway_pricing::{BillingMetric, PriceVector, decimal_string_to_number, multiply_decimal_strings, rate};
use floway_upstream_shared::model::{self, Modality};
use http::request::Parts;
use http::{HeaderMap, StatusCode};

pub use gemini::serve_gemini_model_info;

use crate::codex::{CodexVersion, load_codex_catalog};
use crate::hosts::http::unrecorded;
use crate::pipelines::common::response::json_response;
use crate::pipelines::common::services::Environment;

fn supports_text_chat(model: &PublicModel) -> bool {
    model::supports_text_chat(model.kind, model.endpoints, model.generation.as_ref())
}

/// What a model reads that an agent without audio may send: at least text if
/// nothing is known.
fn input_without_audio(model: &PublicModel) -> Vec<Json> {
    let modalities = model
        .generation
        .as_ref()
        .and_then(|generation| generation.modalities.as_ref());
    let input = modalities.map_or(&[Modality::Text][..], |modalities| &modalities.input);
    let input = input.iter().filter(|modality| **modality != Modality::Audio);
    input.map(|modality| Json::from(modality.as_str())).collect()
}

/// `ratePerMillion`.
fn rate_per_million(rates: &PriceVector, metric: BillingMetric) -> Result<f64> {
    Ok(match rate(rates, metric) {
        Some(rate) => decimal_string_to_number(&multiply_decimal_strings(&rate, "1000000")?)?,
        None => 0.0,
    })
}

async fn answer_text(parts: &Parts, json: impl Into<Vec<u8>>) -> Result<Response> {
    encoded_json_response(&parts.headers, json.into(), StatusCode::OK, HeaderMap::new()).await
}

async fn answer_json(parts: &Parts, json: &Json) -> Result<Response> {
    answer_text(parts, json.stringify()?).await
}

/// Anthropic's own `/v1/models`, for the model picker of Claude Code. Two of
/// its mechanics decide the fields.
///
/// (1) Appending `[1m]` to a model id makes the CLI use the context window of
/// a million tokens, but in gateway mode the picker shows the suffix only if
/// the listed id has it. So every model that can gets it. When it calls the
/// model, the CLI strips the suffix and sends the header `anthropic-beta:
/// context-1m-2025-08-07` instead, which native Messages requests carry
/// whatever headers an upstream lets through.
///
/// (2) In this shape any picker for Anthropic can read the list.
/// `capabilities` may be null: Floway does not know every one the SDK
/// declares, and `{supported: false}` would be made up. `created_at` is the
/// epoch when the upstream does not say, which nobody takes for a release.
///
/// <https://code.claude.com/docs/en/llm-gateway-protocol#model-discovery>
/// <https://docs.claude.com/en/api/models-list>
/// <https://github.com/anthropics/anthropic-sdk-typescript/blob/main/src/resources/models.ts>
fn to_claude_code_catalog(response: &PublicModelsResponse) -> Json {
    let to_id = |model: &PublicModel| match model.limits.max_context_window_tokens {
        Some(most) if most >= 1_000_000.0 => format!("{}[1m]", model.id),
        _ => model.id.clone(),
    };
    let or_null = |value: Option<f64>| value.map_or(Json::Null, Json::from);
    let data = response.data.iter().map(|model| {
        json!({
            "id": to_id(model),
            "type": "model",
            "display_name": model.display_name.as_str(),
            "created_at": model.created_at.as_deref().unwrap_or("1970-01-01T00:00:00Z"),
            "max_input_tokens": or_null(model.limits.max_context_window_tokens),
            "max_tokens": or_null(model.limits.max_output_tokens),
            "capabilities": Json::Null,
        })
    });
    let id_of = |model: Option<&PublicModel>| model.map_or(Json::Null, |model| Json::from(to_id(model)));
    json!({
        "data": data.collect::<Vec<_>>(),
        "first_id": id_of(response.data.first()),
        "has_more": false,
        "last_id": id_of(response.data.last()),
    })
}

/// Model discovery says `claude-code/<version>`, calls say `claude-cli/*`.
fn is_claude_code(user_agent: &str) -> bool {
    user_agent.starts_with("claude-code/")
}

/// Both SDKs of TypeSafe read `{ models: [{ name, description, release_date }]
/// }`, all of them required and the date `YYYY-MM-DD`. A model without a date
/// gets the epoch, as in Claude Code's list.
/// <https://github.com/typesafe-ai/typesafe-sdk/blob/main/src/_schemas/models.py>
/// <https://github.com/typesafe-ai/typesafe-typescript/blob/main/src/types.ts>
fn to_typesafe_catalog(response: &PublicModelsResponse) -> Json {
    let models = response.data.iter().map(|model| {
        let created_at = model.created_at.as_deref().unwrap_or("1970-01-01");
        json!({
            "name": model.id.as_str(),
            "description": model.display_name.as_str(),
            "release_date": created_at.get(..10).unwrap_or(created_at),
        })
    });
    json!({ "models": models.collect::<Vec<_>>() })
}

fn is_typesafe(user_agent: &str) -> bool {
    user_agent.starts_with("typesafe-sdk/")
}

/// `isGeminiClient`. Gemini has the same REST surface under `v1beta` and `v1`.
/// Its SDKs write `google-genai-sdk/<version>` into both headers, and the
/// deprecated ones say `genai-js` or `genai-py/<version>`.
/// <https://github.com/googleapis/js-genai/blob/8892aeace095b90805890e0fd5cfa027d87bbc70/src/_api_client.ts#L18-L21>
/// <https://github.com/googleapis/js-genai/blob/8892aeace095b90805890e0fd5cfa027d87bbc70/src/_api_client.ts#L884-L894>
/// <https://github.com/googleapis/python-genai/blob/ccd5dd32b14b119f7d3a3254541add6db493222c/google/genai/_api_client.py#L145-L171>
/// <https://github.com/googleapis/go-genai/blob/9517de6ac48304ba9d0aa9914dbdc1373e7c0aae/api_client.go#L270-L323>
/// <https://github.com/google-gemini/deprecated-generative-ai-js/blob/22acc9cd0d75d677c70776e1542034f6a106677/src/requests/request.ts#L34-L73>
/// <https://github.com/google-gemini/deprecated-generative-ai-python/blob/7a7cc5474ddaa0255a4410e05361028a24400abd/google/generativeai/client.py#L34-L35>
pub fn is_gemini_client(headers: &HeaderMap) -> bool {
    let sdks = ["google-genai-sdk/", "genai-js/", "genai-py/"];
    let says = |header| {
        let text = header_text(headers, header).unwrap_or_default();
        text.split(is_js_whitespace)
            .any(|product| sdks.iter().any(|sdk| product.starts_with(sdk)))
    };
    says("user-agent") || says("x-goog-api-client")
}

fn refused(message: &str) -> Result<Response> {
    let error = json!({ "type": "invalid_request_error", "message": message });
    unrecorded(json_response(400, json!({ "error": error })))
}

/// Where Floway is, as its client called it.
fn called_base(parts: &Parts) -> Result<String> {
    let host = match parts.uri.authority() {
        Some(authority) => Cow::Borrowed(authority.as_str()),
        None => Cow::Owned(header_text(&parts.headers, "host").unwrap_or_else(|| "localhost".to_owned())),
    };
    let url = format!("http://{host}{}", parts.uri.path());
    let url = url::Url::parse(&url).with_context(|| format!("the request was made to an invalid host: {host}"))?;
    let path = url.path().strip_suffix("/models").unwrap_or(url.path());
    let path = path.strip_suffix("/v1").unwrap_or(path);
    Ok(url.origin().ascii_serialization() + path)
}

/// `serveModels`.
pub async fn serve_models(environment: Arc<Environment>, caller: ApiKeyCaller, parts: Parts) -> Result<Response> {
    if is_gemini_client(&parts.headers) {
        return gemini::serve_gemini_models(&environment, caller, &parts).await;
    }
    let user_agent = header_text(&parts.headers, "user-agent").unwrap_or_default();
    let is_pi = pi::is_pi_user_agent(&user_agent);
    let is_agent = is_pi || omp::is_omp_user_agent(&user_agent);
    let query = |name| query_parameter(&parts.uri, name).filter(|_| is_agent);
    // The operator knows where Floway is seen from outside. The host that a
    // reverse proxy names may only be known inside.
    let endpoint = match query("endpoint")
        .map(|endpoint| normalize_agent_setup_endpoint(&endpoint))
        .transpose()
    {
        Ok(endpoint) => endpoint,
        Err(error) => {
            let error = json!({ "message": error.to_string(), "type": "invalid_request_error" });
            return unrecorded(json_response(400, json!({ "error": error })));
        }
    };
    let provider = query("provider").unwrap_or_else(|| DEFAULT_AGENT_SETUP_PROVIDER.to_owned());
    if !is_agent_setup_provider(&provider) {
        return refused("Invalid provider identifier");
    }

    let list = async {
        if let Some(version) = CodexVersion::from_user_agent(&user_agent) {
            let catalog = load_codex_catalog(&environment, caller, version).await?;
            return answer_json(&parts, &catalog).await;
        }
        let load = move |repo: floway_gateway_repo::Ctx<'_>| {
            load_models(repo, &caller.user, caller.api_key.upstream_ids.as_deref())
        };
        let catalog = environment.repo.call(load).await?;
        if is_agent {
            let base = endpoint.map_or_else(|| called_base(&parts), Ok)?;
            let catalog = if is_pi {
                pi::to_pi_catalog(&catalog.data, &base, &provider)?
            } else {
                omp::to_omp_catalog(&catalog, &base, &provider)?
            };
            return answer_json(&parts, &catalog).await;
        }
        if is_typesafe(&user_agent) {
            return answer_json(&parts, &to_typesafe_catalog(&catalog)).await;
        }
        if is_claude_code(&user_agent) {
            return answer_json(&parts, &to_claude_code_catalog(&catalog)).await;
        }
        answer_text(&parts, serde_json::to_vec(&catalog)?).await
    };
    list.await.or_else(|error| load_error(&error, is_agent))
}

fn load_error(error: &Error, is_agent: bool) -> Result<Response> {
    let debug = DebugError::new(error);
    let error = if is_agent {
        json!({
            "type": "internal_error",
            "name": debug.name,
            "message": debug.message,
            "stack": debug.stack,
            "cause"?: debug.cause,
        })
    } else {
        json!({ "message": debug.message, "type": "api_error" })
    };
    unrecorded(json_response(502, json!({ "error": error })))
}
