//! OpenAI's chat completions. Port of `pipelines/chat/openai-chat-completions`.

mod affinity;
mod shape;
mod usage;

use std::sync::Arc;

use anyhow::{Error, Result};
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_dump::DumpAccumulator;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_protocols::common::{Frame, HttpRequestBody, OpenAIErrorExtra, SseWritable};
use floway_protocols::openai_chat_completions::{
    ChatCompletionsAccumulator, ChatCompletionsStreamError, is_error_event, to_sse,
};
use floway_translate::lowering::{ChatRestorer, StreamRestorer, lower_chat_custom_tools};
use floway_translate::{InputError, TranslateError};
use floway_upstream_runtime::ops::{EventStream, OpenAIChatCompletions, OperationOk, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use floway_upstream_shared::endpoints::ModelKind;
use floway_upstream_shared::options::Support;

use super::affinity::{compatibility_of, select_candidates};
use super::{Attempt, Protocol, call_target, call_translated, pick_target};
use crate::pipelines::common::errors::protocol_error;
use crate::pipelines::common::openai_errors::{
    invalid_request, local_api_error, missing_model, openai_error_event, openai_internal_error, openai_sse_failure,
    openai_unsupported_upstream, read_model_request, wrap_api_error,
};
use crate::pipelines::common::sse::default_keep_alive;
use crate::pipelines::common::stamp::{hex_id, stamp_response_id};
use crate::pipelines::common::{
    Attempted, CandidateErrors, ClientReply, Collector, InboundRequest, InboundResponse, Metered, Services, SseEncoder,
    Transform, collect, dispatch, early_stream, encode_reply, json_response, resolve_candidates, run_failover,
    streamed, transform, wrapping,
};

const TARGETS: [Protocol; 4] = [
    Protocol::OpenAiChatCompletions,
    Protocol::AnthropicMessages,
    Protocol::OpenAiResponses,
    Protocol::GeminiGenerateContent,
];

/// `openaiChatCompletionsInputError`.
fn input_error(error: InputError) -> OperationError {
    let extra = OpenAIErrorExtra {
        param: Some(error.param.unwrap_or_else(|| "messages".to_owned())),
        code: Some(None),
    };
    local_api_error(400, &error.message, extra)
}

fn unsupported_model(model: &str) -> OperationError {
    let message = format!("Model {model} does not support the /chat/completions endpoint.");
    local_api_error(400, &message, OpenAIErrorExtra::default())
}

fn routing_unavailable(message: &str) -> OperationError {
    let extra = OpenAIErrorExtra {
        param: Some("input".to_owned()),
        code: Some(Some("responses_item_routing_unavailable".to_owned())),
    };
    local_api_error(400, message, extra)
}

/// `restoreLoweredStream`.
struct Restore<R>(R);

impl<R: StreamRestorer + 'static> Transform for Restore<R> {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.0.push(event, out);
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.0.flush(out);
        Ok(())
    }
}

/// The `shim-custom-tool` stage: functions instead of the custom tools an
/// upstream does not know.
async fn lower_custom_tools(attempt: Attempt<'_>, payload: &mut Json) -> Result<Option<ChatRestorer>, OperationError> {
    if attempt.candidate.model.options.openai_chat_completions_custom_tools != Support::Shim {
        return Ok(None);
    }
    let stated = payload.clone();
    let lower = move |files: &floway_platform::FileStore| lower_chat_custom_tools(&stated, files);
    match attempt.services.with_files(payload, lower).await {
        Ok(None) => Ok(None),
        Ok(Some((lowered, restorer))) => {
            *payload = lowered;
            Ok(Some(restorer))
        }
        Err(TranslateError::Input(error)) => Err(input_error(error)),
        Err(error) => Err(OperationError::Internal(error.into())),
    }
}

/// `openaiChatCompletionsTarget`: has the candidate's upstream answer in this
/// protocol. The decoder already checks that a response is complete.
pub async fn target(attempt: Attempt<'_>, mut payload: Json) -> OperationResult<EventStream> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    let restorer = lower_custom_tools(attempt, &mut payload).await?;
    if let Some(payload) = payload.as_object_mut() {
        shape::shape_request(payload, candidate);
    }
    let mut exchange =
        dispatch::<OpenAIChatCompletions>(services, candidate, headers, payload, openai_unsupported_upstream).await;
    let normalize = usage::Normalize::new(&candidate.upstream, &candidate.model);
    exchange.outcome = exchange.outcome.map(|ok| OperationOk {
        head: ok.head,
        body: transform(ok.body, normalize),
    });
    let metered = Metered::new(services, candidate, PerformanceOperation::Chat);
    let response = metered.events(exchange, usage::Meter::default)?;
    Ok(match restorer {
        None => response,
        Some(restorer) => OperationOk {
            head: response.head,
            body: transform(response.body, Restore(restorer)),
        },
    })
}

/// `createOpenAIChatCompletionsCollector`.
#[derive(Default)]
struct Body {
    accumulator: ChatCompletionsAccumulator,
    error: Option<ChatCompletionsStreamError>,
}

fn stream_failure(error: &Error) -> OperationError {
    protocol_error(502, openai_internal_error(error))
}

impl Collector for Body {
    fn push(&mut self, event: &Json) -> Result<()> {
        if self.error.is_some() {
            return Ok(());
        }
        match self.accumulator.accept(event) {
            Err(error @ ChatCompletionsStreamError::Upstream(_)) => self.error = Some(error),
            accepted => accepted?,
        }
        Ok(())
    }

    fn finish(self, services: &Services, _: &ResponseHead) -> Result<Json, OperationError> {
        if let Some(error) = self.error {
            if let Some(dump) = &services.dump {
                dump.failed_with(&error);
            }
            return Err(stream_failure(&error.into()));
        }
        self.accumulator
            .result()
            .map_err(|error| OperationError::Internal(error.into()))
    }
}

struct Encoder {
    dump: Option<Arc<DumpAccumulator>>,
    include_usage: bool,
    saw_error: bool,
}

impl SseEncoder for Encoder {
    fn event(&mut self, event: Json, out: &mut Vec<SseWritable>) -> Result<()> {
        let is_error = is_error_event(&event);
        self.saw_error |= is_error;
        let frame = Frame::Event(event);
        if let Some(dump) = &self.dump {
            dump.frame(&frame);
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        out.extend(to_sse(&frame, self.include_usage)?.map(SseWritable::Event));
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<SseWritable>) -> Result<()> {
        if !self.saw_error {
            if let Some(dump) = &self.dump {
                dump.frame(&Frame::Done);
            }
            out.extend(to_sse(&Frame::Done, true)?.map(SseWritable::Event));
        }
        Ok(())
    }

    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        out.push(openai_sse_failure(error, self.dump.as_deref()));
    }
}

async fn respond(
    services: Services,
    headers: Arc<HttpHeaders>,
    model: String,
    payload: Json,
    wants_stream: bool,
) -> ClientReply {
    let candidates = resolve_candidates(
        &services,
        model,
        ModelKind::Generation,
        |candidate| {
            let model = &candidate.model;
            model.supports_text_output() && pick_target(&TARGETS, model.endpoints).is_some()
        },
        CandidateErrors {
            missing: missing_model,
            unsupported: unsupported_model,
        },
    )
    .await?;
    let carriers = affinity::Carriers::read(&payload, &services.chat().affinity).map_err(OperationError::Internal)?;
    let candidates = select_candidates(candidates, &[], |candidate| carriers.rank(candidate)).map_err(|message| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        routing_unavailable(&message)
    })?;
    let attempt = |candidate| {
        let (services, headers, carriers) = (&services, &headers, &carriers);
        let mut payload = payload.clone();
        async move {
            let attempt = Attempt {
                services,
                candidate: &candidate,
                headers,
            };
            if let Some(payload) = payload.as_object_mut() {
                carriers.project(payload, &compatibility_of(&candidate.upstream, &candidate.model));
            }
            let own = Protocol::OpenAiChatCompletions;
            let mut attempted = match pick_target(&TARGETS, candidate.model.endpoints) {
                Some(target) if target != own => call_translated(attempt, own, target, payload, input_error).await,
                _ => Attempted::from(call_target(attempt, own, payload).await),
            };
            attempted.outcome = attempted.outcome.map(|ok| OperationOk {
                head: ok.head,
                body: transform(ok.body, affinity::Stamp::new(services, &candidate)),
            });
            attempted
        }
    };
    let response = run_failover(&services, candidates, attempt).await;
    drop(payload);
    let response = stamp_response_id(streamed(response)?, &hex_id("chatcmpl-"), is_error_event);
    let OperationOk {
        head,
        body: Reply::Stream(body),
    } = response
    else {
        unreachable!("a stream that was stamped")
    };
    let response = Ok(OperationOk { head, body });
    if wants_stream {
        return streamed(response);
    }
    let collected = collect(&services, response, Body::default(), stream_failure).await?;
    Ok(OperationOk {
        head: collected.head,
        body: Reply::Body(collected.body),
    })
}

/// Fields whose `null` clients may not send, and what is expected instead.
const NOT_NULL: [(&str, &str); 2] = [("prompt_cache_options", "an object"), ("user", "a string")];

fn refuse_null(body: &HttpRequestBody, services: &Services) -> Option<InboundResponse> {
    let HttpRequestBody::Json(body) = body else { return None };
    let (name, expected) = NOT_NULL
        .into_iter()
        .find(|(name, _)| body.get(name).is_some_and(Json::is_null))?;
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    let extra = OpenAIErrorExtra {
        param: Some(name.to_owned()),
        code: Some(None),
    };
    let message = format!("Invalid '{name}': expected {expected} when present.");
    Some(json_response(400, invalid_request(&message, extra)))
}

pub async fn openai_chat_completions(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let InboundRequest { headers, body, .. } = request;
    if let Some(refusal) = refuse_null(&body, &services) {
        return Ok(refusal);
    }
    let (model, payload) = match read_model_request(&services, "OpenAI Chat Completions", body) {
        Ok(read) => read,
        Err(refusal) => return Ok(refusal),
    };
    let is = |value: Option<&Json>| value.and_then(Json::as_bool) == Some(true);
    let options = payload.get("stream_options");
    let include_usage = is(options.and_then(|options| options.get("include_usage")));
    let wants_stream = is(payload.get("stream"));
    let response = Box::pin(respond(services.clone(), headers, model, payload, wants_stream));
    let reply = early_stream(
        &services,
        "openaiChatCompletions",
        wants_stream,
        response,
        openai_error_event,
    )
    .await;
    let encoder = || Encoder {
        dump: services.dump.clone(),
        include_usage,
        saw_error: false,
    };
    encode_reply(
        reply,
        services.dump.as_ref(),
        default_keep_alive(),
        encoder,
        wrapping(wrap_api_error),
    )
}
