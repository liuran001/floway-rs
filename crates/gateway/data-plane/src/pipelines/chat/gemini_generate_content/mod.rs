//! Google's `generateContent`. Port of `pipelines/chat/gemini-generate-content`.

mod affinity;
pub mod count_tokens;
pub mod errors;
mod hosted_tools;
mod images;
mod stamp;
mod usage;

use std::sync::Arc;

use anyhow::{Error, Result};
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::metrics::PerformanceOperation;
use floway_gateway_dump::DumpAccumulator;
use floway_http::{HttpHeaders, decode_uri_component};
use floway_json::{Json, JsonObject, ObjectExt, encode_base64url, json, json_object};
use floway_protocols::common::{Frame, HttpRequestBody, SseWritable, google_rpc_http_status_code};
use floway_protocols::gemini_generate_content::{
    GenerateContentAccumulator, MISSING_TERMINAL_MESSAGE, has_inline_input_images, is_error_event, to_sse,
    wants_image_output,
};
use floway_upstream_runtime::ops::{EventStream, GeminiGenerateContent, OperationOk, OperationResult, Reply};
use floway_upstream_runtime::{OperationError, ResponseHead, StreamFailure};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};
use floway_upstream_shared::options::InstructionRole;
use futures_util::StreamExt;

use super::affinity::{compatibility_of, select_candidates};
use super::alias_rules::apply_to_gemini_generate_content;
use super::completeness::enforce_completeness;
use super::{Attempt, Protocol, call_translated, pick_target};
use crate::pipelines::common::errors::protocol_error;
use crate::pipelines::common::gemini_errors::{gemini_internal_error, gemini_rpc_error};
use crate::pipelines::common::{
    Attempted, CandidateErrors, ClientReply, Collector, InboundRequest, InboundResponse, Metered, Services, SseEncoder,
    Transform, collect, dispatch, early_stream, encode_reply, json_response, resolve_candidates, run_failover,
    streamed, transform,
};

const TARGETS: [Protocol; 4] = [
    Protocol::GeminiGenerateContent,
    Protocol::OpenAiChatCompletions,
    Protocol::AnthropicMessages,
    Protocol::OpenAiResponses,
];

/// `applyGeminiGenerateContentRoleCompatibility` with the `user` role. The
/// instruction is stated as empty where the upstream could put in its own.
fn instructions_to_user(payload: &mut JsonObject) {
    let says_something = |part: &Json| {
        let Some(part) = part.as_object() else { return false };
        let is_empty_text = part
            .get("text")
            .is_some_and(|text| text.as_text().is_none_or(|text| text.is_empty()));
        part.len() > usize::from(is_empty_text)
    };
    let instruction = payload.get("systemInstruction").and_then(Json::as_object);
    let instruction = instruction.filter(|instruction| {
        let parts = instruction.get("parts").and_then(Json::as_array);
        parts.is_some_and(|parts| parts.iter().any(says_something))
    });
    let message = instruction.map(|instruction| json_object! { ..instruction, "role": "user" });
    let Some(contents) = payload.get_mut("contents").and_then(Json::as_array_mut) else {
        return;
    };
    let role = |content: &Json| content.get("role").and_then(Json::as_str).map(str::to_owned);
    let starts_with_user = contents
        .first()
        .is_some_and(|first| first.get("role").is_none() || role(first).as_deref() == Some("user"));
    for content in contents.iter_mut() {
        if matches!(role(content).as_deref(), Some("system" | "developer"))
            && let Some(content) = content.as_object_mut()
        {
            content.set("role", "user");
        }
    }
    let needs_empty = message.is_some() || !starts_with_user;
    if let Some(message) = message {
        contents.insert(0, message.into());
    }
    if needs_empty {
        payload.set("systemInstruction", json!({ "parts": vec![json!({ "text": "" })] }));
    }
}

/// `shapeGeminiGenerateContentRequestStage`: the last changes to a request
/// before it goes upstream.
fn shape_request(payload: &mut Json, candidate: &GatewayModelCandidate) {
    let Some(payload) = payload.as_object_mut() else { return };
    let tools = payload.get("tools").and_then(Json::as_array);
    if candidate.model.options.empty_tools_tool_choice_none && tools.is_some_and(<[Json]>::is_empty) {
        let mut config = payload
            .get("toolConfig")
            .and_then(Json::as_object)
            .cloned()
            .unwrap_or_default();
        config.set("functionCallingConfig", json!({ "mode": "NONE" }));
        payload.set("toolConfig", config);
    }
    if candidate.model.options.instruction_role == InstructionRole::User {
        instructions_to_user(payload);
    }
    if let Some(rules) = &candidate.rules {
        apply_to_gemini_generate_content(payload, rules);
    }
}

/// `geminiGenerateContentTarget`: has the candidate's upstream answer in this
/// protocol.
pub async fn target(attempt: Attempt<'_>, mut payload: Json) -> OperationResult<EventStream> {
    let Attempt {
        services,
        candidate,
        headers,
    } = attempt;
    let makes_images = wants_image_output(&payload);
    let operation = match makes_images {
        false => PerformanceOperation::Chat,
        true if has_inline_input_images(&payload) => PerformanceOperation::ImageEdit,
        true => PerformanceOperation::ImageGeneration,
    };
    shape_request(&mut payload, candidate);
    let mut exchange =
        dispatch::<GeminiGenerateContent>(services, candidate, headers, payload, errors::unsupported_upstream).await;
    exchange.outcome = exchange.outcome.map(|ok| OperationOk {
        head: ok.head,
        body: enforce_completeness(ok.body, MISSING_TERMINAL_MESSAGE, usage::Tracker::default()),
    });
    if makes_images {
        // How fast text comes says nothing about images.
        exchange.dial_started_at = None;
    }
    Metered::new(services, candidate, operation).events(exchange, usage::Meter::default)
}

fn is_plain_text(part: &JsonObject, is_signed: bool) -> bool {
    let is_plain = |(name, value): (&String, &Json)| match name.as_str() {
        "text" => true,
        "thought" => value.as_bool() == Some(false),
        "thoughtSignature" => is_signed,
        _ => false,
    };
    part.get("text").is_some_and(|text| text.as_str().is_some()) && part.iter().all(is_plain)
}

/// `coalesceClosingSignedTextParts`: a text whose signature came with its last
/// piece is one part again. Clients read all of an answer from the first one.
fn join_signed_texts(result: &mut Json) {
    let candidates = result
        .as_object_mut()
        .and_then(|result| result.get_mut("candidates")?.as_array_mut());
    for candidate in candidates.into_iter().flatten() {
        let content = candidate
            .as_object_mut()
            .and_then(|it| it.get_mut("content")?.as_object_mut());
        let Some(parts) = content.and_then(|content| content.get_mut("parts")?.as_array_mut()) else {
            continue;
        };
        parts.dedup_by(|part, previous| {
            let (Some(part), Some(before)) = (part.as_object(), previous.as_object()) else {
                return false;
            };
            let text = part.get("text").and_then(Json::as_str).unwrap_or_default();
            let signature = part.get("thoughtSignature").and_then(Json::as_str);
            let Some(signature) = signature.filter(|_| !text.is_empty() && is_plain_text(part, true)) else {
                return false;
            };
            if !is_plain_text(before, false) {
                return false;
            }
            let text = format!(
                "{}{text}",
                before.get("text").and_then(Json::as_str).unwrap_or_default()
            );
            let joined = json!({ "text": text, "thought"?: before.get("thought"), "thoughtSignature": signature });
            *previous = joined;
            true
        });
    }
}

/// `createGeminiGenerateContentCollector`.
#[derive(Default)]
struct Body {
    accumulator: GenerateContentAccumulator,
    error: Option<Json>,
}

fn stream_failure(error: &Error) -> OperationError {
    let (_, body) = gemini_internal_error(502, error);
    protocol_error(502, body)
}

impl Collector for Body {
    fn push(&mut self, event: &Json) -> Result<()> {
        if self.error.is_some() {
            return Ok(());
        }
        if is_error_event(event) {
            self.error = Some(event.clone());
            return Ok(());
        }
        Ok(self.accumulator.accept(event)?)
    }

    fn finish(self, services: &Services, head: &ResponseHead) -> Result<Json, OperationError> {
        let Some(event) = self.error else {
            let mut result = self.accumulator.result();
            join_signed_texts(&mut result);
            return Ok(result);
        };
        let said = |name| event.get("error").and_then(|error| error.get(name));
        if let Some(dump) = &services.dump {
            let text = |name| said(name).and_then(Json::as_str).unwrap_or("undefined");
            dump.failed_with(&format!("{}: {}", text("status"), text("message")));
        }
        let code = said("code").and_then(Json::as_f64).unwrap_or(f64::NAN);
        Err(OperationError::Protocol {
            head: ResponseHead {
                status: google_rpc_http_status_code(code),
                headers: head.headers.clone(),
            },
            error: event,
        })
    }
}

struct Encoder(Option<Arc<DumpAccumulator>>);

impl SseEncoder for Encoder {
    fn event(&mut self, event: Json, out: &mut Vec<SseWritable>) -> Result<()> {
        let is_error = is_error_event(&event);
        let frame = Frame::Event(event);
        if let Some(dump) = &self.0 {
            dump.frame(&frame);
            if is_error {
                dump.failed("Upstream SSE reported an error");
            }
        }
        out.extend(to_sse(&frame)?);
        Ok(())
    }

    /// `encodeGeminiSseFailure`.
    fn error(&mut self, error: &Error, out: &mut Vec<SseWritable>) {
        let frame = Frame::Event(gemini_internal_error(500, error).1);
        if let Some(dump) = &self.0 {
            dump.frame(&frame);
        }
        out.extend(to_sse(&frame).expect("an error holds no spilled text"));
    }
}

/// Gemini has no event that keeps a stream alive, and Google's SDK for Go
/// refuses comments: each block must start with `data:`, unless it is empty.
///
/// - <https://github.com/googleapis/go-genai/blob/14c58404fc12605053e7f2fab4986cb442c2a6c6/api_client.go#L494-L553>
/// - <https://github.com/googleapis/go-genai/blob/14c58404fc12605053e7f2fab4986cb442c2a6c6/api_client.go#L660-L663>
fn keep_alive() -> SseWritable {
    SseWritable::Raw("\n\n".to_owned())
}

/// The candidates that can answer in what the request asks for: text, or
/// images. `filterGeminiGenerateContentCandidatesStage`.
fn filter_candidates(
    services: &Services,
    candidates: Vec<GatewayModelCandidate>,
    payload: &Json,
) -> Result<Vec<GatewayModelCandidate>, OperationError> {
    let model = candidates
        .first()
        .map(|candidate| candidate.model.id.clone())
        .unwrap_or_default();
    let viable = candidates.into_iter().filter(|candidate| is_viable(candidate, payload));
    let viable: Vec<_> = viable.collect();
    if !viable.is_empty() {
        return Ok(viable);
    }
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    let message = if !wants_image_output(payload) {
        format!(
            "Model {model} is an image generation model; set generationConfig.responseModalities to include \"IMAGE\"."
        )
    } else {
        let what = if has_inline_input_images(payload) {
            "editing"
        } else {
            "generation"
        };
        format!("Model {model} does not support image {what} via the Gemini generateContent endpoint.")
    };
    Err(errors::gateway_error(400, &message, None))
}

/// `geminiGenerateContentTargetPicker.canServe`.
fn is_viable(candidate: &GatewayModelCandidate, payload: &Json) -> bool {
    let model = &candidate.model;
    if wants_image_output(payload) {
        let endpoint = match has_inline_input_images(payload) {
            true => ModelEndpoint::OpenaiImagesEdits,
            false => ModelEndpoint::OpenaiImagesGenerations,
        };
        let is_native = model.endpoints.has(ModelEndpoint::GeminiGenerateContent);
        return is_native || model.endpoints.has(endpoint);
    }
    model.supports_text_output() && pick_target(&TARGETS, model.endpoints).is_some()
}

/// `isGeminiOpenAIImageTarget`: whether the images come from an upstream that
/// has only OpenAI's image API.
fn is_made_by_openai(endpoints: ModelEndpoints, payload: &Json) -> bool {
    wants_image_output(payload) && !endpoints.has(ModelEndpoint::GeminiGenerateContent)
}

/// `suppressGeminiGenerateContentThoughtsStage`: a client that did not ask for
/// thoughts sees nothing of the empty ones that hold what a translation has to
/// carry.
struct WithoutThoughts;

impl Transform for WithoutThoughts {
    fn event(&mut self, mut event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if is_error_event(&event) {
            out.push(event);
            return Ok(());
        }
        let candidates = event
            .as_object_mut()
            .and_then(|event| event.get_mut("candidates")?.as_array_mut());
        if let Some(candidates) = candidates {
            candidates.retain_mut(|candidate| {
                let Some(candidate) = candidate.as_object_mut() else {
                    return true;
                };
                let content = candidate.get_mut("content").and_then(Json::as_object_mut);
                let Some(parts) = content.and_then(|content| content.get_mut("parts")?.as_array_mut()) else {
                    return true;
                };
                parts.retain(|part| part.get("thought").and_then(Json::as_bool) != Some(true));
                !parts.is_empty() || candidate.contains_key("finishReason")
            });
        }
        let has_candidates = event
            .get("candidates")
            .and_then(Json::as_array)
            .is_some_and(|all| !all.is_empty());
        let says = [
            "usageMetadata",
            "modelVersion",
            "responseId",
            "promptFeedback",
            "modelStatus",
        ];
        if has_candidates || says.iter().any(|name| event.get(name).is_some()) {
            out.push(event);
        }
        Ok(())
    }
}

/// Has the upstream answer in a protocol that it speaks.
async fn ask_target(attempt: Attempt<'_>, target_protocol: Protocol, payload: Json) -> Attempted<EventStream> {
    let own = Protocol::GeminiGenerateContent;
    if target_protocol == own {
        return Attempted::from(target(attempt, payload).await);
    }
    let thinking = payload
        .get("generationConfig")
        .and_then(|config| config.get("thinkingConfig"));
    let includes_thoughts = thinking.and_then(|thinking| thinking.get("includeThoughts")?.as_bool()) == Some(true);
    let mut attempted = call_translated(attempt, own, target_protocol, payload, errors::input_error).await;
    if !includes_thoughts {
        attempted.outcome = attempted.outcome.map(|ok| OperationOk {
            head: ok.head,
            body: transform(ok.body, WithoutThoughts),
        });
    }
    attempted
}

async fn respond(
    services: Services,
    headers: Arc<HttpHeaders>,
    model: String,
    payload: Json,
    wants_stream: bool,
) -> ClientReply {
    let errors = CandidateErrors {
        missing: &errors::missing_model,
        unsupported: &|model| errors::unsupported_model(model, "the Gemini generateContent endpoint"),
    };
    let is_served = |candidate: &GatewayModelCandidate| {
        let endpoints = candidate.model.endpoints;
        pick_target(&TARGETS, endpoints).is_some() || endpoints.has_image()
    };
    let candidates = resolve_candidates(&services, model, ModelKind::Generation, is_served, errors).await?;
    let candidates = filter_candidates(&services, candidates, &payload)?;
    let carriers = affinity::Carriers::read(&payload, &services.chat().affinity).map_err(OperationError::Internal)?;
    let candidates = select_candidates(candidates, &[], |candidate| carriers.rank(&payload, candidate));
    let candidates = candidates.map_err(|message| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        errors::routing_unavailable(&message)
    })?;
    let attempt = |candidate: GatewayModelCandidate| {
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
            let has_signatures = !is_made_by_openai(candidate.model.endpoints, &payload);
            let mut attempted = hosted_tools::ask(attempt, payload).await;
            if !has_signatures {
                return attempted;
            }
            attempted.outcome = attempted.outcome.map(|ok| OperationOk {
                head: ok.head,
                body: transform(ok.body, stamp::Stamp::new(services, &candidate)),
            });
            attempted
        }
    };
    let response = run_failover(&services, candidates, attempt).await;
    drop(payload);
    let OperationOk { head, body } = response?;
    let id = encode_base64url(&rand::random::<[u8; 16]>());
    let body: EventStream = Box::pin(body.map(move |event| event.map(|event| with_response_id(event, &id))));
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

fn with_response_id(mut event: Json, id: &str) -> Json {
    if !is_error_event(&event)
        && let Some(event) = event.as_object_mut()
    {
        event.set("responseId", id);
    }
    event
}

fn refuse(services: &Services, status: u16, message: &str) -> InboundResponse {
    if let Some(dump) = &services.dump {
        dump.gateway_error();
    }
    let (code, body) = gemini_rpc_error(status, message, None);
    json_response(code, body)
}

/// `parseGeminiGenerateContentUrl`: the model and the action, which are one
/// segment of the path. Google's SDKs repeat `models/` in it.
fn parse_action(path: &str) -> Result<(String, String), String> {
    let missing = || "Missing Gemini model action.".to_owned();
    let (_, segment) = path.split_once("/models/").ok_or_else(missing)?;
    if segment.is_empty() {
        return Err(missing());
    }
    let named = decode_uri_component(segment).unwrap_or_else(|| segment.to_owned());
    let unknown = || format!("Unknown Gemini model action: {named}");
    let (model, action) = named.rsplit_once(':').ok_or_else(unknown)?;
    let is_empty = model.is_empty() || action.is_empty();
    let model = model.strip_prefix("models/").unwrap_or(model);
    if is_empty || model.is_empty() {
        return Err(unknown());
    }
    Ok((model.to_owned(), action.to_owned()))
}

/// `parseGeminiJsonObjectBody`.
fn parse_body(body: HttpRequestBody) -> Result<Json, String> {
    let refused = |what| format!("Gemini generateContent request body must be {what}.");
    let HttpRequestBody::Json(mut body) = body else {
        return Err(refused("valid JSON"));
    };
    match body.as_object_mut() {
        Some(payload) => payload.shift_remove("model"),
        None => return Err(refused("a JSON object")),
    };
    Ok(body)
}

/// `geminiGenerateContentRoute`.
pub async fn gemini_generate_content(services: Services, request: InboundRequest) -> Result<InboundResponse> {
    let (model, action) = match parse_action(request.uri.path()) {
        Ok(named) => named,
        Err(message) => return Ok(refuse(&services, 404, &message)),
    };
    let wants_stream = match action.as_str() {
        "generateContent" => false,
        "streamGenerateContent" => true,
        "countTokens" => return count_tokens::count_tokens(services, model, request).await,
        _ => {
            let message = format!("Unknown Gemini model action: {action}");
            return Ok(refuse(&services, 404, &message));
        }
    };
    let payload = match parse_body(request.body) {
        Ok(payload) => payload,
        Err(message) => return Ok(refuse(&services, 400, &message)),
    };
    let response = Box::pin(respond(services.clone(), request.headers, model, payload, wants_stream));
    let reply = early_stream(
        &services,
        "geminiGenerateContent",
        wants_stream,
        response,
        errors::error_event,
    )
    .await;
    encode_reply(
        reply,
        services.dump.as_ref(),
        keep_alive(),
        || Encoder(services.dump.clone()),
        errors::render_error,
    )
}
