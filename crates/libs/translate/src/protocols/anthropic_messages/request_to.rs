//! Port of `as-target/{input-from,segmented-request,cache-breakpoints}.ts`.

use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object, parse};
use floway_protocols::anthropic_messages::FALLBACK_MAX_TOKENS;
use floway_protocols::common::is_fast_service_tier;

use super::turn::kind;
use crate::compose::{Piece, Segment, segment};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, CallInput, ClientItem, Document, DocumentPartContent, DocumentSource, Media,
    OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind, ToolOutput,
};
use crate::shared::{custom_tool, data_url, present};

fn image_source(media: &Media) -> Result<Json, TranslateError> {
    if let Media::Url { url, .. } = media
        && !data_url::is_data_url(url)
    {
        let scheme = data_url::url_scheme(url);
        if scheme != "http" && scheme != "https" {
            let url = match url {
                Text::Inline(url) => url,
                Text::Lazy(_) => "<lazy-text>",
            };
            return Err(TranslateError::input(format!(
                "Messages image input requires an http or https URL, got '{url}'."
            )));
        }
    }
    media_source(media)
}

/// The bytes of a data URL are stated as such. Bytes need a type, so those
/// without one get the generic one.
fn media_source(media: &Media) -> Result<Json, TranslateError> {
    let base64 = |media_type: Option<&str>, data: &Text| {
        json!({
            "type": "base64",
            "media_type": media_type.unwrap_or("application/octet-stream"),
            "data": data.clone(),
        })
    };
    let data_url = |url: &Text| {
        let inline = data_url::parse(url)?;
        Ok(base64(inline.media_type.as_deref(), &inline.data))
    };
    match media {
        Media::File(file_id) => Ok(json!({ "type": "file", "file_id": file_id })),
        Media::Url { url, .. } if data_url::is_data_url(url) => data_url(url),
        Media::Url { url, .. } => Ok(json!({ "type": "url", "url": url.clone() })),
        Media::Data(data) if data_url::is_data_url(data) => data_url(data),
        Media::Data(data) => Ok(base64(None, data)),
        Media::Base64 { media_type, data } => Ok(base64(media_type.as_deref(), data)),
    }
}

fn image_block(media: &Media) -> Result<Json, TranslateError> {
    Ok(json!({ "type": "image", "source": image_source(media)? }))
}

fn media_document(media: &Media) -> Result<Json, TranslateError> {
    Ok(json!({ "type": "document", "source": media_source(media)? }))
}

fn document_block(document: &Document) -> Result<Json, TranslateError> {
    let source = match &document.source {
        DocumentSource::Media(media) => media_source(media)?,
        DocumentSource::Text { media_type, text } => {
            json!({ "type": "text", "media_type": media_type, "data": text.clone() })
        }
        DocumentSource::Content(parts) => {
            let mut content = Vec::with_capacity(parts.len());
            for part in parts {
                let cache_control = part.cache_control.as_ref();
                content.push(match &part.content {
                    DocumentPartContent::Text { text, citations } => json!({
                        "type": "text",
                        "text": text.clone(),
                        "citations"?: citations.as_ref(),
                        "cache_control"?: cache_control,
                    }),
                    DocumentPartContent::Image { image, transformations } => json!({
                        "type": "image",
                        "source": image_source(image)?,
                        "transformations"?: transformations.as_ref(),
                        "cache_control"?: cache_control,
                    }),
                });
            }
            json!({ "type": "content", "content": content })
        }
    };
    Ok(json!({
        "type": "document",
        "source": source,
        "title"?: document.title.as_ref(),
        "context"?: document.context.as_ref(),
        "citations"?: document.citations.as_ref(),
        "cache_control"?: document.cache_control.as_ref(),
    }))
}

fn text_block(text: &Text) -> Json {
    json!({ "type": "text", "text": text.clone() })
}

fn client_block(part: &Part) -> Result<Json, TranslateError> {
    match part {
        Part::Text(text) => Ok(text_block(text)),
        Part::Image { image, .. } => image_block(image),
        Part::File { file, .. } => media_document(file),
        Part::Document(document) => document_block(document),
        Part::Audio { media_type, .. } => Err(TranslateError::input(format!(
            "Cannot translate an audio part of MIME type '{media_type}' to Anthropic Messages."
        ))),
    }
}

fn client_blocks(parts: &[Part]) -> Result<Vec<Json>, TranslateError> {
    parts.iter().map(client_block).collect()
}

fn assistant_blocks(items: &[AssistantItem]) -> Vec<Json> {
    let mut blocks = Vec::new();
    for item in items {
        match item {
            // A message without content is still a message, and has a block.
            AssistantItem::Message(parts) if parts.is_empty() => blocks.push(text_block(&"".into())),
            AssistantItem::Message(parts) => blocks.extend(parts.iter().map(|part| match part {
                AssistantPart::Text(text) | AssistantPart::Refusal(text) => text_block(text),
            })),
            AssistantItem::Reasoning { summary: None, .. } => {}
            AssistantItem::Reasoning {
                summary: Some(summary), ..
            } => blocks.push(json!({ "type": "thinking", "thinking": Text::concat(summary), "signature": "" })),
            AssistantItem::Call(call) => {
                let input = match &call.input {
                    CallInput::Function(None) => json!({}),
                    // Any JSON will do. Other text is kept for the model to see.
                    CallInput::Function(Some(arguments)) => {
                        parse(arguments).unwrap_or_else(|_| json!({ "raw_arguments": arguments.as_str() }))
                    }
                    CallInput::Custom(input) => json!({ "input": input.clone() }),
                };
                blocks.push(json!({
                    "type": "tool_use",
                    "id"?: call.call_id.as_deref(),
                    "name": call.name.as_str(),
                    "input": input,
                }));
            }
        }
    }
    blocks
}

fn tool(tool: &Tool) -> Result<Json, TranslateError> {
    let is_function = tool.selector.kind == ToolKind::Function;
    let schema = match present(tool.parameters.as_ref()) {
        _ if !is_function => custom_tool::input_schema(tool.format.as_ref())?,
        Some(parameters) => parameters.clone(),
        None => json!({ "type": "object", "properties": json!({}) }),
    };
    if kind(&schema) != "object" {
        return Err(TranslateError::input(
            "Anthropic Messages function tools require an object input schema.",
        ));
    }
    Ok(json!({
        "type": "custom",
        "name": tool.selector.name.as_str(),
        "description"?: tool.description.as_ref(),
        "input_schema": schema,
        "strict"?: tool.strict.as_ref().filter(|_| is_function),
    }))
}

fn tool_choice(choice: Option<&ToolChoice>, tools: &[Tool]) -> Result<Option<JsonObject>, TranslateError> {
    let simple = |kind: &str| Ok(Some(json_object! { "type": kind }));
    let named = |name: &str| Ok(Some(json_object! { "type": "tool", "name": name }));
    match choice {
        None => Ok(None),
        Some(ToolChoice::Auto) => simple("auto"),
        Some(ToolChoice::None) => simple("none"),
        Some(ToolChoice::Required) => simple("any"),
        Some(ToolChoice::Allowed { required: false, .. }) if tools.is_empty() => simple("none"),
        Some(_) if tools.is_empty() => Ok(None),
        Some(ToolChoice::Tool(selector)) => named(&selector.name),
        Some(ToolChoice::Allowed {
            required,
            tools: allowed,
        }) => match (required, &allowed[..]) {
            (true, [only]) => named(&only.name),
            (false, []) => simple("none"),
            _ if tools.iter().all(|tool| {
                let is_allowed = |selector: &crate::ir::input::ToolSelector| {
                    selector.kind == tool.selector.kind && selector.name == tool.selector.name
                };
                allowed.iter().any(is_allowed)
            }) =>
            {
                simple(if *required { "any" } else { "auto" })
            }
            _ => Err(TranslateError::input(format!(
                "Anthropic Messages cannot express an allowed_tools {} subset of {} tools.",
                if *required { "required" } else { "auto" },
                allowed.len()
            ))),
        },
    }
}

#[derive(Default)]
struct Conversation {
    system: Vec<Json>,
    messages: Vec<Message>,
}

enum Message {
    /// The target's own, which stays as it is.
    Restored(Json),
    Written {
        role: &'static str,
        content: Content,
    },
}

enum Content {
    Text(Text),
    Blocks(Vec<Json>),
}

/// The only block, if it is text.
fn only_text(blocks: &[Json]) -> Option<&Text> {
    match blocks {
        [block] if kind(block) == "text" => block.get("text").and_then(Json::as_text),
        _ => None,
    }
}

impl Conversation {
    /// Instructions and system messages the conversation opens with go to its
    /// `system` field, and later ones stay where they are.
    fn turns(&mut self, turns: &[Piece], leading: bool) -> Result<(), TranslateError> {
        let mut hoisting = leading;
        for turn in turns {
            match turn {
                Piece::Assistant(items) => {
                    hoisting = false;
                    let blocks = assistant_blocks(items);
                    if blocks.is_empty() {
                        continue;
                    }
                    self.messages.push(Message::Written {
                        role: "assistant",
                        content: match only_text(&blocks) {
                            Some(text) if text.is_empty() => Content::Text("".into()),
                            _ => Content::Blocks(blocks),
                        },
                    });
                }
                Piece::Client(items) => self.client(items, &mut hoisting)?,
                Piece::Restored(_) => {}
            }
        }
        Ok(())
    }

    fn client(&mut self, items: &[ClientItem], hoisting: &mut bool) -> Result<(), TranslateError> {
        let mut results = Vec::new();
        let mut tail = Vec::<(&'static str, Vec<Json>)>::new();
        for item in items {
            match item {
                ClientItem::Instruction(texts) | ClientItem::System { content: texts, .. } => {
                    let blocks = texts.iter().map(text_block);
                    if *hoisting {
                        self.system.extend(blocks);
                        *hoisting = !matches!(item, ClientItem::Instruction(_));
                    } else {
                        tail.push(("system", blocks.collect()));
                    }
                }
                ClientItem::ToolResult(result) => {
                    *hoisting = false;
                    let content = match &result.output {
                        ToolOutput::Text(text) => text.clone().into(),
                        ToolOutput::Parts(parts) if parts.is_empty() => "".into(),
                        ToolOutput::Parts(parts) => client_blocks(parts)?.into(),
                    };
                    let content: Json = content;
                    results.push(json!({
                        "type": "tool_result",
                        "tool_use_id"?: result.call_id.as_deref(),
                        "content": content,
                        "is_error"?: result.is_error.filter(|is_error| *is_error),
                    }));
                }
                ClientItem::User(parts) => {
                    *hoisting = false;
                    let mut blocks = client_blocks(parts)?;
                    if blocks.is_empty() {
                        blocks.push(text_block(&"".into()));
                    }
                    match tail.last_mut() {
                        Some(("user", previous)) => previous.extend(blocks),
                        _ => tail.push(("user", blocks)),
                    }
                }
            }
        }
        // Results come first in the message after their calls.
        // https://platform.claude.com/docs/en/agents-and-tools/tool-use/handle-tool-calls
        if !results.is_empty() {
            match tail.first_mut() {
                Some(("user", blocks)) => {
                    blocks.splice(..0, results);
                }
                _ => tail.insert(0, ("user", results)),
            }
        }
        for (role, blocks) in tail {
            let content = match only_text(&blocks) {
                Some(text) if role == "user" => Content::Text(text.clone()),
                None if blocks.is_empty() => Content::Text("".into()),
                _ => Content::Blocks(blocks),
            };
            self.messages.push(Message::Written { role, content });
        }
        Ok(())
    }

    /// `applyLastMessageCacheBreakpoint`.
    fn mark_last_message(&mut self) {
        for message in self.messages.iter_mut().rev() {
            let Message::Written { content, .. } = message else {
                continue;
            };
            match content {
                Content::Text(text) => {
                    let mut block = text_block(text);
                    mark(&mut block);
                    *content = Content::Blocks(vec![block]);
                    return;
                }
                Content::Blocks(blocks) => {
                    let is_cacheable =
                        |block: &&mut Json| matches!(kind(block), "text" | "image" | "tool_use" | "tool_result");
                    if let Some(block) = blocks.iter_mut().rev().find(is_cacheable) {
                        return mark(block);
                    }
                }
            }
        }
    }
}

impl Message {
    fn into_json(self) -> Json {
        match self {
            Self::Restored(turn) => turn,
            Self::Written { role, content } => json!({
                "role": role,
                "content": match content {
                    Content::Text(text) => Json::Text(text),
                    Content::Blocks(blocks) => blocks.into(),
                },
            }),
        }
    }
}

/// Asks for the prompt up to and with this block to be cached. A translated
/// request does so for its instructions, its tools and its last message, which
/// leaves one of the four allowed places to others.
/// <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
fn mark(block: &mut Json) {
    if let Some(block) = block.as_object_mut() {
        block.set("cache_control", json!({ "type": "ephemeral" }));
    }
}

fn settings_object(settings: &Settings, max_tokens: Option<&Json>) -> JsonObject {
    let is = |value: Option<&Json>, text: &str| value.and_then(Json::as_str) == Some(text);
    let format = settings
        .output_format
        .as_ref()
        .filter(|format| format.kind == OutputFormatKind::JsonSchema);
    let format = format
        .and_then(|format| format.schema.as_ref())
        .map(|schema| json!({ "type": "json_schema", "schema": schema }));

    // How to think and how hard to try are apart here.
    // https://platform.claude.com/docs/en/build-with-claude/effort
    let effort = settings.reasoning_effort.as_ref();
    let thinking = match &settings.reasoning_budget {
        _ if settings.reasoning_budget_dynamic => Some(json!({ "type": "adaptive" })),
        Some(budget) if budget.as_f64() == Some(0.0) => Some(json!({ "type": "disabled" })),
        Some(budget) => Some(json!({ "type": "enabled", "budget_tokens": budget })),
        None => is(effort, "none").then(|| json!({ "type": "disabled" })),
    };
    let output_config = json_object! {
        "effort"?: effort.filter(|effort| !is(Some(effort), "none")),
        "format"?: format,
    };
    let tier = present(settings.service_tier.as_ref());
    // https://docs.claude.com/en/build-with-claude/fast-mode
    let is_fast = is_fast_service_tier(tier.and_then(Json::as_str));
    json_object! {
        "max_tokens"?: max_tokens,
        "temperature"?: present(settings.temperature.as_ref()),
        "top_p"?: present(settings.top_p.as_ref()),
        "top_k"?: settings.top_k.as_ref(),
        "stop_sequences"?: settings.stop.clone(),
        "thinking"?: thinking,
        "output_config"?: (!output_config.is_empty()).then_some(output_config),
        "speed"?: is_fast.then_some("fast"),
        "service_tier"?: tier.filter(|_| !is_fast),
    }
}

/// `anthropicMessagesHeaderFromIR`.
fn header(request: &RequestHeader, fallback_max_tokens: Option<u64>) -> Result<JsonObject, TranslateError> {
    let settings = &request.settings;
    let max_tokens = present(settings.max_output_tokens.as_ref());
    let max_tokens = max_tokens.or_else(|| present(settings.max_visible_output_tokens.as_ref()));
    let mut out = settings_object(settings, max_tokens);
    if max_tokens.is_none() {
        out.set("max_tokens", fallback_max_tokens.unwrap_or(FALLBACK_MAX_TOKENS.into()));
    }

    let mut choice = tool_choice(request.tool_choice.as_ref(), &request.tools)?;
    let parallel = present(settings.parallel_tool_calls.as_ref()).filter(|_| !request.tools.is_empty());
    if let Some(parallel) = parallel {
        let choice = choice.get_or_insert_with(|| json_object! { "type": "auto" });
        if choice.get("type").and_then(Json::as_str) != Some("none") {
            choice.set("disable_parallel_tool_use", !parallel.is_truthy());
        }
    }
    out.set("stream", settings.require_streaming()?);
    if !request.tools.is_empty() {
        let mut tools = request.tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?;
        if let Some(last) = tools.last_mut() {
            mark(last);
        }
        out.set("tools", tools);
    }
    if let Some(choice) = choice {
        out.set("tool_choice", choice);
    }
    Ok(out)
}

/// `anthropicMessagesPayloadFromSegments`.
pub(super) fn write(
    request: &RequestHeader,
    pieces: Vec<Piece>,
    fallback_max_tokens: Option<u64>,
) -> Result<Json, TranslateError> {
    let mut conversation = Conversation::default();
    for segment in segment(pieces) {
        match segment {
            Segment::Restored(turn) => conversation.messages.push(Message::Restored(turn)),
            Segment::Turns { turns, leading } => conversation.turns(&turns, leading)?,
        }
    }
    let mut payload = header(request, fallback_max_tokens)?;
    conversation.mark_last_message();
    let Conversation { mut system, messages } = conversation;
    payload.set(
        "messages",
        messages.into_iter().map(Message::into_json).collect::<Vec<_>>(),
    );
    if let Some(last) = system.last_mut() {
        mark(last);
        payload.set("system", system);
    }
    Ok(payload.into())
}
