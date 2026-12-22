//! Port of `as-target/{input-from,segmented-request}.ts`.

use floway_json::{Json, JsonObject, ObjectExt, Text, json, json_object};

use crate::compose::{Piece, Segment, segment};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, CallInput, ClientItem, CustomToolFormat, Document, DocumentPartContent,
    DocumentSource, Media, OutputFormat, OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice, ToolKind,
    ToolOutput, ToolSelector,
};
use crate::shared::{custom_tool, data_url, document, present, reasoning_effort_for_budget};

const UNKNOWN_BYTES: &str = "application/octet-stream";

fn text_part(text: impl Into<Json>) -> Json {
    json!({ "type": "input_text", "text": text.into() })
}

fn image_part(media: &Media, detail: Option<&Json>) -> Json {
    let url = match media {
        Media::Url { url, .. } => Some(url.clone()),
        Media::File(_) => None,
        Media::Data(data) if data_url::is_data_url(data) => Some(data.clone()),
        Media::Data(data) => Some(data_url::to_base64_data_url(UNKNOWN_BYTES, data)),
        Media::Base64 { media_type, data } => {
            let media_type = media_type.as_deref().unwrap_or(UNKNOWN_BYTES);
            Some(data_url::to_base64_data_url(media_type, data))
        }
    };
    let file_id = match media {
        Media::File(id) => Some(id),
        _ => None,
    };
    json!({
        "type": "input_image",
        "image_url"?: url,
        "file_id"?: file_id,
        "detail"?: present(detail),
    })
}

fn file_part(media: &Media, filename: Option<&Json>) -> Json {
    let (key, value): (_, Json) = match media {
        Media::Url { url, .. } => ("file_url", url.clone().into()),
        Media::File(id) => ("file_id", id.clone()),
        Media::Data(data) => ("file_data", data.clone().into()),
        // The bytes may be a data URL, which also tells what they are.
        Media::Base64 {
            media_type: Some(media_type),
            data,
        } => ("file_data", data_url::to_base64_data_url(media_type, data).into()),
        Media::Base64 { data, .. } => ("file_data", data.clone().into()),
    };
    let mut part = json_object! { "type": "input_file" };
    part.set(key, value);
    if let Some(filename) = present(filename) {
        part.set("filename", filename);
    }
    part.into()
}

/// A document is a file, unless there is more to say of it.
fn document_parts(document: &Document, out: &mut Vec<Json>) -> Result<(), TranslateError> {
    let cached = |mut part: Json, cache: Option<&Json>| {
        if let (Some(cache), Some(part)) = (cache, part.as_object_mut()) {
            let breakpoint = match cache {
                Json::Null => Json::Null,
                _ => json!({ "mode": "explicit" }),
            };
            part.set("prompt_cache_breakpoint", breakpoint);
        }
        part
    };
    let cache = document.cache_control.as_ref();
    let is_described = present(document.title.as_ref())
        .or(present(document.context.as_ref()))
        .is_some();
    if let DocumentSource::Media(media) = &document.source
        && !is_described
    {
        out.push(cached(file_part(media, None), cache));
        return Ok(());
    }
    // The parts first: an image that cannot be stated fails the request.
    let content = match &document.source {
        DocumentSource::Media(media) => vec![file_part(media, None)],
        DocumentSource::Text { text, .. } => vec![text_part(text.clone())],
        DocumentSource::Content(parts) => {
            let part = |part: &crate::ir::input::DocumentPart| {
                let stated = match &part.content {
                    DocumentPartContent::Text { text, .. } => text_part(text.clone()),
                    DocumentPartContent::Image { image, transformations } => {
                        image_part(document::image(image, transformations.as_ref())?, None)
                    }
                };
                Ok(cached(stated, part.cache_control.as_ref()))
            };
            parts.iter().map(part).collect::<Result<_, TranslateError>>()?
        }
    };
    out.push(text_part(document::opening(document)));
    out.extend(content);
    out.push(cached(text_part(document::CLOSE_TAG), cache));
    Ok(())
}

fn content_parts(parts: &[Part]) -> Result<Vec<Json>, TranslateError> {
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            Part::Text(text) => out.push(text_part(text.clone())),
            Part::Image { image, detail } => out.push(image_part(image, detail.as_ref())),
            Part::File { file, filename } => out.push(file_part(file, filename.as_ref())),
            Part::Document(document) => document_parts(document, &mut out)?,
            Part::Audio { media_type, .. } => {
                return Err(TranslateError::input(format!(
                    "Cannot translate an audio part of MIME type '{media_type}' to OpenAI Responses."
                )));
            }
        }
    }
    Ok(out)
}

fn assistant_item(item: &AssistantItem) -> Json {
    match item {
        AssistantItem::Message(parts) => {
            let is_empty = |part: &AssistantPart| matches!(part, AssistantPart::Text(text) if text.is_empty());
            let part = |part: &AssistantPart| match part {
                AssistantPart::Text(text) => json!({ "type": "output_text", "text": text.clone() }),
                AssistantPart::Refusal(refusal) => json!({ "type": "refusal", "refusal": refusal.clone() }),
            };
            let content: Json = if parts.iter().all(is_empty) {
                "".into()
            } else {
                parts.iter().map(part).collect::<Vec<_>>().into()
            };
            json!({ "type": "message", "role": "assistant", "content": content })
        }
        AssistantItem::Reasoning { id, summary, content } => {
            let part = |kind: &'static str| move |text: &Text| json!({ "type": kind, "text": text.clone() });
            let summary = summary.iter().flatten().map(part("summary_text"));
            let content = content.as_ref().map(|content| {
                let content = content.iter().map(part("reasoning_text"));
                content.collect::<Vec<_>>()
            });
            json!({
                "type": "reasoning",
                "id"?: id.as_ref(),
                "summary": summary.collect::<Vec<_>>(),
                "content"?: content,
            })
        }
        AssistantItem::Call(call) => {
            let (kind, key, input): (_, _, Json) = match &call.input {
                CallInput::Function(arguments) => {
                    let arguments = arguments.as_deref().unwrap_or("{}");
                    ("function_call", "arguments", arguments.into())
                }
                CallInput::Custom(input) => ("custom_tool_call", "input", input.clone().into()),
            };
            let mut out = json_object! {
                "type": kind,
                "call_id"?: call.call_id.as_deref(),
                "name": call.name.as_str(),
            };
            out.set(key, input);
            out.set("status", "completed");
            out.into()
        }
    }
}

fn client_item(item: &ClientItem) -> Result<Json, TranslateError> {
    let (role, texts) = match item {
        ClientItem::Instruction(texts) => ("system", texts),
        ClientItem::System { developer, content } => (if *developer { "developer" } else { "system" }, content),
        ClientItem::User(parts) => {
            let content: Json = match &parts[..] {
                [] => "".into(),
                [Part::Text(text)] => text.clone().into(),
                parts => content_parts(parts)?.into(),
            };
            return Ok(json!({ "type": "message", "role": "user", "content": content }));
        }
        ClientItem::ToolResult(result) => {
            let output: Json = match &result.output {
                ToolOutput::Text(text) => text.clone().into(),
                ToolOutput::Parts(parts) => content_parts(parts)?.into(),
            };
            let is_custom = result.tool_kind == Some(ToolKind::Custom);
            let is_error = result.is_error.or((!is_custom).then_some(false));
            return Ok(json!({
                "type": if is_custom { "custom_tool_call_output" } else { "function_call_output" },
                "call_id"?: result.call_id.as_deref(),
                "output": output,
                "status"?: is_error.map(|is_error| if is_error { "incomplete" } else { "completed" }),
            }));
        }
    };
    let content: Json = match &texts[..] {
        [text] => text.clone().into(),
        texts => texts.iter().cloned().map(text_part).collect::<Vec<_>>().into(),
    };
    Ok(json!({ "type": "message", "role": role, "content": content }))
}

/// OpenAI requires a schema, and `properties` in that of an object.
fn parameters(schema: Option<&Json>) -> Json {
    match schema {
        None => json!({ "type": "object", "properties": json!({}) }),
        Some(Json::Object(object))
            if object.get("type").is_some_and(|kind| kind.as_str() == Some("object"))
                && !object.contains_key("properties") =>
        {
            json!({ ..object, "properties": json!({}) })
        }
        Some(schema) => schema.clone(),
    }
}

fn tool(tool: &Tool) -> Result<Json, TranslateError> {
    let (name, description) = (tool.selector.name.as_str(), tool.description.as_ref());
    if tool.selector.kind == ToolKind::Function {
        return Ok(json!({
            "type": "function",
            "name": name,
            "description"?: description,
            "parameters": parameters(tool.parameters.as_ref()),
            // Required. Without it, nothing holds the model to the schema.
            "strict": present(tool.strict.as_ref()).unwrap_or(&Json::Bool(false)),
        }));
    }
    let format = custom_tool::require_known(tool.format.as_ref())?.map(|format| match format {
        CustomToolFormat::Grammar { definition, syntax } => {
            json!({ "type": "grammar", "definition": definition.as_str(), "syntax": syntax.as_str() })
        }
        _ => json!({ "type": "text" }),
    });
    Ok(json!({ "type": "custom", "name": name, "description"?: description, "format"?: format }))
}

fn tool_choice(choice: &ToolChoice) -> Json {
    let selector = |selector: &ToolSelector| {
        let kind = match selector.kind {
            ToolKind::Function => "function",
            ToolKind::Custom => "custom",
        };
        json!({ "type": kind, "name": selector.name.as_str() })
    };
    match choice {
        ToolChoice::Auto => "auto".into(),
        ToolChoice::None => "none".into(),
        ToolChoice::Required => "required".into(),
        ToolChoice::Tool(tool) => selector(tool),
        ToolChoice::Allowed { required, tools } => json!({
            "type": "allowed_tools",
            "mode": if *required { "required" } else { "auto" },
            "tools": tools.iter().map(selector).collect::<Vec<_>>(),
        }),
    }
}

fn text_format(format: &OutputFormat) -> Result<Json, TranslateError> {
    if let OutputFormatKind::Named(name) = &format.kind {
        return Ok(json!({ "type": name.as_str() }));
    }
    let schema = format
        .schema
        .as_ref()
        .ok_or_else(|| TranslateError::input("Cannot translate json_schema response format without a schema."))?;
    Ok(json!({
        "type": "json_schema",
        "name": present(format.name.as_ref()).cloned().unwrap_or_else(|| "response".into()),
        "schema": schema,
        "description"?: format.description.as_ref(),
        "strict"?: format.strict.as_ref(),
    }))
}

fn settings_object(settings: &Settings) -> Result<JsonObject, TranslateError> {
    let budget = settings.reasoning_budget.as_ref().and_then(Json::as_f64);
    let effort = present(settings.reasoning_effort.as_ref()).cloned();
    let effort = effort.or_else(|| budget.map(|budget| reasoning_effort_for_budget(budget).into()));
    let reasoning = json_object! { "effort"?: effort, "summary"?: settings.reasoning_summary.as_ref() };
    let format = settings.output_format.as_ref().map(text_format).transpose()?;
    let text = json_object! { "verbosity"?: settings.verbosity.as_ref(), "format"?: format };
    let unless_empty = |object: JsonObject| (!object.is_empty()).then_some(object);
    Ok(json_object! {
        "max_output_tokens"?: settings
            .max_output_tokens
            .as_ref()
            .or(settings.max_visible_output_tokens.as_ref()),
        "temperature"?: settings.temperature.as_ref(),
        "top_p"?: settings.top_p.as_ref(),
        "presence_penalty"?: settings.presence_penalty.as_ref(),
        "frequency_penalty"?: settings.frequency_penalty.as_ref(),
        "metadata"?: settings.metadata.as_ref(),
        "store"?: settings.store.as_ref(),
        "service_tier"?: settings.service_tier.as_ref(),
        "parallel_tool_calls"?: settings.parallel_tool_calls.as_ref(),
        "reasoning"?: unless_empty(reasoning),
        "prompt_cache_key"?: settings.prompt_cache_key.as_ref(),
        "prompt_cache_retention"?: settings.prompt_cache_retention.as_ref(),
        "prompt_cache_options"?: settings.prompt_cache_options.as_ref(),
        "safety_identifier"?: settings.safety_identifier.as_ref(),
        "user"?: settings.user.as_ref(),
        // https://github.com/openai/openai-node/blob/7423ac3e9351c46300cd094479cded5551a72eb4/src/resources/responses/responses.ts
        "include"?: settings.logprobs.as_ref().map(|logprobs| match logprobs {
            Json::Null => Json::Null,
            logprobs if logprobs.is_truthy() => json!(["message.output_text.logprobs"]),
            _ => json!([]),
        }),
        "top_logprobs"?: settings.top_logprobs.as_ref(),
        "text"?: unless_empty(text),
    })
}

/// `openaiResponsesPayloadFromSegments`.
pub(super) fn write(request: &RequestHeader, pieces: Vec<Piece>) -> Result<Json, TranslateError> {
    let mut input = Vec::new();
    let mut instructions = None;
    for segment in segment(pieces) {
        let (turns, leading) = match segment {
            Segment::Restored(turn) => {
                input.extend_from_slice(turn.as_array().unwrap_or_default());
                continue;
            }
            Segment::Turns { turns, leading } => (turns, leading),
        };
        // Only what the request opens with has a field of its own.
        let mut is_first = leading;
        for turn in &turns {
            match turn {
                Piece::Assistant(items) => {
                    is_first = false;
                    input.extend(items.iter().map(assistant_item));
                }
                Piece::Client(items) => {
                    for item in items {
                        match item {
                            ClientItem::Instruction(texts) if is_first => instructions = Some(Text::concat(texts)),
                            item => input.push(client_item(item)?),
                        }
                        is_first = false;
                    }
                }
                Piece::Restored(_) => {}
            }
        }
    }

    let mut payload = settings_object(&request.settings)?;
    payload.set("stream", request.settings.require_streaming()?);
    if !request.tools.is_empty() {
        payload.set("tools", request.tools.iter().map(tool).collect::<Result<Vec<_>, _>>()?);
        if let Some(choice) = &request.tool_choice {
            payload.set("tool_choice", tool_choice(choice));
        }
    }
    payload.set("input", input);
    if let Some(instructions) = instructions {
        payload.set("instructions", instructions);
    }
    Ok(payload.into())
}
