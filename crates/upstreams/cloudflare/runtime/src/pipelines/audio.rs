//! Transcriptions by `/run/{model}`, which takes the audio itself as its body
//! rather than a form. Port of `pipelines/stages/resolve-audio-file.ts` and
//! `transform-audio-response.ts`.

use anyhow::{Context as _, Result, bail, ensure};
use bytes::Bytes;
use floway_json::string::{encode_uri_component, trim};
use floway_json::{Json, Unspiller, decode_forgiving_base64, json};
use floway_protocols::common::{BufferedHttpBody, FileContent, HttpRequestBody, PartValue};
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::compose::send_built;
use floway_upstream_runtime::ops::{FramedEvent, OpenAIAudioTranscriptions, OperationOk, Reply, UpstreamCall};
use floway_upstream_runtime::send::Exchange;

/// `cloudflareRunModelPath`. Ids are paths, such as `@cf/openai/whisper`: with
/// their slashes encoded, Workers AI answers 400 (code 7000, "No route for that
/// URI").
fn run_model_path(model: &str) -> Result<String> {
    let segments: Vec<_> = model.split('/').filter(|segment| !segment.is_empty()).collect();
    if segments.is_empty() || segments.iter().any(|segment| matches!(*segment, "." | "..")) {
        bail!("Invalid Cloudflare Workers AI model id: {model}");
    }
    let encoded = segments
        .iter()
        .map(|segment| format!("/{}", encode_uri_component(segment).replace("%40", "@")));
    Ok(format!("/run{}", encoded.collect::<String>()))
}

fn build(call: &UpstreamCall<OpenAIAudioTranscriptions>) -> Result<OutboundHttpRequest> {
    let file = call.request.entries.iter().find_map(|(name, value)| match value {
        PartValue::File(file) if name == "file" => Some(file),
        _ => None,
    });
    let file = file.context("Cloudflare audio transcription requires a multipart `file` upload")?;
    let bytes = match &file.content {
        FileContent::Bytes(bytes) => bytes.clone(),
        FileContent::LazyBase64 { text, byte_length } => {
            let base64 = Unspiller::new(&call.services.files).text(text)?;
            let bytes = decode_forgiving_base64(&base64).context("The audio upload is not valid base64")?;
            let length = bytes.len();
            ensure!(
                length as u64 == *byte_length,
                "Lazy Cloudflare audio upload length mismatch: expected {byte_length}, got {length}"
            );
            Bytes::from(bytes)
        }
    };
    let media_type = match trim(&file.media_type) {
        "" => "application/octet-stream",
        _ => &file.media_type,
    };
    let path = run_model_path(&call.model.upstream_model_id)?;
    let body = HttpRequestBody::Bytes {
        bytes,
        media_type: Some(media_type.to_owned()),
    };
    Ok(super::request(&call.upstream, &path, media_type, body)?)
}

/// `cloudflareTranscriptionText`.
fn transcription_text(body: &BufferedHttpBody) -> Option<Json> {
    let parsed;
    let answer = match body {
        BufferedHttpBody::Json(value) => value,
        BufferedHttpBody::Text(text) => {
            parsed = floway_json::parse(text).ok()?;
            &parsed
        }
        BufferedHttpBody::Bytes(_) | BufferedHttpBody::None => return None,
    };
    let text = answer.get("result")?.get("text")?;
    matches!(text, Json::Text(_)).then(|| text.clone())
}

type Transcription = Reply<BufferedHttpBody, FramedEvent>;

/// `cloudflareTransformAudioResponseStage`: `{ result: { text }, success, … }`
/// as OpenAI's `{ text }`.
fn unwrap_transcription(answer: OperationOk<Transcription>) -> OperationOk<Transcription> {
    let OperationOk { mut head, mut body } = answer;
    if let Reply::Body(body) = &mut body
        && let Some(text) = transcription_text(body)
    {
        head.headers.set("content-type", "application/json");
        *body = BufferedHttpBody::Json(json!({ "text": text }));
    }
    OperationOk { head, body }
}

pub async fn serve(call: &UpstreamCall<OpenAIAudioTranscriptions>) -> Exchange<OperationOk<Transcription>> {
    let answer = send_built(call, &call.request, build(call)).await;
    Exchange {
        outcome: answer.outcome.map(unwrap_transcription),
        dial_started_at: answer.dial_started_at,
    }
}
