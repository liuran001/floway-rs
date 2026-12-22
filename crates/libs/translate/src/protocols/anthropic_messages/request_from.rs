//! Port of `as-source/input-to.ts`.

use floway_json::{Json, JsonObject, SpilledTextError, Text};
use floway_protocols::common::FAST_SERVICE_TIER;

use super::turn::{blocks, kind};
use crate::compose::{Reading, TurnSlot};
use crate::error::TranslateError;
use crate::ir::input::{
    AssistantItem, AssistantPart, Call, CallInput, ClientItem, Document, DocumentPart, DocumentPartContent,
    DocumentSource, InputTurn, Media, OutputFormat, OutputFormatKind, Part, RequestHeader, Settings, Tool, ToolChoice,
    ToolKind, ToolOutput, ToolResult, ToolSelector,
};
use crate::shared::present;

fn text(block: &Json, key: &str) -> Text {
    block
        .get(key)
        .and_then(Json::as_text)
        .cloned()
        .unwrap_or_else(|| "".into())
}

fn string(block: &Json, key: &str) -> Option<String> {
    block.get(key).and_then(Json::as_str).map(str::to_owned)
}

fn image_media(source: Option<&Json>) -> Result<Media, TranslateError> {
    let source = source.unwrap_or(&Json::Null);
    match kind(source) {
        "base64" => Ok(Media::Base64 {
            media_type: string(source, "media_type"),
            data: text(source, "data"),
        }),
        "url" => Ok(Media::Url {
            url: text(source, "url"),
            media_type: None,
        }),
        "file" => Ok(Media::File(source.get("file_id").cloned().unwrap_or(Json::Null))),
        other => Err(TranslateError::input(format!(
            "'{other}' image source is not supported."
        ))),
    }
}

fn system_texts(content: &Json) -> Result<Vec<Text>, TranslateError> {
    if let Some(text) = content.as_text() {
        return Ok(if text.is_empty() {
            Vec::new()
        } else {
            vec![text.clone()]
        });
    }
    let block_text = |block: &Json| match kind(block) {
        "text" => Ok(text(block, "text")),
        _ => Err(TranslateError::input("Only text system content is supported.")),
    };
    content.as_array().unwrap_or_default().iter().map(block_text).collect()
}

fn document_part(part: &Json) -> Result<DocumentPart, TranslateError> {
    let content = match kind(part) {
        "text" => DocumentPartContent::Text {
            text: text(part, "text"),
            citations: part.get("citations").cloned(),
        },
        "image" => DocumentPartContent::Image {
            image: image_media(part.get("source"))?,
            transformations: part.get("transformations").cloned(),
        },
        other => {
            return Err(TranslateError::input(format!(
                "'{other}' document content block is not supported."
            )));
        }
    };
    Ok(DocumentPart {
        content,
        cache_control: part.get("cache_control").cloned(),
    })
}

fn document(block: &Json) -> Result<Document, TranslateError> {
    let native = block.get("source").unwrap_or(&Json::Null);
    let source = match kind(native) {
        "base64" => DocumentSource::Media(Media::Base64 {
            media_type: string(native, "media_type"),
            data: text(native, "data"),
        }),
        // Such a URL is always of a PDF.
        // https://platform.claude.com/docs/en/build-with-claude/pdf-support
        "url" => DocumentSource::Media(Media::Url {
            url: text(native, "url"),
            media_type: Some("application/pdf".to_owned()),
        }),
        "file" => DocumentSource::Media(Media::File(native.get("file_id").cloned().unwrap_or(Json::Null))),
        "text" => DocumentSource::Text {
            media_type: native.get("media_type").cloned().unwrap_or(Json::Null),
            text: text(native, "data"),
        },
        "content" => DocumentSource::Content(match native.get("content").and_then(Json::as_text) {
            Some(text) => vec![DocumentPart {
                content: DocumentPartContent::Text {
                    text: text.clone(),
                    citations: None,
                },
                cache_control: None,
            }],
            None => blocks(native).iter().map(document_part).collect::<Result<_, _>>()?,
        }),
        other => {
            return Err(TranslateError::input(format!(
                "'{other}' document source is not supported."
            )));
        }
    };
    Ok(Document {
        source,
        title: block.get("title").cloned(),
        context: block.get("context").cloned(),
        citations: block.get("citations").cloned(),
        cache_control: block.get("cache_control").cloned(),
    })
}

/// The parts of a tool's result. Search results next to each other become one
/// JSON value.
fn tool_result_parts(content: &Json) -> Result<Vec<Part>, TranslateError> {
    if let Some(text) = content.as_text() {
        return Ok(vec![Part::Text(text.clone())]);
    }
    fn flush(results: &mut Vec<Json>, parts: &mut Vec<Part>) -> Result<(), SpilledTextError> {
        if !results.is_empty() {
            let results = Json::from(std::mem::take(results)).stringify()?;
            parts.push(Part::Text(results.into()));
        }
        Ok(())
    }
    let mut parts = Vec::new();
    let mut search_results = Vec::new();
    for part in content.as_array().unwrap_or_default() {
        if kind(part) == "search_result" {
            search_results.push(part.clone());
            continue;
        }
        flush(&mut search_results, &mut parts)?;
        parts.push(match kind(part) {
            "text" => Part::Text(text(part, "text")),
            "image" => Part::Image {
                image: image_media(part.get("source"))?,
                detail: None,
            },
            "document" => Part::Document(document(part)?),
            _ => Part::Text(part.stringify()?.into()),
        });
    }
    flush(&mut search_results, &mut parts)?;
    Ok(parts)
}

fn tool_result(block: &Json) -> Result<ToolResult, TranslateError> {
    let mut parts = tool_result_parts(block.get("content").unwrap_or(&Json::Null))?;
    let output = match (parts.pop(), parts.is_empty()) {
        (None, _) => ToolOutput::Text("".into()),
        (Some(Part::Text(text)), true) => ToolOutput::Text(text),
        (Some(last), _) => {
            parts.push(last);
            ToolOutput::Parts(parts)
        }
    };
    Ok(ToolResult {
        call_id: string(block, "tool_use_id"),
        name: None,
        output,
        tool_kind: None,
        is_error: (block.get("is_error") == Some(&Json::Bool(true))).then_some(true),
        answered: None,
    })
}

fn client_items(message: &Json, message_index: usize, items: &mut Vec<ClientItem>) -> Result<(), TranslateError> {
    let content = message.get("content").unwrap_or(&Json::Null);
    match message.get("role").and_then(Json::as_str) {
        Some("system") => {
            items.push(ClientItem::System {
                developer: false,
                content: system_texts(content)?,
            });
            return Ok(());
        }
        Some("user") => {}
        role => {
            return Err(TranslateError::input(format!(
                "messages.{message_index}.role: role '{}' is not supported on this model",
                role.unwrap_or("undefined")
            )));
        }
    }
    if let Some(text) = content.as_text() {
        let text = (!text.is_empty()).then(|| Part::Text(text.clone()));
        items.push(ClientItem::User(text.into_iter().collect()));
        return Ok(());
    }
    // Tool results are inline with a user's content. Items keep the order, and
    // each target groups them again.
    let mut pending = Vec::new();
    for (block_index, block) in blocks(message).iter().enumerate() {
        pending.push(match kind(block) {
            "tool_result" => {
                if !pending.is_empty() {
                    items.push(ClientItem::User(std::mem::take(&mut pending)));
                }
                items.push(ClientItem::ToolResult(tool_result(block)?));
                continue;
            }
            "text" => Part::Text(text(block, "text")),
            "image" => Part::Image {
                image: image_media(block.get("source"))?,
                detail: None,
            },
            "document" => Part::Document(document(block)?),
            other => {
                return Err(TranslateError::input(format!(
                    "messages.{message_index}.content.{block_index}.type: '{other}' content blocks are not supported in user content."
                )));
            }
        });
    }
    if !pending.is_empty() {
        items.push(ClientItem::User(pending));
    }
    Ok(())
}

/// What the tools of Anthropic's own servers return inside an assistant's
/// message.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
const SERVER_TOOL_RESULTS: [&str; 6] = [
    "web_search_tool_result",
    "web_fetch_tool_result",
    "code_execution_tool_result",
    "bash_code_execution_tool_result",
    "text_editor_code_execution_tool_result",
    "tool_search_tool_result",
];

/// `assistantSegments`: an assistant's message, which a server tool's result
/// parts into the call and, in a client's turn, its answer.
fn assistant_turns(message: &Json, message_index: usize, turns: &mut Vec<InputTurn>) -> Result<(), TranslateError> {
    if let Some(text) = message.get("content").and_then(Json::as_text) {
        // An empty message is a turn too: without it, the turns around it would
        // become one.
        let text = AssistantItem::Message(vec![AssistantPart::Text(text.clone())]);
        turns.push(InputTurn::Assistant(vec![text]));
        return Ok(());
    }
    let mut items = Vec::new();
    let mut texts = Vec::new();
    let flush_texts = |texts: &mut Vec<AssistantPart>, items: &mut Vec<AssistantItem>| {
        if !texts.is_empty() {
            items.push(AssistantItem::Message(std::mem::take(texts)));
        }
    };
    for (block_index, block) in blocks(message).iter().enumerate() {
        match kind(block) {
            result if SERVER_TOOL_RESULTS.contains(&result) => {
                flush_texts(&mut texts, &mut items);
                if !items.is_empty() {
                    turns.push(InputTurn::Assistant(std::mem::take(&mut items)));
                }
                let content = block.get("content");
                let failed =
                    content.is_some_and(|content| content.as_object().is_some() && kind(content).ends_with("_error"));
                turns.push(InputTurn::Client(vec![ClientItem::ToolResult(ToolResult {
                    call_id: string(block, "tool_use_id"),
                    name: None,
                    output: ToolOutput::Text(content.map(Json::stringify).transpose()?.unwrap_or_default().into()),
                    tool_kind: None,
                    is_error: failed.then_some(true),
                    answered: None,
                })]));
            }
            "text" => texts.push(AssistantPart::Text(text(block, "text"))),
            "thinking" => {
                let thinking = text(block, "thinking");
                if !thinking.is_empty() {
                    flush_texts(&mut texts, &mut items);
                    items.push(AssistantItem::Reasoning {
                        id: None,
                        summary: Some(vec![thinking]),
                        content: None,
                    });
                }
            }
            // What it holds is opaque.
            "redacted_thinking" => {}
            // To a target both are a call that the conversation answers.
            "tool_use" | "server_tool_use" => {
                flush_texts(&mut texts, &mut items);
                items.push(AssistantItem::Call(Call {
                    call_id: string(block, "id"),
                    name: string(block, "name").unwrap_or_default(),
                    namespace: None,
                    input: CallInput::Function(block.get("input").map(Json::stringify).transpose()?),
                }));
            }
            other => {
                return Err(TranslateError::input(format!(
                    "messages.{message_index}.content.{block_index}.type: '{other}' assistant content blocks are not supported on this model"
                )));
            }
        }
    }
    flush_texts(&mut texts, &mut items);
    if !items.is_empty() {
        turns.push(InputTurn::Assistant(items));
    }
    Ok(())
}

fn tools(payload: &Json) -> Result<(Vec<Tool>, Option<ToolChoice>), TranslateError> {
    // Anthropic runs tools of any other type itself.
    let is_client_tool = |tool: &&Json| matches!(kind(tool), "custom") || tool.get("type").is_none();
    let function = |name| ToolSelector {
        kind: ToolKind::Function,
        name,
        namespace: None,
    };
    let declared = payload.get("tools").and_then(Json::as_array).unwrap_or_default();
    let tools: Vec<Tool> = declared
        .iter()
        .filter(is_client_tool)
        .map(|tool| Tool {
            selector: function(string(tool, "name").unwrap_or_default()),
            description: tool.get("description").cloned(),
            parameters: tool.get("input_schema").cloned(),
            strict: tool.get("strict").cloned(),
            format: None,
        })
        .collect();
    let Some(choice) = present(payload.get("tool_choice")) else {
        return Ok((tools, None));
    };
    let choice = match kind(choice) {
        "auto" => Some(ToolChoice::Auto),
        "any" => (!tools.is_empty()).then_some(ToolChoice::Required),
        "none" => Some(ToolChoice::None),
        _ => {
            let name = choice.get("name").and_then(Json::as_str);
            if !tools.iter().any(|tool| Some(tool.selector.name.as_str()) == name) {
                return Err(TranslateError::input(format!(
                    "Anthropic Messages tool_choice names an undeclared tool: {}",
                    name.unwrap_or("undefined")
                )));
            }
            name.map(|name| ToolChoice::Tool(function(name.to_owned())))
        }
    };
    Ok((tools, choice))
}

/// Floway takes any names here, and texts or null as their values.
fn metadata(payload: &Json) -> Result<Option<Json>, TranslateError> {
    let mut out = JsonObject::new();
    for (key, value) in payload.get("metadata").and_then(Json::as_object).into_iter().flatten() {
        if value.is_null() {
            continue;
        }
        if value.as_text().is_none() {
            return Err(TranslateError::input(format!(
                "Cannot translate Anthropic Messages metadata field '{key}' to a string metadata value."
            )));
        }
        out.insert(key.clone(), value.clone());
    }
    Ok((!out.is_empty()).then(|| out.into()))
}

fn settings(payload: &Json) -> Result<Settings, TranslateError> {
    let field = |key| present(payload.get(key)).cloned();
    let output_config = payload.get("output_config").unwrap_or(&Json::Null);
    let format = output_config
        .get("format")
        .filter(|format| kind(format) == "json_schema");
    let thinking = payload.get("thinking").unwrap_or(&Json::Null);
    let effort = present(output_config.get("effort")).cloned();
    let disable_parallel = present(
        payload
            .get("tool_choice")
            .and_then(|choice| choice.get("disable_parallel_tool_use")),
    );
    Ok(Settings {
        stream: payload.get("stream") == Some(&Json::Bool(true)),
        temperature: field("temperature"),
        top_p: field("top_p"),
        top_k: field("top_k"),
        stop: payload
            .get("stop_sequences")
            .and_then(Json::as_array)
            .map(<[Json]>::to_vec),
        max_output_tokens: field("max_tokens"),
        // Schemas are strict here, and have no name.
        // https://platform.claude.com/docs/en/build-with-claude/structured-outputs
        output_format: format.map(|format| OutputFormat {
            name: Some("messages_response".into()),
            schema: format.get("schema").cloned(),
            strict: Some(true.into()),
            ..OutputFormat::new(OutputFormatKind::JsonSchema)
        }),
        // https://docs.claude.com/en/build-with-claude/fast-mode
        service_tier: match payload.get("speed").and_then(Json::as_str) {
            Some("fast") => Some(FAST_SERVICE_TIER.into()),
            Some("standard") => None,
            _ => field("service_tier"),
        },
        metadata: metadata(payload)?,
        parallel_tool_calls: disable_parallel.map(|disabled| (!disabled.is_truthy()).into()),
        reasoning_effort: effort.or_else(|| (kind(thinking) == "disabled").then(|| "none".into())),
        reasoning_budget: thinking
            .get("budget_tokens")
            .filter(|_| kind(thinking) == "enabled")
            .cloned(),
        reasoning_budget_dynamic: kind(thinking) == "adaptive",
        ..Settings::default()
    })
}

fn call_ids(messages: &[&Json]) -> Vec<Option<String>> {
    let blocks = messages.iter().flat_map(|message| blocks(message));
    blocks
        .filter(|block| kind(block) == "tool_use")
        .map(|block| string(block, "id"))
        .collect()
}

pub(super) fn read(payload: &Json) -> Result<Reading<'_>, TranslateError> {
    let settings = settings(payload)?;
    let (tools, tool_choice) = tools(payload)?;
    let mut slots = Vec::new();

    let system = system_texts(payload.get("system").unwrap_or(&Json::Null))?;
    if !system.is_empty() {
        let instruction = InputTurn::Client(vec![ClientItem::Instruction(system)]);
        slots.push(TurnSlot::Client(Box::new(|| Ok(vec![instruction]))));
    }

    let messages: Vec<&Json> = payload
        .get("messages")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .collect();
    let is_assistant = |message: &Json| message.get("role").and_then(Json::as_str) == Some("assistant");
    let mut first = 0;
    for run in messages.chunk_by(|left, right| is_assistant(left) == is_assistant(right)) {
        let start = first;
        first += run.len();
        let run = run.to_vec();
        slots.push(if is_assistant(run[0]) {
            TurnSlot::Assistant {
                turn: run.iter().map(|message| (*message).clone()).collect::<Vec<_>>().into(),
                call_ids: call_ids(&run),
                turns: Box::new(move || {
                    let mut turns = Vec::new();
                    for (index, message) in run.into_iter().enumerate() {
                        assistant_turns(message, start + index, &mut turns)?;
                    }
                    Ok(turns)
                }),
            }
        } else {
            TurnSlot::Client(Box::new(move || {
                let mut items = Vec::new();
                for (index, message) in run.into_iter().enumerate() {
                    client_items(message, start + index, &mut items)?;
                }
                Ok(vec![InputTurn::Client(items)])
            }))
        });
    }
    Ok(Reading {
        request: RequestHeader {
            settings,
            tools,
            tool_choice,
        },
        turns: slots,
    })
}
