//! Port of `as-target/{input-from,segmented-request}.ts`.

use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object};

use super::turn::kind;
use crate::compose::{Piece, Segment, segment};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, CallInput, ClientItem, CustomToolFormat, Document, DocumentPartContent,
    DocumentSource, Media, OutputFormat, OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind,
    ToolOutput, ToolResult, ToolSelector,
};
use crate::shared::{custom_tool, data_url, document, present, reasoning_effort_for_budget};

const UNKNOWN_BYTES: &str = "application/octet-stream";

fn audio_format(media_type: &str) -> Result<&'static str, TranslateError> {
    match media_type {
        "audio/wav" => Ok("wav"),
        "audio/mpeg" | "audio/mp3" => Ok("mp3"),
        _ => Err(TranslateError::input(format!(
            "Cannot translate audio MIME type '{media_type}' to OpenAI Chat Completions."
        ))),
    }
}

fn text_part(text: impl Into<Json>) -> Json {
    json!({ "type": "text", "text": text.into() })
}

fn image_part(media: &Media, detail: Option<&Json>) -> Result<Json, TranslateError> {
    let url = match media {
        Media::Url { url, .. } => url.clone(),
        Media::Data(data) if data_url::is_data_url(data) => data.clone(),
        Media::Data(data) => data_url::to_base64_data_url(UNKNOWN_BYTES, data),
        Media::Base64 { media_type, data } => {
            data_url::to_base64_data_url(media_type.as_deref().unwrap_or(UNKNOWN_BYTES), data)
        }
        Media::File(_) => {
            return Err(TranslateError::input(
                "Cannot translate file_id-only image content to OpenAI Chat Completions.",
            ));
        }
    };
    Ok(json!({ "type": "image_url", "image_url": json!({ "url": url, "detail"?: present(detail) }) }))
}

fn file_part(media: &Media, filename: Option<&Json>) -> Result<Json, TranslateError> {
    let filename = present(filename);
    let data = |data: Text| json!({ "file_data": data, "filename"?: filename });
    let file = match media {
        Media::File(file_id) => json!({ "file_id": file_id, "filename"?: filename }),
        Media::Data(bytes) => data(bytes.clone()),
        Media::Base64 {
            media_type: Some(media_type),
            data: bytes,
        } => data(data_url::to_base64_data_url(media_type, bytes)),
        Media::Base64 { data: bytes, .. } => data(bytes.clone()),
        Media::Url { .. } => {
            return Err(TranslateError::input(
                "Cannot translate a file URL to OpenAI Chat Completions.",
            ));
        }
    };
    Ok(json!({ "type": "file", "file": file }))
}

/// A document as text around its content.
fn document_parts(document: &Document, out: &mut Vec<Json>) -> Result<(), TranslateError> {
    out.push(text_part(document::opening(document)));
    match &document.source {
        DocumentSource::Media(media) => out.push(file_part(media, None)?),
        DocumentSource::Text { text, .. } => out.push(text_part(text.clone())),
        DocumentSource::Content(parts) => {
            for part in parts {
                out.push(match &part.content {
                    DocumentPartContent::Text { text, .. } => text_part(text.clone()),
                    DocumentPartContent::Image { image, transformations } => {
                        image_part(document::image(image, transformations.as_ref())?, None)?
                    }
                });
            }
        }
    }
    out.push(text_part(document::CLOSE_TAG));
    Ok(())
}

fn user_content(parts: &[Part]) -> Result<Json, TranslateError> {
    if let Some(text) = only_text(parts) {
        return Ok(text.into());
    }
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Text(text) => out.push(text_part(text.clone())),
            Part::Audio { media_type, data } => {
                let audio = json!({ "data": data.clone(), "format": audio_format(media_type)? });
                out.push(json!({ "type": "input_audio", "input_audio": audio }));
            }
            attachment => attach(attachment, &mut out)?,
        }
    }
    Ok(out.into())
}

/// The text of parts that are nothing else.
fn only_text(parts: &[Part]) -> Option<Text> {
    let texts = parts.iter().map(|part| match part {
        Part::Text(text) => Some(text),
        _ => None,
    });
    texts.collect::<Option<Vec<_>>>().map(Text::concat)
}

fn attach(part: &Part, out: &mut Vec<Json>) -> Result<(), TranslateError> {
    match part {
        Part::Image { image, detail } => out.push(image_part(image, detail.as_ref())?),
        Part::File { file, filename } => out.push(file_part(file, filename.as_ref())?),
        Part::Document(document) => document_parts(document, out)?,
        Part::Text(_) | Part::Audio { .. } => {}
    }
    Ok(())
}

/// The text of a tool's result. A `tool` message has nothing else, so images,
/// files and documents are `lifted` into a user's message after it.
///
/// <https://github.com/openai/openai-node/blob/61539248cbe04665de68a71e6fd878127ae4db87/src/resources/chat/completions/completions.ts#L1893-L1908>
/// <https://github.com/vercel/ai/blob/c093ee7458ccd5dada05d8461041e47c24ee55c0/packages/google/src/convert-to-google-messages.ts#L137-L180>
fn tool_result_text(result: &ToolResult, lifted: &mut Vec<Json>) -> Result<Text, TranslateError> {
    let parts = match &result.output {
        ToolOutput::Text(text) => return Ok(text.clone()),
        ToolOutput::Parts(parts) => parts,
    };
    let text = Text::concat(parts.iter().filter_map(|part| match part {
        Part::Text(text) => Some(text),
        _ => None,
    }));
    let has = |is_kind: fn(&Part) -> bool| parts.iter().any(is_kind);
    let noun = match (
        has(|part| matches!(part, Part::Image { .. })),
        has(|part| matches!(part, Part::File { .. })),
        has(|part| matches!(part, Part::Document(_))),
    ) {
        (false, false, false) => return Ok(text),
        (true, false, false) => "Image output",
        (false, true, false) => "File output",
        (false, false, true) => "Document output",
        _ => "Attachments",
    };
    let call_id = result.call_id.as_deref().unwrap_or_default();
    lifted.push(text_part(format!("{noun} from tool call {call_id}:")));
    parts.iter().try_for_each(|part| attach(part, lifted))?;
    Ok(if text.is_empty() {
        format!("{noun} is attached in the following user message.").into()
    } else {
        text
    })
}

fn assistant_message(items: &[AssistantItem]) -> Option<Json> {
    let (mut texts, mut refusals, mut reasoning) = (Vec::new(), Vec::new(), Vec::new());
    let mut calls = Vec::new();
    let mut has_message = false;
    for item in items {
        match item {
            AssistantItem::Message(parts) => {
                has_message = true;
                for part in parts {
                    match part {
                        AssistantPart::Text(text) => texts.push(text),
                        AssistantPart::Refusal(text) => refusals.push(text),
                    }
                }
            }
            AssistantItem::Reasoning { summary, content, .. } => {
                reasoning.extend(summary.iter().flatten());
                reasoning.extend(content.iter().flatten());
            }
            AssistantItem::Call(call) => {
                let (id, name) = (call.call_id.as_deref(), call.name.as_str());
                calls.push(match &call.input {
                    CallInput::Function(arguments) => {
                        let arguments = arguments.as_deref().unwrap_or("{}");
                        let function = json!({ "name": name, "arguments": arguments });
                        json!({ "id"?: id, "type": "function", "function": function })
                    }
                    CallInput::Custom(input) => {
                        let custom = json!({ "name": name, "input": input.clone() });
                        json!({ "id"?: id, "type": "custom", "custom": custom })
                    }
                });
            }
        }
    }
    let has_other = !calls.is_empty() || !reasoning.is_empty();
    if !has_message && !has_other {
        return None;
    }
    let joined = |texts: Vec<&Text>| Json::from(Text::concat(texts));
    Some(json!({
        "role": "assistant",
        "content": if texts.is_empty() && has_other { Json::Null } else { joined(texts) },
        "refusal"?: (!refusals.is_empty()).then(|| joined(refusals)),
        "reasoning_text"?: (!reasoning.is_empty()).then(|| joined(reasoning)),
        "tool_calls"?: (!calls.is_empty()).then_some(calls),
    }))
}

/// Results come right after the message whose calls they answer, so whatever
/// else is among them comes later.
/// <https://github.com/openai/openai-cookbook/blob/0aaed0f1d32f83a43732c9cc23283a037a801782/examples/How_to_call_functions_with_chat_models.ipynb#L879>
fn client_messages(items: &[ClientItem], messages: &mut Vec<Json>) -> Result<(), TranslateError> {
    let mut lifted = Vec::new();
    let mut trailing = Vec::new();
    for item in items {
        let (role, texts) = match item {
            ClientItem::ToolResult(result) => {
                let content = tool_result_text(result, &mut lifted)?;
                let answered = result.answered.as_ref();
                messages.push(match answered.filter(|call| call.legacy) {
                    // No message states an id for the call, only its name.
                    Some(call) => json!({ "role": "function", "name": call.name.as_str(), "content": content }),
                    None => json!({
                        "role": "tool",
                        "tool_call_id"?: result.call_id.as_deref(),
                        "content": content,
                    }),
                });
                continue;
            }
            ClientItem::User(parts) => {
                trailing.push(json!({ "role": "user", "content": user_content(parts)? }));
                continue;
            }
            ClientItem::System {
                developer: true,
                content,
            } => ("developer", content),
            ClientItem::Instruction(texts) | ClientItem::System { content: texts, .. } => ("system", texts),
        };
        let content: Json = match &texts[..] {
            [] => "".into(),
            [text] => text.clone().into(),
            texts => texts.iter().cloned().map(text_part).collect::<Vec<_>>().into(),
        };
        trailing.push(json!({ "role": role, "content": content }));
    }
    if !lifted.is_empty() {
        messages.push(json!({ "role": "user", "content": lifted }));
    }
    messages.append(&mut trailing);
    Ok(())
}

/// OpenAI rejects an object's schema without `properties`.
fn parameters(schema: &Json) -> Json {
    match schema {
        Json::Object(object) if kind(schema) == "object" && !object.contains_key("properties") => {
            json!({ ..object, "properties": json!({}) })
        }
        schema => schema.clone(),
    }
}

fn tool(tool: &Tool) -> Result<Json, TranslateError> {
    let (name, description) = (tool.selector.name.as_str(), tool.description.as_ref());
    if tool.selector.kind == ToolKind::Function {
        let function = json!({
            "name": name,
            "description"?: description,
            "parameters"?: tool.parameters.as_ref().map(parameters),
            "strict"?: tool.strict.as_ref(),
        });
        return Ok(json!({ "type": "function", "function": function }));
    }
    let format = custom_tool::require_known(tool.format.as_ref())?.map(|format| match format {
        CustomToolFormat::Grammar { definition, syntax } => {
            let grammar = json!({ "definition": definition.as_str(), "syntax": syntax.as_str() });
            json!({ "type": "grammar", "grammar": grammar })
        }
        _ => json!({ "type": "text" }),
    });
    let custom = json!({ "name": name, "description"?: description, "format"?: format });
    Ok(json!({ "type": "custom", "custom": custom }))
}

fn named_tool(selector: &ToolSelector) -> Json {
    let name = json!({ "name": selector.name.as_str() });
    match selector.kind {
        ToolKind::Function => json!({ "type": "function", "function": name }),
        ToolKind::Custom => json!({ "type": "custom", "custom": name }),
    }
}

fn tool_choice(choice: &ToolChoice) -> Json {
    match choice {
        ToolChoice::Auto => "auto".into(),
        ToolChoice::None => "none".into(),
        ToolChoice::Required => "required".into(),
        ToolChoice::Tool(selector) => named_tool(selector),
        ToolChoice::Allowed { required, tools } => {
            let allowed = json!({
                "mode": if *required { "required" } else { "auto" },
                "tools": tools.iter().map(named_tool).collect::<Vec<_>>(),
            });
            json!({ "type": "allowed_tools", "allowed_tools": allowed })
        }
    }
}

fn response_format(format: &OutputFormat) -> Json {
    match &format.kind {
        OutputFormatKind::Named(name) => json!({ "type": name.as_str() }),
        OutputFormatKind::JsonSchema => {
            let schema = json!({
                "name": present(format.name.as_ref()).cloned().unwrap_or_else(|| "response".into()),
                "description"?: format.description.as_ref(),
                "schema"?: format.schema.as_ref(),
                "strict"?: format.strict.as_ref(),
            });
            json!({ "type": "json_schema", "json_schema": schema })
        }
    }
}

fn settings_object(settings: &Settings) -> JsonObject {
    // A budget stands for an effort only where the client states none.
    let budget = settings.reasoning_budget.as_ref().and_then(Json::as_f64);
    let effort = present(settings.reasoning_effort.as_ref()).cloned();
    let effort = effort.or_else(|| budget.map(|budget| reasoning_effort_for_budget(budget).into()));
    json_object! {
        // OpenAI's name for what was `max_tokens`. Upstreams reject both, and
        // one that knows only the old name gets it from its own provider.
        // https://github.com/openai/openai-node/blob/61539248cbe04665de68a71e6fd878127ae4db87/src/resources/chat/completions/completions.ts
        "max_completion_tokens"?: settings
            .max_output_tokens
            .as_ref()
            .or(settings.max_visible_output_tokens.as_ref()),
        "temperature"?: settings.temperature.as_ref(),
        "top_p"?: settings.top_p.as_ref(),
        "stop"?: settings.stop.clone(),
        "seed"?: settings.seed.as_ref(),
        "metadata"?: settings.metadata.as_ref(),
        "store"?: settings.store.as_ref(),
        "service_tier"?: settings.service_tier.as_ref(),
        "parallel_tool_calls"?: present(settings.parallel_tool_calls.as_ref()),
        "reasoning_effort"?: effort,
        "prompt_cache_key"?: settings.prompt_cache_key.as_ref(),
        "prompt_cache_retention"?: settings.prompt_cache_retention.as_ref(),
        "prompt_cache_options"?: settings.prompt_cache_options.as_ref(),
        "safety_identifier"?: settings.safety_identifier.as_ref(),
        "user"?: settings.user.as_ref(),
        "logprobs"?: settings.logprobs.as_ref(),
        "top_logprobs"?: settings.top_logprobs.as_ref(),
        "verbosity"?: settings.verbosity.as_ref(),
        "n"?: settings.choice_count.as_ref(),
        "presence_penalty"?: settings.presence_penalty.as_ref(),
        "frequency_penalty"?: settings.frequency_penalty.as_ref(),
        "response_format"?: settings.output_format.as_ref().map(response_format),
    }
}

/// `openaiChatCompletionsPayloadFromSegments`. The protocol has no field for
/// instructions, so they stay messages.
pub(super) fn write(request: &RequestHeader, pieces: Vec<Piece>) -> Result<Json, TranslateError> {
    let mut messages = Vec::new();
    for segment in segment(pieces) {
        match segment {
            Segment::Restored(turn) => messages.push(turn),
            Segment::Turns { turns, .. } => {
                for turn in &turns {
                    match turn {
                        Piece::Assistant(items) => messages.extend(assistant_message(items)),
                        Piece::Client(items) => client_messages(items, &mut messages)?,
                        Piece::Restored(_) => {}
                    }
                }
            }
        }
    }

    let mut payload = settings_object(&request.settings);
    payload.set("stream", request.settings.require_streaming()?);
    // vLLM states the usage so far in every chunk if asked.
    // https://github.com/vllm-project/vllm/blob/d5f0a6e829faa69d1db289bf62b14dae136c02b2/vllm/entrypoints/generate/base/protocol.py#L241-L243
    payload.set(
        "stream_options",
        json!({ "include_usage": true, "continuous_usage_stats": true }),
    );
    if !request.tools.is_empty() {
        payload.set("tools", request.tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?);
    }
    let choice = request.tool_choice.as_ref();
    if let Some(choice) = choice.filter(|choice| !request.tools.is_empty() || **choice == ToolChoice::Required) {
        payload.set("tool_choice", tool_choice(choice));
    }
    payload.set("messages", messages);
    Ok(payload.into())
}
