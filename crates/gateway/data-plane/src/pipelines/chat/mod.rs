//! The four protocols that generate text. Port of `pipelines/chat`.
//!
//! A request goes to upstreams that speak its own protocol, or in another one
//! that they do. So each protocol has a route, which reads requests and writes
//! responses, and a *target*, which has an upstream answer.

pub mod affinity;
pub mod alias_rules;
pub mod anthropic_messages;
pub mod completeness;
pub mod count_tokens;
pub mod first_output;
pub mod gemini_generate_content;
pub mod opaque_json;
pub mod openai_chat_completions;
pub mod openai_responses;
pub mod serialize;
pub mod sidecar;

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_http::HttpHeaders;
use floway_json::{Json, ObjectExt};
use floway_protocols::common::Frame;
use floway_translate::lowering::StreamRestorer;
use floway_translate::{
    Ambient, EventTranslator, InputError, TranslateError, TranslateOptions, Translation, translate,
};
use floway_upstream_runtime::ops::{
    EventStream, MessagesRequest, OperationOk, OperationResult, ResponsesAction, ResponsesRequest,
};
use floway_upstream_runtime::{OperationError, StreamFailure};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints, ModelKind};

pub use floway_translate::Protocol;

use affinity::{AffinityCodec, AffinityIdentity, Ranking, select_candidates};
use sidecar::{SidecarDomain, Sidecars};

use super::common::translation::translate_upstream_error;
use super::common::{
    Attempted, CandidateErrors, Services, Transform, TranslationRecord, resolve_candidates, transform,
};

/// What seals the state that the clients of an API key carry.
pub struct ChatCodecs {
    pub affinity: AffinityCodec,
    pub sidecars: Sidecars,
}

impl ChatCodecs {
    pub fn new(server_secret: &str) -> Result<Self> {
        Ok(Self {
            affinity: AffinityCodec::new(server_secret)?,
            sidecars: Sidecars::new(server_secret)?,
        })
    }
}

fn endpoint(protocol: Protocol) -> ModelEndpoint {
    match protocol {
        Protocol::OpenAiChatCompletions => ModelEndpoint::OpenaiChatCompletions,
        Protocol::OpenAiResponses => ModelEndpoint::OpenaiResponses,
        Protocol::AnthropicMessages => ModelEndpoint::AnthropicMessages,
        Protocol::GeminiGenerateContent => ModelEndpoint::GeminiGenerateContent,
    }
}

fn target_api(protocol: Protocol) -> DumpTargetApi {
    match protocol {
        Protocol::OpenAiChatCompletions => DumpTargetApi::OpenAIChatCompletions,
        Protocol::OpenAiResponses => DumpTargetApi::OpenAIResponses,
        Protocol::AnthropicMessages => DumpTargetApi::AnthropicMessages,
        Protocol::GeminiGenerateContent => DumpTargetApi::GeminiGenerateContent,
    }
}

/// `chatTargetPicker`: the first of `preference` that a model is served in.
pub fn pick_target(preference: &[Protocol], endpoints: ModelEndpoints) -> Option<Protocol> {
    let mut preference = preference.iter().copied();
    preference.find(|protocol| endpoints.has(endpoint(*protocol)))
}

/// The candidates for a request that generates text, the ones that suit what
/// its client carries first. What it carries may only mean something to the
/// `required` ones.
pub async fn affine_candidates(
    services: &Services,
    model: String,
    targets: &'static [Protocol],
    errors: CandidateErrors,
    required: &[&AffinityIdentity],
    rank: impl Fn(&GatewayModelCandidate) -> Ranking,
    unavailable: fn(&str) -> OperationError,
) -> Result<Vec<GatewayModelCandidate>, OperationError> {
    let is_served = |candidate: &GatewayModelCandidate| {
        let model = &candidate.model;
        model.supports_text_output() && pick_target(targets, model.endpoints).is_some()
    };
    let candidates = resolve_candidates(services, model, ModelKind::Generation, is_served, errors).await?;
    select_candidates(candidates, required, rank).map_err(|message| {
        if let Some(dump) = &services.dump {
            dump.gateway_error();
        }
        unavailable(&message)
    })
}

/// One attempt at one upstream.
#[derive(Clone, Copy)]
pub struct Attempt<'a> {
    pub services: &'a Services,
    pub candidate: &'a GatewayModelCandidate,
    /// Those of the client.
    pub headers: &'a Arc<HttpHeaders>,
}

pub const AMBIENT: Ambient = Ambient {
    random: |bytes| rand::fill(bytes),
};

/// A payload for the upstream, in a protocol of its own.
async fn call_target(attempt: Attempt<'_>, target: Protocol, payload: Json) -> OperationResult<EventStream> {
    match target {
        Protocol::OpenAiChatCompletions => openai_chat_completions::target(attempt, payload).await,
        Protocol::AnthropicMessages => {
            let request = MessagesRequest {
                payload,
                anthropic_beta: Vec::new(),
            };
            anthropic_messages::target(attempt, request).await
        }
        Protocol::GeminiGenerateContent => gemini_generate_content::target(attempt, payload).await,
        Protocol::OpenAiResponses => {
            let request = ResponsesRequest {
                payload,
                action: ResponsesAction::Generate,
            };
            openai_responses::target(attempt, request).await
        }
    }
}

/// `restoreLoweredStream`: what a client called tools by.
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

/// `bridgeTranslatedStream`.
struct Bridge {
    services: Services,
    events: EventTranslator,
    frames: Vec<Frame>,
}

impl Bridge {
    /// Passes the events on that were made, whether or not making more failed.
    fn pass(&mut self, made: Result<(), TranslateError>, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        out.extend(self.frames.drain(..).filter_map(|frame| match frame {
            Frame::Event(event) => Some(event),
            Frame::Done => None,
        }));
        made.map_err(|error| StreamFailure::Internal(error.into()))
    }

    fn accept(&mut self, frame: &Frame, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        if let Some(dump) = &self.services.dump {
            dump.upstream_frame(frame);
        }
        let made = self.events.accept(frame, &mut self.frames);
        self.pass(made, out)
    }
}

impl Transform for Bridge {
    fn event(&mut self, event: Json, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.accept(&Frame::Event(event), out)
    }

    fn end(&mut self, out: &mut Vec<Json>) -> Result<(), StreamFailure> {
        self.accept(&Frame::Done, out)?;
        let made = self.events.finish(&mut self.frames);
        self.pass(made, out)
    }

    fn is_finished(&self) -> bool {
        self.events.is_finished()
    }
}

/// Restates `payload` for an upstream of another protocol. `refuse` tells the
/// client of a request that the other protocol cannot state.
async fn translated(
    attempt: Attempt<'_>,
    source: Protocol,
    target: Protocol,
    payload: Json,
    fallback_max_output_tokens: Option<u64>,
    refuse: fn(InputError) -> OperationError,
) -> Result<Translation, OperationError> {
    let sidecar_codec = attempt
        .services
        .chat()
        .sidecars
        .codec(SidecarDomain::TranslatedAssistantTurn);
    let fallback_model = Some(attempt.candidate.model.id.clone());
    let stated = payload.clone();
    let translation = attempt.services.with_files(&payload, move |files| {
        let options = TranslateOptions {
            sidecar_codec,
            files,
            fallback_max_output_tokens,
            fallback_model,
            ambient: AMBIENT,
        };
        translate(source, target, &stated, &options)
    });
    translation.await.map_err(|error| match error {
        TranslateError::Input(error) => refuse(error),
        error => OperationError::Internal(error.into()),
    })
}

/// The limit for a protocol that has to have one.
fn max_output_tokens(candidate: &GatewayModelCandidate) -> Option<u64> {
    let limit = candidate.model.limits.max_output_tokens;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a limit is a positive integer"
    )]
    limit.map(|limit| limit as u64)
}

/// `executePairwiseTranslation`: has an upstream of another protocol answer.
pub async fn call_translated(
    attempt: Attempt<'_>,
    source: Protocol,
    target: Protocol,
    mut payload: Json,
    refuse: fn(InputError) -> OperationError,
) -> Attempted<EventStream> {
    let Attempt {
        services, candidate, ..
    } = attempt;
    if source != Protocol::GeminiGenerateContent
        && let Some(payload) = payload.as_object_mut()
    {
        payload.set("stream", true);
    }
    let limit = max_output_tokens(candidate);
    let mut translation = match translated(attempt, source, target, payload, limit, refuse).await {
        Ok(translation) => translation,
        Err(error) => return Attempted::from(Err(error)),
    };
    let request = std::mem::replace(&mut translation.payload, Json::Null);
    let target_api = target_api(target);
    match Box::pin(call_target(attempt, target, request)).await {
        Ok(OperationOk { head, body }) => {
            let bridge = Bridge {
                services: services.clone(),
                events: translation.events(services.repo().now_ms() / 1000),
                frames: Vec::new(),
            };
            Attempted {
                outcome: Ok(OperationOk {
                    head,
                    body: transform(body, bridge),
                }),
                translation: Some(TranslationRecord {
                    target_api,
                    error: None,
                }),
            }
        }
        Err(error) => translate_upstream_error(error, target_api, |status, body| translation.error(status, body), None),
    }
}
