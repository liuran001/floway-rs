//! OpenAI's audio transcription. Port of
//! `pipelines/audio/openai-audio-transcriptions`.

use std::sync::Arc;

use anyhow::{Error, Result, bail};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_contracts::usage_metrics::UsageQuantities;
use floway_gateway_dump::DumpAccumulator;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_pricing::{BillingMetric, parse_decimal_string};
use floway_protocols::common::media_type::MediaType;
use floway_protocols::common::{
    BufferedHttpBody, Frame, HttpMultipartPart, HttpRequestBody, OpenAIErrorExtra, PartValue, SseFrame, SseReadable,
    SseWritable, openai_error_payload_message,
};
use floway_protocols::openai_audio::{TranscriptionRequest, is_transcription_done_event};
use floway_upstream_runtime::ops::{FramedEvent, OpenAIAudioTranscriptions, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, StreamFailure};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelKind};

use super::common::openai_errors::{
    local_api_error, missing_model, openai_error_event, openai_sse_failure, openai_unsupported_upstream, refuse,
    wrap_api_error,
};
use super::common::sse::default_keep_alive;
use super::common::{
    Attempted, CandidateErrors, Ending, InboundRequest, InboundResponse, Measured, Metered, Services, SseEncoder,
    StreamMeter, dispatch, early_stream, encode_reply, resolve_candidates, run_failover, wrapping,
};

const SOURCE_API: &str = "/audio/transcriptions";

type TranscriptionReply = Reply<BufferedHttpBody, FramedEvent>;

fn seconds(value: Option<&Json>, label: &str) -> Result<UsageQuantities> {
    let number = value.and_then(Json::as_number);
    let Some(number) = number.filter(|number| number.as_finite().is_some_and(|seconds| seconds >= 0.0)) else {
        bail!("Audio transcription {label} must be a finite non-negative number");
    };
    let seconds = parse_decimal_string(&number.to_string(), "decimal")?;
    Ok(UsageQuantities::from([(BillingMetric::InputAudioSeconds, seconds)]))
}

fn tokens(usage: &Json) -> Result<UsageQuantities> {
    let count = |name: &str| match usage.get(name).and_then(Json::as_index) {
        Some(count) => Ok(count),
        None => bail!("Audio transcription token usage.{name} must be a non-negative safe integer"),
    };
    let (input, output, total) = (count("input_tokens")?, count("output_tokens")?, count("total_tokens")?);
    if total != input + output {
        bail!("Audio transcription token usage.total_tokens must equal input_tokens plus output_tokens");
    }
    let mut quantities = UsageQuantities::from([(BillingMetric::OutputTokens, output.to_string())]);
    let mut audio = None;
    if let Some(details) = usage.get("input_token_details") {
        if details.as_object().is_none() {
            bail!("Audio transcription token usage.input_token_details must be an object");
        }
        let part = |name: &str| match details.get(name).map(Json::as_index) {
            None => Ok(None),
            Some(Some(count)) => Ok(Some(count)),
            Some(None) => {
                bail!("Audio transcription token usage.input_token_details.{name} must be a non-negative safe integer")
            }
        };
        let text = part("text_tokens")?;
        audio = part("audio_tokens")?;
        if text.unwrap_or(0) + audio.unwrap_or(0) > input {
            bail!("Audio transcription token usage.input_token_details must not exceed input_tokens");
        }
    }
    let input = input - audio.unwrap_or(0);
    quantities.insert(BillingMetric::InputTokens, input.to_string());
    if let Some(audio) = audio {
        quantities.insert(BillingMetric::InputAudioTokens, audio.to_string());
    }
    Ok(quantities)
}

/// `openaiAudioTranscriptionUsageMeasurement`. `usage` tells its kinds apart by
/// `type`. Models billed by tokens may split their input into text and audio;
/// without that split all of it is plain input. Others state seconds, as
/// Whisper's verbose JSON does in a top-level `duration`. Of an unknown kind
/// only the request is recorded.
/// <https://github.com/openai/openai-openapi/blob/db3e53198a66732cfe161339ea63bf36fc0137ad/openapi.yaml#L36378-L36562>
fn read(body: &Json) -> Result<UsageQuantities> {
    let Some(usage) = body.get("usage") else {
        return match body.get("duration") {
            None => Ok(UsageQuantities::new()),
            duration => seconds(duration, "duration"),
        };
    };
    if usage.as_object().is_none() {
        bail!("Audio transcription usage must be an object");
    }
    match usage.get("type").and_then(Json::as_str) {
        Some("duration") => seconds(usage.get("seconds"), "duration usage.seconds"),
        Some("tokens") => tokens(usage),
        _ => Ok(UsageQuantities::new()),
    }
}

/// `measureOpenAIAudioTranscriptionUsage`.
fn measure(body: &Json) -> Measured {
    let quantities = read(body).unwrap_or_else(|error| {
        tracing::warn!(
            "audio-transcription: invalid usage in 2xx upstream response for {SOURCE_API}; usage row will be \
             request-only: {error:#}"
        );
        UsageQuantities::new()
    });
    Measured {
        quantities,
        service_tier: None,
    }
}

#[derive(Default)]
struct Meter {
    done: Option<Measured>,
}

fn is_error(event: &FramedEvent) -> bool {
    openai_error_payload_message(&event.event).is_some()
}

impl StreamMeter<FramedEvent> for Meter {
    fn is_error(&self, event: &FramedEvent) -> bool {
        is_error(event)
    }

    fn observe(&mut self, event: &FramedEvent) -> Result<()> {
        if is_transcription_done_event(&event.event) {
            self.done = Some(measure(&event.event));
        }
        Ok(())
    }

    fn finish(&mut self, ending: Ending) -> Result<Vec<Measured>> {
        let ended = matches!(ending, Ending::Completed | Ending::Failed);
        let measured = self.done.take().or_else(|| ended.then(Measured::default));
        Ok(measured.into_iter().collect())
    }
}

fn unsupported_model(model: &str) -> OperationError {
    let message = format!("Model {model} does not support the {SOURCE_API} endpoint.");
    local_api_error(400, &message, OpenAIErrorExtra::default())
}

async fn ask(
    services: &Services,
    headers: &Arc<HttpHeaders>,
    candidate: GatewayModelCandidate,
    request: TranscriptionRequest,
) -> OperationResult<TranscriptionReply> {
    let exchange =
        dispatch::<OpenAIAudioTranscriptions>(services, &candidate, headers, request, openai_unsupported_upstream)
            .await;
    let content_type = match &exchange.outcome {
        Ok(ok) => ok.head.content_type(),
        Err(_) => None,
    };
    let is_json = content_type
        .and_then(MediaType::parse)
        .is_some_and(|media| media.is_json());
    let measure = |body: &BufferedHttpBody| {
        Ok(vec![match body {
            BufferedHttpBody::Json(body) if is_json => measure(body),
            _ => {
                if is_json {
                    tracing::warn!(
                        "audio-transcription: failed to parse 2xx upstream body for {SOURCE_API}; usage row will be \
                         request-only"
                    );
                }
                Measured::default()
            }
        }])
    };
    Metered::new(services, &candidate, PerformanceOperation::AudioTranscription)
        .counting_lost_bodies()
        .reply(exchange, measure, Meter::default)
}

async fn respond(
    services: Services,
    headers: Arc<HttpHeaders>,
    model: String,
    request: TranscriptionRequest,
) -> OperationResult<TranscriptionReply> {
    let candidates = resolve_candidates(
        &services,
        model,
        ModelKind::Transcription,
        |candidate| candidate.model.endpoints.has(ModelEndpoint::OpenaiAudioTranscriptions),
        CandidateErrors {
            missing: &missing_model,
            unsupported: &unsupported_model,
        },
    )
    .await?;
    let attempt = |candidate| {
        let (services, headers, request) = (&services, &headers, request.clone());
        async move { Attempted::from(ask(services, headers, candidate, request).await) }
    };
    run_failover(&services, candidates, attempt).await
}

struct Encoder(Option<Arc<DumpAccumulator>>);

impl SseEncoder<FramedEvent> for Encoder {
    fn event(&mut self, event: FramedEvent, out: &mut Vec<SseWritable>) -> Result<()> {
        if let Some(dump) = &self.0 {
            let is_error = is_error(&event);
            dump.frame(&Frame::Event(event.event));
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        out.push(match event.frame {
            SseReadable::Event(frame) => SseWritable::Event(frame),
            SseReadable::Raw(text) => SseWritable::Raw(text),
        });
        Ok(())
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        out.push(openai_sse_failure(error, self.0.as_deref()));
    }
}

fn to_event(error: OperationError) -> Result<FramedEvent, StreamFailure> {
    let event = openai_error_event(error)?;
    let data = event.stringify().expect("an error holds no spilled text");
    Ok(FramedEvent {
        frame: SseReadable::Event(SseFrame::new(data)),
        event,
    })
}

/// `parseOpenAIAudioTranscriptionsHttpStage`: the model and the form.
fn parse(headers: &HttpHeaders, body: HttpRequestBody) -> Result<(String, Vec<HttpMultipartPart>), &'static str> {
    let content_type = headers.get("content-type").and_then(MediaType::parse);
    if !content_type.is_some_and(|media| media.is_multipart_form_data()) {
        return Err("use multipart/form-data");
    }
    let HttpRequestBody::Multipart(parts) = body else {
        return Err("be valid multipart/form-data");
    };
    let model = match parts.iter().find(|part| part.name == "model").map(|part| &part.value) {
        Some(PartValue::Text(model)) if !model.is_empty() => model.clone(),
        _ => return Err("include a model field"),
    };
    let mut files = parts.iter().filter(|part| part.name == "file").peekable();
    if files.peek().is_none() || files.any(|part| matches!(part.value, PartValue::Text(_))) {
        return Err("include a file upload");
    }
    Ok((model, parts))
}

/// `openaiAudioTranscriptionsRoute`.
pub async fn openai_audio_transcriptions(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let InboundRequest { headers, body, .. } = request;
    let (model, parts) = match parse(&headers, body) {
        Ok(parsed) => parsed,
        Err(what) => {
            let message = format!("OpenAI Audio Transcriptions request body must {what}.");
            return Ok(refuse(&services, &message));
        }
    };
    let asks_for_stream = |part: &HttpMultipartPart| {
        part.name == "stream" && matches!(&part.value, PartValue::Text(text) if text == "true")
    };
    let streams = parts.iter().any(asks_for_stream);
    let entries = parts.into_iter().map(|part| (part.name, part.value)).collect();
    let response = Box::pin(respond(
        services.clone(),
        headers,
        model,
        TranscriptionRequest { entries },
    ));
    let mut reply = early_stream(&services, "openaiAudioTranscriptions", streams, response, to_event).await;
    if let Ok(ok) = &mut reply.response
        && matches!(ok.body, Reply::Stream(_))
    {
        ok.head.status = 200;
    }
    let encoder = || Encoder(services.dump.clone());
    encode_reply(
        reply,
        services.dump.as_ref(),
        default_keep_alive(),
        encoder,
        wrapping(wrap_api_error),
    )
}
