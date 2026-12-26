//! Asks one upstream for one model, to see whether it answers: a small request
//! on the way that those of clients take. It is no client's, so it is neither
//! logged nor counted in the usage. The TypeScript implementation does not
//! have this.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Error;
use bytes::Bytes;
use floway_gateway_catalog::{GatewayModelCandidate, TrialKind};
use floway_gateway_contracts::client_settings::{ClientSettingsOverrides, EarlyStreamResponseOverride};
use floway_gateway_repo::api_keys::ApiKey;
use floway_gateway_repo::server_secret::generate_server_secret;
use floway_gateway_repo::settings::EffectiveClientSettingsLayers;
use floway_gateway_repo::users::User;
use floway_gateway_runtime::ApiKeyCaller;
use floway_http::HttpHeaders;
use floway_json::string;
use floway_protocols::common::{FileContent, HttpMultipartPart, HttpRequestBody, PartValue, UploadedFile};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::openai_chat_completions::is_error_event;
use floway_protocols::rerank::RerankProtocol;
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};

use crate::pipelines::audio::openai_audio_transcriptions;
use crate::pipelines::chat::first_output::is_openai_chat_completions_output;
use crate::pipelines::chat::openai_chat_completions::openai_chat_completions;
use crate::pipelines::common::response::{ByteStream, InboundBody, body_bytes};
use crate::pipelines::common::{Environment, InboundRequest, InboundResponse, Services};
use crate::pipelines::completions::openai_completions;
use crate::pipelines::decision::decision;
use crate::pipelines::embeddings::openai_embeddings;
use crate::pipelines::image::openai_images_generations;
use crate::pipelines::rerank::rerank;

/// How a model did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Trial {
    pub ok: bool,
    /// Of the response, where there was one.
    pub status: Option<u16>,
    /// Until the first output of a chat, and all of any other response.
    pub duration_ms: u64,
    pub error: Option<String>,
}

const TIME_LIMIT: Duration = Duration::from_secs(60);
const IMAGE_TIME_LIMIT: Duration = Duration::from_secs(180);

/// What is shown of an error. Some upstreams answer with whole pages.
const MAX_ERROR_CHARS: usize = 2000;

/// Half a second of silence: 16-bit mono PCM at 16 kHz.
fn silence() -> Bytes {
    const RATE: u32 = 16_000;
    const BYTES: usize = 16_000;
    let mut wav = Vec::with_capacity(44 + BYTES);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + BYTES as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(BYTES as u32).to_le_bytes());
    wav.resize(44 + BYTES, 0);
    wav.into()
}

fn body(kind: TrialKind, model: &str) -> HttpRequestBody {
    let body = match kind {
        // No limit on the output: providers disagree on its name and its
        // least value. The first output ends the trial.
        TrialKind::Chat => json!({
            "model": model,
            "messages": [{ "role": "user", "content": "Reply with OK." }],
            "stream": true,
        }),
        TrialKind::Completion => json!({ "model": model, "prompt": "1 2 3", "max_tokens": 1 }),
        TrialKind::Image => json!({ "model": model, "prompt": "A black dot on a white background", "n": 1 }),
        TrialKind::Embedding => json!({ "model": model, "input": "OK" }),
        TrialKind::Rerank => json!({ "model": model, "query": "fruit", "documents": ["apple", "car"] }),
        TrialKind::Decision => json!({
            "model": model,
            "input": [{ "role": "user", "content": "Hello." }],
            "questions": [{ "name": "greeting", "type": "predicate", "instructions": "The message is a greeting." }],
        }),
        TrialKind::Transcription => {
            let part = |name: &str, value| HttpMultipartPart {
                name: name.to_owned(),
                value,
                content_type: None,
            };
            let file = UploadedFile {
                name: "silence.wav".to_owned(),
                media_type: "audio/wav".to_owned(),
                content: FileContent::Bytes(silence()),
            };
            return HttpRequestBody::Multipart(vec![
                part("model", PartValue::Text(model.to_owned())),
                part("file", PartValue::File(file)),
            ]);
        }
    };
    HttpRequestBody::Json(floway_json::parse(&body.to_string()).expect("JSON"))
}

async fn ask(kind: TrialKind, services: Services, request: InboundRequest) -> Result<InboundResponse, Error> {
    match kind {
        TrialKind::Chat => openai_chat_completions(services, request).await,
        TrialKind::Completion => openai_completions(services, request).await,
        TrialKind::Image => openai_images_generations(services, request).await,
        TrialKind::Embedding => openai_embeddings(services, request).await,
        TrialKind::Rerank => rerank(RerankProtocol::CohereV2, services, request).await,
        TrialKind::Transcription => openai_audio_transcriptions(services, request).await,
        TrialKind::Decision => decision(DecisionProtocol::OpenAIDecisions, services, request).await,
    }
}

/// Whether an answer holds output, where the pipelines pass it on unread. Some
/// upstreams answer an error with a status of success.
fn has_output(kind: TrialKind, body: &[u8]) -> bool {
    let field = match kind {
        TrialKind::Completion => "choices",
        TrialKind::Image | TrialKind::Embedding => "data",
        TrialKind::Transcription => "text",
        TrialKind::Chat | TrialKind::Rerank | TrialKind::Decision => return true,
    };
    let answer: Value = serde_json::from_slice(body).unwrap_or_default();
    match &answer[field] {
        Value::Array(output) => !output.is_empty(),
        // The text of silence is empty.
        output => output.is_string(),
    }
}

/// What an error says, in any of the shapes the routes give it.
fn error_text(body: &[u8]) -> Option<String> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let stated = parsed.as_ref().and_then(|body| {
        let error = body.get("error");
        let message = error.and_then(|error| error.get("message")).or(error);
        message.or_else(|| body.get("message"))?.as_str()
    });
    let text = stated.map_or_else(|| String::from_utf8_lossy(body).into_owned(), str::to_owned);
    let text = string::trim(&text);
    (!text.is_empty()).then(|| text.chars().take(MAX_ERROR_CHARS).collect())
}

/// An error and its causes, those that repeat it left out.
fn chain_text(error: &Error) -> String {
    let mut texts: Vec<String> = error.chain().map(ToString::to_string).collect();
    texts.dedup();
    texts.join(": ")
}

/// Reads a chat up to its first output.
async fn first_output(mut events: ByteStream) -> Result<(), String> {
    let mut unread = Vec::new();
    while let Some(chunk) = events.next().await {
        unread.extend_from_slice(&chunk.map_err(|error| chain_text(&error))?);
        while let Some(end) = unread.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = unread.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.strip_prefix("data:").map(string::trim) else {
                continue;
            };
            let Ok(event) = floway_json::parse(data) else { continue };
            if is_error_event(&event) {
                return Err(error_text(data.as_bytes()).unwrap_or_default());
            }
            if is_openai_chat_completions_output(&event) {
                return Ok(());
            }
        }
    }
    Err("The response ended without any output.".to_owned())
}

/// The status and what went wrong.
async fn judge(kind: TrialKind, answer: Result<InboundResponse, Error>) -> (Option<u16>, Result<(), String>) {
    let InboundResponse { head, body } = match answer {
        Ok(answer) => answer,
        Err(error) => return (None, Err(chain_text(&error))),
    };
    let outcome = match body {
        InboundBody::Events(events) => first_output(events).await,
        InboundBody::Buffered(body) => {
            let body = body_bytes(body);
            if !head.is_success() {
                Err(error_text(&body).unwrap_or_else(|| format!("The upstream returned HTTP {}.", head.status)))
            } else if has_output(kind, &body) {
                Ok(())
            } else {
                let text = error_text(&body).unwrap_or_default();
                Err(format!("The response has no output: {text}"))
            }
        }
    };
    (Some(head.status), outcome)
}

/// Asks the upstream of `candidate` for its model on behalf of `user`, whether
/// or not it is enabled and the user may use it.
pub async fn try_model(
    environment: Arc<Environment>,
    user: Arc<User>,
    kind: TrialKind,
    candidate: GatewayModelCandidate,
) -> anyhow::Result<Trial> {
    let made = environment
        .repo
        .call(|repo| Ok((generate_server_secret(&repo), repo.now_iso())));
    let (server_secret, created_at) = made.await?;
    let api_key = ApiKey {
        id: "trial".to_owned(),
        user_id: user.id,
        name: "trial".to_owned(),
        key: String::new(),
        server_secret,
        created_at,
        last_used_at: None,
        enabled: true,
        upstream_ids: None,
        deleted_at: None,
        dump_retention_seconds: None,
    };
    let settings = EffectiveClientSettingsLayers {
        // A promised stream would hide the status of a slow failure.
        key: ClientSettingsOverrides {
            early_stream_response: Some(EarlyStreamResponseOverride::All(false)),
            ..ClientSettingsOverrides::default()
        },
        ..EffectiveClientSettingsLayers::default()
    };
    let caller = ApiKeyCaller {
        user,
        api_key: Arc::new(api_key),
        client_settings: Arc::new(settings.resolve()),
    };
    let body = body(kind, &candidate.model.id);
    let content_type = match body {
        HttpRequestBody::Multipart(_) => "multipart/form-data",
        _ => "application/json",
    };
    let request = InboundRequest {
        uri: http::Uri::from_static("/"),
        headers: Arc::new(HttpHeaders::from_iter([("content-type", content_type)])),
        body,
    };
    let services = Services::for_trial(environment, caller, candidate)?;
    let limit = match kind {
        TrialKind::Image => IMAGE_TIME_LIMIT,
        _ => TIME_LIMIT,
    };
    let begun = Instant::now();
    let judged = async { judge(kind, ask(kind, services, request).await).await };
    let (status, outcome) = tokio::time::timeout(limit, judged)
        .await
        .unwrap_or_else(|_| (None, Err(format!("No answer within {} seconds.", limit.as_secs()))));
    Ok(Trial {
        ok: outcome.is_ok(),
        status,
        duration_ms: begun.elapsed().as_millis() as u64,
        error: outcome.err(),
    })
}
