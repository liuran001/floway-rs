//! Port of `upstreams/copilot/runtime/src/pipelines`, but for what the requests
//! look like, which is in the modules named after the protocols.

use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use floway_http::{BoxFuture, HttpHeaders};
use floway_json::{Json, JsonObject, ObjectExt as _, Unspiller, json};
use floway_protocols::common::{BufferedHttpBody, HttpRequestBody, ProtocolStreamError, is_fast_service_tier};
use floway_upstream_runtime::body::{body_snippet, decode_json_object};
use floway_upstream_runtime::compose::{send_built_and, with_model};
use floway_upstream_runtime::http::set_anthropic_beta;
use floway_upstream_runtime::ops::{
    self, EventStream, Handler, MessagesRequest, OpenAIResponses, OperationOk, ProtocolOp, ResponsesAction,
    ResponsesRequest, UpstreamCall, UpstreamPipelines, compaction_body, compaction_stream,
};
use floway_upstream_runtime::send::{Exchange, exchange};
use floway_upstream_runtime::services::UpstreamServices;
use floway_upstream_runtime::{
    OperationError, OutboundHttpRequest, ResponseHead, StreamFailure, UpstreamContractError,
};
use floway_upstream_shared::endpoints::ModelEndpoint;
use floway_upstream_shared::record::UpstreamSnapshot;
use futures_util::{Stream, StreamExt as _, stream};

use crate::compaction::{compaction_response, compaction_trigger};
use crate::config::config_of;
use crate::headers::copilot_headers;
use crate::images::{Spelling, caps_for_responses_or_chat, compress};
use crate::item_ids::{ItemIds, restore_input};
use crate::quota::{put_quota, read_headers};
use crate::raw_model::{Wish, has_fast_lane, raw_model_id};
use crate::state::CopilotToken;
use crate::token::{CopilotTokens, Seat, operation_error};
use crate::whitespace::WhitespaceRun;
use crate::{chat_completions, messages, responses};

type Answer<T> = Exchange<OperationOk<T>>;
type Outcome<T> = Result<T, OperationError>;

fn internal<T>(result: Result<T>) -> Outcome<T> {
    result.map_err(OperationError::Internal)
}

/// `detachCopilotQuotaCapture`: the answer does not wait for it, nor fails with
/// it.
fn capture_quota(services: &UpstreamServices, upstream_id: &str, head: &ResponseHead) {
    if !head.is_success() && head.status != 429 {
        return;
    }
    let snapshot = match read_headers(&head.headers, services.repo.now_ms()) {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return,
        Err(error) => {
            tracing::warn!("Failed to parse Copilot quota snapshot for {upstream_id}: {error:#}");
            return;
        }
    };
    let (repo, id) = (services.repo.clone(), upstream_id.to_owned());
    services.background.spawn(async move {
        if let Err(error) = put_quota(&*repo, &id, &snapshot).await {
            tracing::warn!("Failed to persist Copilot quota snapshot for {id}: {error:#}");
        }
    });
}

/// `CopilotHttpRequestSpec`: a request, but for what comes with the token.
struct Spec {
    path: String,
    /// Take the place of those that every request has.
    headers: Vec<(&'static str, String)>,
    /// Whether it is one of Claude Code, which has no `copilot-integration-id`.
    is_claude_code: bool,
    body: HttpRequestBody,
}

impl Spec {
    fn new(path: impl Into<String>, body: HttpRequestBody) -> Self {
        Self {
            path: path.into(),
            headers: Vec::new(),
            is_claude_code: false,
            body,
        }
    }

    fn outbound(&self, token: &CopilotToken) -> OutboundHttpRequest {
        let mut headers = copilot_headers(&token.token, "conversation-agent");
        for (name, value) in &self.headers {
            headers.set(*name, value.as_str());
        }
        if self.is_claude_code {
            headers.remove("copilot-integration-id");
        }
        OutboundHttpRequest {
            url: format!("{}{}", token.base_url, self.path),
            method: "POST",
            headers,
            body: self.body.clone(),
        }
    }
}

/// Sends a request, however often it has to be.
type Send<'s, T> = dyn Fn(OutboundHttpRequest) -> BoxFuture<'s, Answer<T>> + Sync + 's;

/// `copilotAuthenticateRequestStage`: has `send` send a request, and once more
/// with a new token if a kept one was refused.
async fn authenticate<T>(
    tokens: &Arc<CopilotTokens>,
    services: &UpstreamServices,
    upstream: &UpstreamSnapshot,
    spec: Result<Spec>,
    send: &Send<'_, T>,
) -> Answer<T> {
    let seat = || -> Result<Seat> {
        let config = config_of(upstream)?;
        Ok(Seat {
            upstream_id: upstream.id.clone(),
            version: upstream.version,
            github_host: config.github_host.clone(),
            github_token: config.github_token.clone(),
            repo: services.repo.clone(),
            fetcher: services.http.fetcher(upstream),
        })
    };
    let seat = match seat() {
        Ok(seat) => seat,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let first = match tokens.acquire(seat.clone()).await {
        Ok(first) => first,
        Err(error) => return Exchange::undialed(operation_error(error)),
    };
    let spec = match spec {
        Ok(spec) => spec,
        Err(error) => return Exchange::undialed(OperationError::Internal(error)),
    };
    let answer = send(spec.outbound(&first.token)).await;
    let is_refused = answer.outcome.as_ref().is_err_and(OperationError::is_unauthorized);
    if !is_refused || first.is_fresh {
        return answer;
    }
    drop(answer);
    let refused = &first.token.token;
    if let Err(error) = tokens.invalidate(&upstream.id, refused, &*services.repo).await {
        return Exchange::undialed(OperationError::Internal(error));
    }
    match tokens.acquire(seat).await {
        Ok(second) => send(spec.outbound(&second.token)).await,
        Err(error) => Exchange::undialed(operation_error(error)),
    }
}

/// Authorizes, sends and decodes what is one request.
async fn serve<Op: ProtocolOp>(
    tokens: &Arc<CopilotTokens>,
    call: &UpstreamCall<Op>,
    spec: Result<Spec>,
    explain: fn(OperationError) -> OperationError,
) -> Answer<Op::Response> {
    let send = |outbound| -> BoxFuture<'_, Answer<Op::Response>> {
        Box::pin(async move {
            let capture = |head: &ResponseHead| capture_quota(&call.services, &call.upstream.id, head);
            let mut answer = send_built_and(call, &call.request, Ok(outbound), capture).await;
            answer.outcome = answer.outcome.map_err(explain);
            answer
        })
    };
    authenticate(tokens, &call.services, &call.upstream, spec, &send).await
}

fn as_it_is(error: OperationError) -> OperationError {
    error
}

/// What becomes of an event.
enum Change {
    Event(Json),
    Omit,
    /// After which nothing is read any more.
    Last(Json),
    Fail(StreamFailure),
}

struct Changed<F> {
    events: Option<EventStream>,
    change: F,
}

/// Has every event of an answer go through `change`.
fn with_events(
    answer: Answer<EventStream>,
    change: impl FnMut(Json) -> Change + std::marker::Send + 'static,
) -> Answer<EventStream> {
    let changed = |ok: OperationOk<EventStream>| OperationOk {
        head: ok.head,
        body: change_events(ok.body, change),
    };
    Exchange {
        outcome: answer.outcome.map(changed),
        dial_started_at: answer.dial_started_at,
    }
}

fn change_events(
    events: EventStream,
    change: impl FnMut(Json) -> Change + std::marker::Send + 'static,
) -> Pin<Box<dyn Stream<Item = Result<Json, StreamFailure>> + std::marker::Send>> {
    let start = Changed {
        events: Some(events),
        change,
    };
    Box::pin(stream::unfold(start, |mut state| async move {
        loop {
            let change = match state.events.as_mut()?.next().await? {
                Ok(event) => (state.change)(event),
                Err(failure) => Change::Fail(failure),
            };
            let step = match change {
                Change::Event(event) => return Some((Ok(event), state)),
                Change::Omit => continue,
                Change::Last(event) => Ok(event),
                Change::Fail(failure) => Err(failure),
            };
            state.events = None;
            return Some((step, state));
        }
    }))
}

fn object(payload: &Json) -> Result<&JsonObject> {
    payload.as_object().context("Expected a JSON object")
}

fn streamed(mut payload: JsonObject, model: &str) -> HttpRequestBody {
    payload.set("model", model);
    payload.set("stream", true);
    HttpRequestBody::Json(payload.into())
}

/// `req.model` with another lane, as the stages after `select-variant` have it.
/// `effort` is as the client asked for it.
fn message_wish<'c>(request: &'c MessagesRequest, fast: bool) -> Wish<'c> {
    let config = request.payload.get("output_config");
    Wish {
        long_context: request
            .anthropic_beta
            .iter()
            .any(|flag| flag == messages::LONG_CONTEXT_BETA),
        effort: config.and_then(|config| config.get("effort")?.as_str()),
        fast,
    }
}

fn beta_header(request: &MessagesRequest, payload: &Json, headers: &mut Vec<(&'static str, String)>) {
    let beta: Vec<_> = messages::beta(&request.anthropic_beta, payload)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let mut own = HttpHeaders::new();
    set_anthropic_beta(&mut own, &beta);
    headers.extend(
        own.get("anthropic-beta")
            .map(|value| ("anthropic-beta", value.to_owned())),
    );
}

/// `copilotAnthropicMessagesPipeline`.
async fn serve_messages(
    tokens: &Arc<CopilotTokens>,
    call: &UpstreamCall<ops::AnthropicMessages>,
) -> Outcome<Answer<EventStream>> {
    const ENDPOINT: ModelEndpoint = ModelEndpoint::AnthropicMessages;
    let request = &call.request;
    let is_fast = request.payload.get("speed").and_then(Json::as_str) == Some("fast");
    let model = internal(raw_model_id(&call.model, ENDPOINT, message_wish(request, is_fast)))?;
    if is_fast && !has_fast_lane(&call.model, ENDPOINT) {
        return Err(messages::no_fast_lane(&call.model.id));
    }
    let mut payload = request.payload.clone();
    let sources = messages::image_sources(&payload);
    let caps = messages::image_caps(model);
    internal(compress(&call.services, &mut payload, sources, Spelling::Source, caps).await)?;
    let turn = messages::compact_turn(&payload);
    let mut body = internal(object(&payload))?.clone();
    let hides_thinking = messages::show_thinking(&mut body, model);
    messages::shape(&mut body);
    let body = Json::from(body);
    let mut headers = messages::wire_headers(turn, &body);
    beta_header(request, &body, &mut headers);
    let is_claude_code = messages::identity_headers(&body, model, &mut headers);
    let spec = object(&body).map(|body| Spec {
        headers,
        is_claude_code,
        ..Spec::new("/v1/messages", streamed(body.clone(), model))
    });
    let answer = serve(tokens, call, spec, messages::explain_too_long).await;
    if !hides_thinking && !is_fast {
        return Ok(answer);
    }
    Ok(with_events(answer, move |event| {
        let event = match hides_thinking {
            true => messages::without_thinking(event),
            false => Some(event),
        };
        let Some(mut event) = event else { return Change::Omit };
        if is_fast {
            messages::stamp_fast(&mut event);
        }
        Change::Event(event)
    }))
}

/// `copilotAnthropicMessagesCountTokensPipeline`.
async fn serve_count_tokens(
    tokens: &Arc<CopilotTokens>,
    call: &UpstreamCall<ops::AnthropicMessagesCountTokens>,
) -> Outcome<Answer<Json>> {
    let request = &call.request;
    let wish = message_wish(request, false);
    let model = internal(raw_model_id(&call.model, ModelEndpoint::AnthropicMessages, wish))?;
    let mut payload = request.payload.clone();
    let sources = messages::image_sources(&payload);
    let caps = messages::image_caps(model);
    internal(compress(&call.services, &mut payload, sources, Spelling::Source, caps).await)?;
    let mut headers = messages::wire_headers(None, &payload);
    beta_header(request, &payload, &mut headers);
    let spec = with_model(&payload, model).map(|body| Spec {
        headers,
        ..Spec::new("/v1/messages/count_tokens", body)
    });
    Ok(serve(tokens, call, spec, as_it_is).await)
}

/// `copilotOpenAIChatCompletionsPipeline`. The fast lane is not chosen here, as
/// Copilot takes a `service_tier` and answers that it was `default`.
async fn serve_chat_completions(
    tokens: &Arc<CopilotTokens>,
    call: &UpstreamCall<ops::OpenAIChatCompletions>,
) -> Outcome<Answer<EventStream>> {
    let effort = call.request.get("reasoning_effort").and_then(Json::as_str);
    let wish = Wish {
        effort: effort.filter(|effort| *effort != "none"),
        ..Wish::default()
    };
    let model = internal(raw_model_id(&call.model, ModelEndpoint::OpenaiChatCompletions, wish))?;
    let mut payload = call.request.clone();
    let urls = chat_completions::image_urls(&payload);
    let caps = caps_for_responses_or_chat(model);
    internal(compress(&call.services, &mut payload, urls, Spelling::DataUrl, caps).await)?;
    let mut body = internal(object(&payload))?.clone();
    chat_completions::shape(&mut body, model);
    let sent = body.get("messages").and_then(Json::as_array).unwrap_or_default();
    let spec = Spec {
        headers: chat_completions::wire_headers(sent),
        ..Spec::new("/chat/completions", streamed(body, model))
    };
    let answer = serve(tokens, call, Ok(spec), as_it_is).await;
    let mut guard = chat_completions::WhitespaceGuard::default();
    Ok(with_events(answer, move |chunk| {
        if guard.overflows(&chunk) {
            let message = chat_completions::WhitespaceGuard::MESSAGE;
            Change::Fail(ProtocolStreamError::Incomplete(message).into())
        } else {
            Change::Event(chunk)
        }
    }))
}

/// `decodeCopilotCompactionResult`: what Copilot generated for `input`, as a
/// compaction.
fn decode_compaction(
    services: &UpstreamServices,
    input: &Json,
    head: &ResponseHead,
    body: &BufferedHttpBody,
) -> Outcome<EventStream> {
    let refused = |error: UpstreamContractError| OperationError::after_head(head, error);
    let generated = decode_json_object(body, head).map_err(refused)?;
    if generated.get("output").and_then(Json::as_array).is_none() {
        let snippet = body_snippet(body);
        let status = head.status;
        let message = format!("Copilot compaction response ({status}) missing output array: {snippet}");
        return Err(refused(UpstreamContractError::new(message, head, snippet)));
    }
    let compaction = || -> Result<Json> {
        let input = Unspiller::new(&services.files).all(input)?;
        compaction_response(input.as_array().unwrap_or_default(), object(&generated)?)
    };
    compaction_stream(head, &internal(compaction())?)
}

/// `copilotOpenAIResponsesPipeline`.
async fn serve_responses(
    tokens: &Arc<CopilotTokens>,
    call: &UpstreamCall<OpenAIResponses>,
) -> Outcome<Answer<EventStream>> {
    let ResponsesRequest { payload, action } = &call.request;
    let is_compact = *action == ResponsesAction::Compact;
    let text = |value: Option<&Json>| value.and_then(Json::as_str).map(str::to_owned);
    let effort = text(payload.get("reasoning").and_then(|reasoning| reasoning.get("effort")));
    let wish = Wish {
        long_context: false,
        effort: effort.as_deref().filter(|effort| !is_compact && *effort != "none"),
        fast: is_fast_service_tier(text(payload.get("service_tier")).as_deref()),
    };
    let model = internal(raw_model_id(&call.model, ModelEndpoint::OpenaiResponses, wish))?;
    let mut payload = payload.clone();
    let urls = responses::image_urls(&payload);
    let caps = caps_for_responses_or_chat(model);
    internal(compress(&call.services, &mut payload, urls, Spelling::DataUrl, caps).await)?;
    let mut body = internal(object(&payload))?.clone();
    internal(restore_input(&mut body))?;
    let input = body.get("input").cloned().unwrap_or_else(|| Json::array(Vec::new()));
    responses::shape(&mut body);
    if is_compact {
        let mut items = body.get("input").and_then(Json::as_array).unwrap_or_default().to_vec();
        items.push(compaction_trigger());
        body.set("input", Json::array(items));
    }
    let sent = body.get("input").and_then(Json::as_array).unwrap_or_default();
    let headers = responses::wire_headers(sent);
    body.set("stream", !is_compact);
    body.set("model", model);
    let spec = Spec {
        headers,
        ..Spec::new("/responses", HttpRequestBody::Json(body.into()))
    };
    if is_compact {
        let input = &input;
        let send = |outbound| -> BoxFuture<'_, Answer<EventStream>> {
            Box::pin(async move {
                let services = &call.services;
                let sent = exchange(services, &call.upstream, outbound).await;
                let outcome = sent.outcome.and_then(|framed| {
                    capture_quota(services, &call.upstream.id, &framed.head);
                    let (head, body) = compaction_body(framed)?;
                    let body = decode_compaction(services, input, &head, &body)?;
                    Ok(OperationOk { head, body })
                });
                Exchange {
                    outcome,
                    dial_started_at: sent.dial_started_at,
                }
            })
        };
        let answer = authenticate(tokens, &call.services, &call.upstream, Ok(spec), &send).await;
        let mut ids = ItemIds::of_compaction();
        return Ok(with_events(answer, move |event| named(&mut ids, event)));
    }
    let answer = serve(tokens, call, Ok(spec), as_it_is).await;
    let mut ids = ItemIds::default();
    let mut runs = std::collections::HashMap::<Option<u64>, WhitespaceRun>::new();
    Ok(with_events(answer, move |event| {
        if event.get("type").and_then(Json::as_str) == Some("response.function_call_arguments.delta") {
            let run = runs
                .entry(event.get("output_index").and_then(Json::as_index))
                .or_default();
            let delta = event.get("delta").and_then(Json::as_str).unwrap_or_default();
            if run.overflows(delta) {
                tracing::warn!(
                    "Copilot: infinite whitespace detected in OpenAI Responses function call arguments, aborting stream"
                );
                return Change::Last(json!({
                    "type": "error",
                    "message": "Tool call arguments contained excessive whitespace, indicating a degenerate response.",
                    "code": "api_error",
                }));
            }
        }
        named(&mut ids, event)
    }))
}

fn named(ids: &mut ItemIds, event: Json) -> Change {
    match ids.normalize(event) {
        Ok(event) => Change::Event(event),
        Err(error) => Change::Fail(StreamFailure::Internal(error)),
    }
}

/// One of the operations that send a payload nearly as it is.
fn standard<Op: ProtocolOp>(
    tokens: &Arc<CopilotTokens>,
    endpoint: ModelEndpoint,
    build: fn(&UpstreamCall<Op>, &str) -> Result<Spec>,
) -> Option<Handler<Op>> {
    let tokens = tokens.clone();
    Some(Arc::new(move |call: UpstreamCall<Op>| {
        let tokens = tokens.clone();
        Box::pin(async move {
            let model = match raw_model_id(&call.model, endpoint, Wish::default()) {
                Ok(model) => model,
                Err(error) => return Exchange::undialed(OperationError::Internal(error)),
            };
            serve(&tokens, &call, build(&call, model), as_it_is).await
        })
    }))
}

/// `copilotOpenAIEmbeddingsBody`: Copilot takes a list of texts only.
///
/// - <https://platform.openai.com/docs/api-reference/embeddings/create>
/// - <https://github.com/ericc-ch/copilot-api/blob/0ea08febdd7e3e055b03dd298bf57e669500b5c1/src/services/copilot/create-embeddings.ts#L19-L21>
/// - <https://github.com/BerriAI/litellm/blob/c8fb77f119ad69a80f5fde088efd3a1aa77f458b/litellm/proxy/proxy_server.py#L7826-L7839>
fn embeddings(call: &UpstreamCall<ops::OpenAIEmbeddings>, model: &str) -> Result<Spec> {
    let mut payload = object(&call.request)?.clone();
    if let Some(input) = payload.get_mut("input").filter(|input| input.as_text().is_some()) {
        *input = Json::array(vec![input.clone()]);
    }
    Ok(Spec::new("/embeddings", with_model(&payload.into(), model)?))
}

/// The paths for images are there with `/v1` only.
fn images_generations(call: &UpstreamCall<ops::OpenAIImagesGenerations>, model: &str) -> Result<Spec> {
    Ok(Spec::new("/v1/images/generations", with_model(&call.request, model)?))
}

/// Copilot takes JSON as well, and refuses the URLs in it by itself: "external
/// image URLs are not supported".
fn images_edits(call: &UpstreamCall<ops::OpenAIImagesEdits>, model: &str) -> Result<Spec> {
    Ok(Spec::new("/v1/images/edits", call.request.serialize(model)))
}

fn decision(call: &UpstreamCall<ops::Decision>, model: &str) -> Result<Spec> {
    let target = call.model.require_decision_target()?;
    let path = target.path.as_deref().unwrap_or(target.protocol.default_path());
    let body = call.request.serialize(target.protocol, model)?;
    Ok(Spec::new(path, HttpRequestBody::Json(body.into())))
}

/// A handler of one of the functions above.
macro_rules! handler {
    ($tokens:expr, $serve:ident) => {{
        let tokens = $tokens.clone();
        Some(Arc::new(move |call: UpstreamCall<_>| {
            let tokens = tokens.clone();
            Box::pin(async move { $serve(&tokens, &call).await.unwrap_or_else(Exchange::undialed) }) as BoxFuture<_>
        }))
    }};
}

/// `copilotPipelines`.
pub fn copilot_pipelines(tokens: &Arc<CopilotTokens>) -> UpstreamPipelines {
    UpstreamPipelines {
        openai_chat_completions: handler!(tokens, serve_chat_completions),
        openai_responses: handler!(tokens, serve_responses),
        anthropic_messages: handler!(tokens, serve_messages),
        anthropic_messages_count_tokens: handler!(tokens, serve_count_tokens),
        openai_embeddings: standard(tokens, ModelEndpoint::OpenaiEmbeddings, embeddings),
        openai_images_generations: standard(tokens, ModelEndpoint::OpenaiImagesGenerations, images_generations),
        openai_images_edits: standard(tokens, ModelEndpoint::OpenaiImagesEdits, images_edits),
        decision: standard(tokens, ModelEndpoint::Decision, decision),
        ..UpstreamPipelines::default()
    }
}
