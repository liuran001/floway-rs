//! Transcriptions by `/run/{model}`, which takes the audio itself as its body
//! rather than a form. Port of `pipelines/stages/resolve-audio-file.ts` and
//! `transform-audio-response.ts`.
//!
//! Of this server only: what Whisper large v3 turbo and Nova have of their own,
//! and how long the audio is, by which Workers AI charges.

use anyhow::{Context as _, Result, ensure};
use bytes::Bytes;
use floway_json::string::trim;
use floway_json::{Json, Unspiller, decode_forgiving_base64, encode_base64, json, json_object};
use floway_protocols::common::{BufferedHttpBody, FileContent, HttpRequestBody, PartValue, UploadedFile};
use floway_upstream_runtime::OutboundHttpRequest;
use floway_upstream_runtime::ops::{FramedEvent, OpenAIAudioTranscriptions, OperationOk, Reply, UpstreamCall};
use floway_upstream_runtime::send::Exchange;

use super::run::{ask, parsed, run_model_path};

type TranscriptionCall = UpstreamCall<OpenAIAudioTranscriptions>;

/// Whether a model takes JSON with the audio in base64, and with it what the
/// client says of the audio.
/// <https://developers.cloudflare.com/workers-ai/models/whisper-large-v3-turbo/>
fn takes_json(model: &str) -> bool {
    model.ends_with("/whisper-large-v3-turbo")
}

fn json_body(call: &TranscriptionCall, file: &UploadedFile) -> HttpRequestBody {
    let stated = |name: &str| {
        let mut entries = call.request.entries.iter();
        entries.find_map(|(entry, value)| match value {
            PartValue::Text(text) if entry == name && !text.is_empty() => Some(text.as_str()),
            _ => None,
        })
    };
    let audio: Json = match &file.content {
        FileContent::Bytes(bytes) => encode_base64(bytes).into(),
        FileContent::LazyBase64 { text, .. } => text.clone().into(),
    };
    let body = json_object! {
        "audio": audio,
        "language"?: stated("language"),
        "initial_prompt"?: stated("prompt"),
    };
    HttpRequestBody::Json(body.into())
}

fn build(call: &TranscriptionCall) -> Result<OutboundHttpRequest> {
    let file = call.request.entries.iter().find_map(|(name, value)| match value {
        PartValue::File(file) if name == "file" => Some(file),
        _ => None,
    });
    let file = file.context("Cloudflare audio transcription requires a multipart `file` upload")?;
    let model = &call.model.upstream_model_id;
    if takes_json(model) {
        let body = json_body(call, file);
        return Ok(super::json_request(&call.upstream, &run_model_path(model)?, body)?);
    }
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
    let path = run_model_path(model)?;
    let body = HttpRequestBody::Bytes {
        bytes,
        media_type: Some(media_type.to_owned()),
    };
    Ok(super::request(&call.upstream, &path, media_type, body)?)
}

/// The text Nova heard, of the first channel.
/// <https://developers.cloudflare.com/workers-ai/models/nova-3/>
fn nova_transcript(result: &Json) -> Option<&Json> {
    let channel = result.get("results")?.get("channels")?.as_array()?.first()?;
    let alternative = channel.get("alternatives")?.as_array()?.first()?;
    alternative.get("transcript")
}

/// `cloudflareTranscriptionText` and `cloudflareTransformAudioResponseStage`:
/// `{ result: { text }, success, … }` as OpenAI's `{ text }`.
fn transcription(body: &BufferedHttpBody) -> Option<Json> {
    let answer = parsed(body)?;
    let result = answer.get("result")?;
    let text = result.get("text").or_else(|| nova_transcript(result))?;
    let duration = result.get("transcription_info").and_then(|info| info.get("duration"));
    let duration = duration.filter(|duration| duration.as_f64().is_some_and(|seconds| seconds >= 0.0));
    matches!(text, Json::Text(_)).then(|| {
        json_object! {
            "text": text,
            "usage"?: duration.map(|seconds| json!({ "type": "duration", "seconds": seconds })),
        }
        .into()
    })
}

type Transcription = Reply<BufferedHttpBody, FramedEvent>;

pub async fn serve(call: &TranscriptionCall) -> Exchange<OperationOk<Transcription>> {
    ask(call, build(call), transcription).await
}
