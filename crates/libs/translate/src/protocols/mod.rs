//! Each protocol as the client's (`source`) and as the upstream's (`target`).

mod anthropic_messages;
mod gemini_generate_content;
mod openai_chat_completions;
mod openai_responses;

pub(crate) use gemini_generate_content::{gemini_error_of_event, gemini_error_to_send, gemini_part_name};
pub(crate) use openai_chat_completions::chat_error_of_event;

use floway_json::{Json, JsonObject};
use floway_protocols::common::Frame;

use crate::compose::{Piece, Reading, ToolNames};
use crate::error::TranslateError;
use crate::ir::input::RequestHeader;
use crate::ir::output::Ir;
use crate::ir::unspill::Unspill;
use crate::round_trip::{LazySchema, SidecarOccurrence};
use crate::{EventWriter, Protocol, TranslateOptions};

/// The protocol of a client.
pub(crate) trait SourceProtocol: Sync {
    fn protocol(&self) -> Protocol;

    fn read<'p>(&self, payload: &'p Json) -> Result<Reading<'p>, TranslateError>;

    /// The texts of an assistant's turn that may be sidecars.
    fn sidecars<'t>(&self, turn: &'t Json) -> Vec<SidecarOccurrence<'t>>;

    /// What of a turn has to come back unchanged, as a sidecar of `version`
    /// authenticates it.
    fn digest_material(&self, turn: &Json, version: u8) -> Result<Json, TranslateError>;

    /// The texts and objects of a turn that its sidecar may refer to.
    fn replay_contents(&self, turn: &Json) -> Vec<Json>;

    /// The error's body, and its status where the protocol has its own.
    fn write_error(&self, error: &JsonObject, status: u16) -> (Option<u16>, Json);

    /// Writes the response to the client's `payload`.
    fn event_writer(&self, payload: &Json) -> Box<dyn EventWriter>;
}

/// What a target's reader has to know of the request.
#[derive(Debug, Clone, Default)]
pub(crate) struct ResponseContext {
    pub names: ToolNames,
    pub fallback_model: Option<String>,
}

/// The protocol of an upstream.
pub(crate) trait TargetProtocol: Sync {
    fn protocol(&self) -> Protocol;

    /// Where the protocol's assistant turn may hold spilled text.
    fn lazy_schema(&self) -> &'static LazySchema;

    fn unspill(&self) -> Unspill;

    fn write(
        &self,
        request: &mut RequestHeader,
        pieces: Vec<Piece>,
        options: &TranslateOptions<'_>,
    ) -> Result<(Json, ResponseContext), TranslateError>;

    fn event_reader(&self, context: &ResponseContext) -> Box<dyn EventReader>;

    /// `None` for a body that states no error of the protocol.
    fn read_error(&self, body: &Json) -> Option<JsonObject>;
}

/// Reads an upstream's stream into the state it adds up to.
pub(crate) trait EventReader: Send {
    fn frame(&mut self, ir: &mut Ir, frame: &Frame) -> Result<(), TranslateError>;

    /// The stream has ended, though the response has not.
    fn end(&mut self, ir: &mut Ir) -> Result<(), TranslateError>;
}

pub(crate) fn source(protocol: Protocol) -> &'static dyn SourceProtocol {
    match protocol {
        Protocol::AnthropicMessages => &anthropic_messages::Source,
        Protocol::OpenAiChatCompletions => &openai_chat_completions::Source,
        Protocol::OpenAiResponses => &openai_responses::Source,
        Protocol::GeminiGenerateContent => &gemini_generate_content::Source,
    }
}

pub(crate) fn target(protocol: Protocol) -> &'static dyn TargetProtocol {
    match protocol {
        Protocol::AnthropicMessages => &anthropic_messages::Target,
        Protocol::OpenAiChatCompletions => &openai_chat_completions::Target,
        Protocol::OpenAiResponses => &openai_responses::Target,
        Protocol::GeminiGenerateContent => &gemini_generate_content::Target,
    }
}
