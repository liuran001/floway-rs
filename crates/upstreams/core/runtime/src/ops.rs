//! The operations upstreams offer. Port of
//! `upstreams/core/runtime/src/pipeline/ops.ts` and the
//! `decode-protocol-response` stage.

use std::pin::Pin;
use std::sync::Arc;

use async_stream::stream;
use floway_http::{BoxError, BoxFuture, HttpHeaders};
use floway_json::Json;
use floway_protocols::anthropic_messages::{self, MessagesDecoder};
use floway_protocols::common::{
    BufferedHttpBody, Decoded, SseReadable, StreamDecoder, decode_openai_error, split_inclusive_input_tokens,
};
use floway_protocols::gemini_generate_content::{self, GenerateContentDecoder};
use floway_protocols::openai_audio::{TranscriptionRequest, TranscriptionsDecoder};
use floway_protocols::openai_chat_completions::ChatCompletionsDecoder;
use floway_protocols::openai_completions::CompletionsDecoder;
use floway_protocols::openai_images::{ImagesDecoder, ImagesEditsRequest};
use floway_protocols::openai_responses::{self, ResponsesDecoder, compaction_to_events};
use floway_translate::decision::{DecisionRequest, DecisionResponse, parse_decision_response};
use floway_translate::rerank::{RerankRequest, RerankResponse, parse_rerank_response};
use floway_upstream_shared::model::UpstreamModel;
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::{Stream, StreamExt};

use crate::body::{body_snippet, decode_json_object};
use crate::error::{OperationError, StreamFailure};
use crate::http::{ResponseHead, UpstreamContractError};
use crate::send::{Exchange, FramedBody, FramedResponse, SseStream};
use crate::services::UpstreamServices;

pub type EventStream<T = Json> = Pin<Box<dyn Stream<Item = Result<T, StreamFailure>> + Send>>;

/// An event of a stream that clients get as it came.
#[derive(Debug, Clone, PartialEq)]
pub struct FramedEvent {
    pub frame: SseReadable,
    pub event: Json,
}

/// What operations answer whose requests choose whether to stream.
pub enum Reply<T, S = Json> {
    Stream(EventStream<S>),
    Body(T),
}

#[derive(Debug)]
pub struct OperationOk<T> {
    pub head: ResponseHead,
    pub body: T,
}

pub type OperationResult<T> = Result<OperationOk<T>, OperationError>;

/// `UpstreamPipelineRequest`: a call as an upstream gets it.
pub struct UpstreamCall<Op: ProtocolOp> {
    pub upstream: Arc<UpstreamSnapshot>,
    pub model: Arc<UpstreamModel>,
    /// The client's headers.
    pub headers: Arc<HttpHeaders>,
    pub request: Op::Request,
    pub services: UpstreamServices,
}

pub type Handler<Op> = Arc<
    dyn Fn(UpstreamCall<Op>) -> BoxFuture<'static, Exchange<OperationOk<<Op as ProtocolOp>::Response>>> + Send + Sync,
>;

/// One of `PROTOCOL_OPS`.
pub trait ProtocolOp: Sized + 'static {
    /// As error messages name it.
    const NAME: &'static str;
    type Request: Clone + Send + Sync + 'static;
    type Response: Send + 'static;

    fn handler(pipelines: &UpstreamPipelines) -> Option<&Handler<Self>>;

    /// The body of an error response, if it is one of the operation's own.
    fn decode_error(body: &BufferedHttpBody) -> Option<&Json>;

    /// Decodes a successful response.
    fn decode(
        request: &Self::Request,
        model: &UpstreamModel,
        response: FramedResponse,
    ) -> Result<Self::Response, OperationError>;
}

/// `decodeProtocolErrorBody`.
pub fn decode_error_body<Op: ProtocolOp>(head: ResponseHead, body: BufferedHttpBody) -> OperationError {
    match Op::decode_error(&body) {
        Some(error) => OperationError::Protocol {
            error: error.clone(),
            head,
        },
        None => OperationError::Raw { head, body },
    }
}

/// `createDecodeProtocolResponseStage`.
pub fn decode_response<Op: ProtocolOp>(
    request: &Op::Request,
    model: &UpstreamModel,
    response: FramedResponse,
) -> OperationResult<Op::Response> {
    let response = successful::<Op>(response)?;
    let head = response.head.clone();
    let body = Op::decode(request, model, response)?;
    Ok(OperationOk { head, body })
}

fn successful<Op: ProtocolOp>(response: FramedResponse) -> Result<FramedResponse, OperationError> {
    match response {
        FramedResponse {
            head,
            body: FramedBody::Buffered(body),
        } if !head.is_success() => Err(decode_error_body::<Op>(head, body)),
        response => Ok(response),
    }
}

/// Decodes `frames` until the protocol or the upstream ends them.
pub fn decode_stream<D, T>(
    mut frames: SseStream,
    mut decoder: D,
    item: impl Fn(&SseReadable, Json) -> T + Send + 'static,
) -> EventStream<T>
where
    D: StreamDecoder + Send + 'static,
    T: Send + 'static,
{
    Box::pin(stream! {
        loop {
            let frame = match frames.next().await {
                Some(Ok(frame)) => frame,
                Some(Err(failure)) => {
                    yield Err(failure);
                    return;
                }
                None => {
                    if let Err(error) = decoder.finish() {
                        yield Err(error.into());
                    }
                    return;
                }
            };
            match decoder.frame(&frame) {
                Ok(Decoded::Skip) => {}
                Ok(Decoded::Event(event)) => yield Ok(item(&frame, event)),
                Ok(Decoded::Last(event)) => {
                    frames.finish();
                    yield Ok(item(&frame, event));
                    return;
                }
                Ok(Decoded::Rest(events)) => {
                    frames.finish();
                    for event in events {
                        yield Ok(item(&frame, event));
                    }
                    return;
                }
                Ok(Decoded::End) => {
                    frames.finish();
                    return;
                }
                Err(error) => {
                    yield Err(error.into());
                    return;
                }
            }
        }
    })
}

fn contract_error(message: String, head: &ResponseHead, snippet: String) -> OperationError {
    OperationError::after_head(head, UpstreamContractError::new(message, head, snippet))
}

fn unexpected_event_stream(what: &str, head: &ResponseHead) -> OperationError {
    let message = format!("Upstream returned {} text/event-stream for {what}", head.status);
    contract_error(message, head, "<event-stream>".into())
}

/// Why a response that had to be an event stream is none.
fn not_an_event_stream<Op: ProtocolOp>(head: &ResponseHead, body: &BufferedHttpBody) -> OperationError {
    let snippet = body_snippet(body);
    let message = format!(
        "Upstream returned {} with content-type \"{}\" instead of text/event-stream for streaming operation \"{}\". Body: {snippet}",
        head.status,
        head.content_type().unwrap_or("unknown"),
        Op::NAME,
    );
    contract_error(message, head, snippet)
}

/// Refuses an event stream that came without a body.
fn check_event_stream(head: &ResponseHead, body: &BufferedHttpBody) -> Result<(), OperationError> {
    use floway_protocols::common::media_type::MediaType;
    let announced = head
        .content_type()
        .and_then(MediaType::parse)
        .is_some_and(|media| media.is_event_stream());
    if announced && matches!(body, BufferedHttpBody::None) {
        let message = format!("Upstream returned {} text/event-stream with empty body", head.status);
        return Err(contract_error(message, head, "<empty>".into()));
    }
    Ok(())
}

fn streamed<Op: ProtocolOp>(response: FramedResponse) -> Result<SseStream, OperationError> {
    match response.body {
        FramedBody::Sse(frames) => Ok(frames),
        FramedBody::Buffered(body) => {
            check_event_stream(&response.head, &body)?;
            Err(not_an_event_stream::<Op>(&response.head, &body))
        }
    }
}

fn buffered<Op: ProtocolOp>(response: FramedResponse) -> Result<(ResponseHead, BufferedHttpBody), OperationError> {
    match response.body {
        FramedBody::Buffered(body) => Ok((response.head, body)),
        FramedBody::Sse(_) => Err(unexpected_event_stream(
            &format!("scalar operation \"{}\"", Op::NAME),
            &response.head,
        )),
    }
}

fn json_object(head: &ResponseHead, body: &BufferedHttpBody) -> Result<Json, OperationError> {
    decode_json_object(body, head).map_err(|error| OperationError::after_head(head, error))
}

fn just_event(_: &SseReadable, event: Json) -> Json {
    event
}

fn with_frame(frame: &SseReadable, event: Json) -> FramedEvent {
    FramedEvent {
        frame: frame.clone(),
        event,
    }
}

/// `openaiResponses` calls ask for a response or for a compacted history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponsesAction {
    Generate,
    Compact,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResponsesRequest {
    pub payload: Json,
    pub action: ResponsesAction,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MessagesRequest {
    pub payload: Json,
    pub anthropic_beta: Vec<String>,
}

/// The body of a successful compaction, for upstreams that answer one in
/// their own way.
pub fn compaction_body(response: FramedResponse) -> Result<(ResponseHead, BufferedHttpBody), OperationError> {
    let response = successful::<OpenAIResponses>(response)?;
    match response.body {
        FramedBody::Buffered(body) => Ok((response.head, body)),
        FramedBody::Sse(_) => Err(unexpected_event_stream("OpenAI Responses compaction", &response.head)),
    }
}

/// A compaction as the events of a stream that brings it.
pub fn compaction_stream(head: &ResponseHead, compaction: &Json) -> Result<EventStream, OperationError> {
    if compaction.get("output").and_then(Json::as_array).is_none() {
        let snippet = body_snippet(&BufferedHttpBody::Json(compaction.clone()));
        let message = format!(
            "Upstream returned an OpenAI Responses compaction without output ({}): {snippet}",
            head.status
        );
        return Err(contract_error(message, head, snippet));
    }
    Ok(Box::pin(futures_util::stream::iter(
        compaction_to_events(compaction).into_iter().map(Ok),
    )))
}

macro_rules! operations {
    ($($op:ident, $field:ident, $name:literal, $request:ty => $response:ty,
       $decode_error:expr, |$payload:pat_param, $model:pat_param, $incoming:ident| $decode:expr;)*) => {
        /// `UpstreamPipelineMap`: the operations an upstream offers.
        #[derive(Clone, Default)]
        pub struct UpstreamPipelines {
            $(pub $field: Option<Handler<$op>>,)*
        }

        $(
            #[derive(Debug, Clone, Copy)]
            pub struct $op;

            impl ProtocolOp for $op {
                const NAME: &'static str = $name;
                type Request = $request;
                type Response = $response;

                fn handler(pipelines: &UpstreamPipelines) -> Option<&Handler<Self>> {
                    pipelines.$field.as_ref()
                }

                fn decode_error(body: &BufferedHttpBody) -> Option<&Json> {
                    let decode: fn(&BufferedHttpBody) -> Option<&Json> = $decode_error;
                    decode(body)
                }

                fn decode(
                    $payload: &Self::Request,
                    $model: &UpstreamModel,
                    $incoming: FramedResponse,
                ) -> Result<Self::Response, OperationError> {
                    $decode
                }
            }
        )*
    };
}

fn no_own_errors(_: &BufferedHttpBody) -> Option<&Json> {
    None
}

operations! {
    OpenAIChatCompletions, openai_chat_completions, "openaiChatCompletions", Json => EventStream,
        decode_openai_error,
        |payload, _, response| {
            let choices = payload.get("n").and_then(Json::as_index).unwrap_or(1);
            let frames = streamed::<Self>(response)?;
            Ok(decode_stream(frames, ChatCompletionsDecoder::new(choices), just_event))
        };
    OpenAIResponses, openai_responses, "openaiResponses", ResponsesRequest => EventStream,
        openai_responses::decode_error,
        |request, _, response| match request.action {
            ResponsesAction::Generate => {
                let frames = streamed::<Self>(response)?;
                Ok(decode_stream(frames, ResponsesDecoder::default(), just_event))
            }
            ResponsesAction::Compact => {
                let (head, body) = compaction_body(response)?;
                compaction_stream(&head, &json_object(&head, &body)?)
            }
        };
    AnthropicMessages, anthropic_messages, "anthropicMessages", MessagesRequest => EventStream,
        anthropic_messages::decode_error,
        |_, _, response| Ok(decode_stream(streamed::<Self>(response)?, MessagesDecoder, just_event));
    AnthropicMessagesCountTokens, anthropic_messages_count_tokens, "anthropicMessagesCountTokens",
        MessagesRequest => Json,
        anthropic_messages::decode_error,
        |_, _, response| scalar::<Self>(response);
    GeminiGenerateContent, gemini_generate_content, "geminiGenerateContent", Json => EventStream,
        gemini_generate_content::decode_error,
        |_, _, response| Ok(decode_stream(streamed::<Self>(response)?, GenerateContentDecoder, just_event));
    GeminiGenerateContentCountTokens, gemini_generate_content_count_tokens, "geminiGenerateContentCountTokens",
        Json => Json,
        gemini_generate_content::decode_error,
        |_, _, response| scalar::<Self>(response);
    OpenAICompletions, openai_completions, "openaiCompletions", Json => Reply<Json>,
        decode_openai_error,
        |_, _, response| reply(response, CompletionsDecoder, just_event, json_object);
    OpenAIEmbeddings, openai_embeddings, "openaiEmbeddings", Json => Json,
        decode_openai_error,
        |_, _, response| scalar::<Self>(response);
    OpenAIImagesGenerations, openai_images_generations, "openaiImagesGenerations", Json => Reply<Json, FramedEvent>,
        decode_openai_error,
        |_, _, response| reply(response, ImagesDecoder, with_frame, json_object);
    OpenAIImagesEdits, openai_images_edits, "openaiImagesEdits", ImagesEditsRequest => Reply<Json, FramedEvent>,
        decode_openai_error,
        |_, _, response| reply(response, ImagesDecoder, with_frame, json_object);
    OpenAIAudioTranscriptions, openai_audio_transcriptions, "openaiAudioTranscriptions",
        TranscriptionRequest => Reply<BufferedHttpBody, FramedEvent>,
        decode_openai_error,
        |_, _, response| reply(response, TranscriptionsDecoder, with_frame, |_, body| Ok(body.clone()));
    Rerank, rerank, "rerank", RerankRequest => RerankResponse,
        no_own_errors,
        |_, model, response| {
            let (head, body) = buffered::<Self>(response)?;
            decode_rerank(model, &head, &body)
        };
    Decision, decision, "decision", DecisionRequest => DecisionResponse,
        no_own_errors,
        |_, model, response| {
            let (head, body) = buffered::<Self>(response)?;
            decode_decision(model, &head, &body)
        };
    AlphaSearch, alpha_search, "alphaSearch", Json => BufferedHttpBody,
        decode_openai_error,
        |_, _, response| Ok(buffered::<Self>(response)?.1);
}

fn scalar<Op: ProtocolOp>(response: FramedResponse) -> Result<Json, OperationError> {
    let (head, body) = buffered::<Op>(response)?;
    json_object(&head, &body)
}

fn reply<T, S: Send + 'static>(
    response: FramedResponse,
    decoder: impl StreamDecoder + Send + 'static,
    item: fn(&SseReadable, Json) -> S,
    body: impl FnOnce(&ResponseHead, &BufferedHttpBody) -> Result<T, OperationError>,
) -> Result<Reply<T, S>, OperationError> {
    match response.body {
        FramedBody::Sse(frames) => Ok(Reply::Stream(decode_stream(frames, decoder, item))),
        FramedBody::Buffered(buffered) => {
            check_event_stream(&response.head, &buffered)?;
            body(&response.head, &buffered).map(Reply::Body)
        }
    }
}

fn refused(
    head: &ResponseHead,
    body: &BufferedHttpBody,
    message: impl Into<String>,
    source: Option<BoxError>,
) -> OperationError {
    let error = UpstreamContractError {
        source,
        ..UpstreamContractError::new(message, head, body_snippet(body))
    };
    OperationError::after_head(head, error)
}

fn decode_rerank(
    model: &UpstreamModel,
    head: &ResponseHead,
    body: &BufferedHttpBody,
) -> Result<RerankResponse, OperationError> {
    let target = model
        .require_rerank_target()
        .map_err(|error| OperationError::Internal(error.into()))?;
    let BufferedHttpBody::Json(value) = body else {
        return Err(refused(head, body, "Rerank response body must be valid JSON", None));
    };
    parse_rerank_response(target.protocol, value)
        .map_err(|error| refused(head, body, error.to_string(), Some(error.into())))
}

fn decode_decision(
    model: &UpstreamModel,
    head: &ResponseHead,
    body: &BufferedHttpBody,
) -> Result<DecisionResponse, OperationError> {
    let target = model
        .require_decision_target()
        .map_err(|error| OperationError::Internal(error.into()))?;
    let BufferedHttpBody::Json(value) = body else {
        return Err(refused(head, body, "Decision response body must be valid JSON", None));
    };
    let Some(object) = value.as_object() else {
        return Err(refused(head, body, "Decision response body must be an object", None));
    };
    let parsed = parse_decision_response(target.protocol, object)
        .map_err(|error| refused(head, body, error.to_string(), Some(error.into())))?;
    let usage = &parsed.usage;
    if let Some(input) = usage.input_tokens {
        split_inclusive_input_tokens(input, usage.cached_tokens, usage.cache_write_tokens)
            .map_err(|error| refused(head, body, error.to_string(), Some(error.into())))?;
    }
    Ok(parsed)
}
