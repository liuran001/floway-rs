//! The four protocols that generate text. Port of `pipelines/chat`.
//!
//! A request goes to upstreams that speak its own protocol, or in another one
//! that they do. So each protocol has a route, which reads requests and writes
//! responses, and a *target*, which has an upstream answer.

pub mod affinity;
pub mod alias_rules;
pub mod completeness;
pub mod first_output;
pub mod openai_chat_completions;
pub mod serialize;
pub mod sidecar;

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_catalog::GatewayModelCandidate;
use floway_gateway_contracts::dump::DumpTargetApi;
use floway_http::HttpHeaders;
use floway_json::Json;
use floway_protocols::common::Frame;
use floway_translate::{Ambient, EventTranslator, InputError, TranslateError, TranslateOptions, translate};
use floway_upstream_runtime::ops::{EventStream, OperationOk, OperationResult};
use floway_upstream_runtime::{OperationError, StreamFailure};
use floway_upstream_shared::endpoints::{ModelEndpoint, ModelEndpoints};

pub use floway_translate::Protocol;

use affinity::AffinityCodec;
use sidecar::{SidecarDomain, Sidecars};

use super::common::translation::translate_upstream_error;
use super::common::{Attempted, Services, Transform, TranslationRecord, transform};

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
        Protocol::OpenAiResponses | Protocol::AnthropicMessages | Protocol::GeminiGenerateContent => {
            let message = format!("The target of {} is not served yet", target.name());
            Err(OperationError::Internal(anyhow::anyhow!(message)))
        }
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

/// `executePairwiseTranslation`: has an upstream of another protocol answer.
/// `refuse` tells the client of a request that the other protocol cannot
/// state.
pub async fn call_translated(
    attempt: Attempt<'_>,
    source: Protocol,
    target: Protocol,
    payload: Json,
    refuse: fn(InputError) -> OperationError,
) -> Attempted<EventStream> {
    let Attempt {
        services, candidate, ..
    } = attempt;
    let model = &candidate.model;
    let sidecar_codec = services.chat().sidecars.codec(SidecarDomain::TranslatedAssistantTurn);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a limit is a positive integer"
    )]
    let fallback_max_output_tokens = model.limits.max_output_tokens.map(|limit| limit as u64);
    let fallback_model = Some(model.id.clone());
    let stated = payload.clone();
    let translation = services.with_files(&payload, move |files| {
        let options = TranslateOptions {
            sidecar_codec,
            files,
            fallback_max_output_tokens,
            fallback_model,
            ambient: AMBIENT,
        };
        translate(source, target, &stated, &options)
    });
    let mut translation = match translation.await {
        Ok(translation) => translation,
        Err(TranslateError::Input(error)) => return Attempted::from(Err(refuse(error))),
        Err(error) => return Attempted::from(Err(OperationError::Internal(error.into()))),
    };
    drop(payload);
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
